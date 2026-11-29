package terminals

import (
	"bytes"
	"strconv"
	"strings"
)

// 滞后跟踪器的内部上限。
const (
	trackerSeqMaxBytes    = 64   // 单条 SGR 的总长上限（ESC [ 参数 m）
	trackerSGRMaxBytes    = 448  // 记录的 SGR 总预算：加上全部模式序列后前缀仍不超过 512 字节
	trackerStringMaxBytes = 4096 // 字符串上限，超过后不再视为字符串
)

// trackerState 是跟踪器扫描器的当前状态。
type trackerState uint8

const (
	trackerGround trackerState = iota
	trackerEscape
	trackerCSI
	trackerString
)

// lagTracker 是滞后跟踪器：只吃被环形缓冲淘汰的字节，于是它的状态恒等于 base 处的终端
// 模式状态，prefix 据此生成接管连接的重放前缀。
//
// 跟踪器只认三类序列——SGR、DEC 私有模式、整体跳过的 OSC／DCS／APC／PM／SOS 字符串——
// 外加两种复位（RIS 与 DECSTR）；其余字节只推进状态机，不产生任何输出。状态机的推进
// 规则取自 xterm.js 6.0.0 的 VT500 状态表：任何状态下的 ESC 都开启新的转义序列，字符串
// 内的 ESC 即结束该字符串（ESC \ 就是 ST），CAN／SUB 取消进行中的序列，序列内的 C0 与
// DEL 不终止序列。为了保住「记录下来的 SGR 必在流里逐字节出现过」这一性质，ESC 之后
// 夹着 C0 或中间字节的不当作序列的开头，序列里夹着 C0 或 DEL 的不记录；这两种情形
// 只会少记录，不会多记录。
//
// lagTracker 自身不加锁，由调用方持有会话锁。
type lagTracker struct {
	state    trackerState
	seq      []byte // 进行中的 CSI 自 ESC 起的原始字节；超过 trackerSeqMaxBytes 后不再追加
	overflow bool   // 进行中的 CSI 已超长，不记录
	strLen   int    // 当前字符串已吞掉的字节数

	appCursor  bool   // ?1 应用光标键，默认关
	origin     bool   // ?6 原点模式，默认关
	autowrap   bool   // ?7 自动换行，xterm 默认开
	cursorVis  bool   // ?25 光标可见，xterm 默认开
	bracketed  bool   // ?2004 括号粘贴，默认关
	altScreen  bool   // ?47／?1047／?1049 备用屏幕
	altSetter  string // 把备用屏幕置位的那一个模式号
	mouseProto string // ?9／?1000／?1002／?1003 鼠标协议，最后置位者
	mouseEnc   string // ?1005／?1006／?1015 鼠标编码，最后置位者

	sgr      [][]byte // 按出现顺序记录的 SGR 原始字节，总量不超过 trackerSGRMaxBytes
	sgrBytes int
}

func newLagTracker() *lagTracker {
	return &lagTracker{autowrap: true, cursorVis: true, seq: make([]byte, 0, trackerSeqMaxBytes)}
}

// feed 推进一段被淘汰的原始输出；序列可以跨多次 feed，p 在返回后即可复用。
func (t *lagTracker) feed(p []byte) {
	for len(p) > 0 {
		if t.state == trackerGround {
			// 普通输出里只有 ESC 能改变状态：成段跳过，缩短会话锁内的耗时。
			i := bytes.IndexByte(p, 0x1b)
			if i < 0 {
				return
			}
			p = p[i+1:]
			t.state = trackerEscape
			continue
		}
		t.step(p[0])
		p = p[1:]
	}
}

func (t *lagTracker) step(b byte) {
	switch t.state {
	case trackerGround:
		if b == 0x1b {
			t.state = trackerEscape
		}
	case trackerEscape:
		switch {
		case b == 0x1b: // 重新开始
		case b == '[':
			t.seq = append(t.seq[:0], 0x1b, '[')
			t.overflow = false
			t.state = trackerCSI
		case b == ']' || b == 'P' || b == 'X' || b == '^' || b == '_':
			t.strLen = 0
			t.state = trackerString
		case b == 'c':
			t.reset()
			t.state = trackerGround
		default:
			// 终字节、中间字节、C0、DEL 与非 ASCII：都不会引出可记录的序列。
			t.state = trackerGround
		}
	case trackerCSI:
		switch {
		case b == 0x1b:
			t.state = trackerEscape
		case b == 0x18 || b == 0x1a || b >= 0x80:
			t.state = trackerGround
		case b >= 0x40 && b <= 0x7e:
			t.finishCSI(b)
			t.state = trackerGround
		default:
			if !t.overflow {
				if len(t.seq) < trackerSeqMaxBytes {
					t.seq = append(t.seq, b)
				} else {
					t.overflow = true
				}
			}
		}
	case trackerString:
		switch {
		case b == 0x07:
			t.state = trackerGround
		case b == 0x1b:
			t.state = trackerEscape
		case b == 0x18 || b == 0x1a:
			t.state = trackerGround
		default:
			t.strLen++
			if t.strLen >= trackerStringMaxBytes {
				t.state = trackerGround
			}
		}
	}
}

// finishCSI 按终字节归类一条完整的 CSI。只有形状严格符合的 SGR 与 DEC 私有模式被记录，
// 带私有标记（? > < =）、中间字节、C0 或超长的序列一律不记录。
func (t *lagTracker) finishCSI(final byte) {
	if t.overflow || len(t.seq)+1 > trackerSeqMaxBytes {
		return
	}
	params := t.seq[2:]
	switch final {
	case 'm':
		if trackerOnly(params, "0123456789;:") {
			t.recordSGR(params)
		}
	case 'p':
		// DECSTR（CSI ! p）：xterm.js 只按中间字节与终字节识别，参数不参与。
		if n := len(params); n > 0 && params[n-1] == '!' && trackerOnly(params[:n-1], "0123456789;:") {
			t.softReset()
		}
	case 'h', 'l':
		if len(params) >= 2 && params[0] == '?' && trackerDecimalList(params[1:]) {
			t.applyDECModes(params[1:], final == 'h')
		}
	}
}

// recordSGR 记录一条 SGR 的原始字节；超出总预算时丢掉最旧的，保住最新的。
func (t *lagTracker) recordSGR(params []byte) {
	var seq []byte
	if len(params) == 0 {
		seq = []byte("\x1b[0m") // 空参数即复位，记成白名单形状内的等价写法
	} else {
		seq = make([]byte, 0, len(params)+3)
		seq = append(append(append(seq, 0x1b, '['), params...), 'm')
	}
	t.sgr = append(t.sgr, seq)
	t.sgrBytes += len(seq)
	for len(t.sgr) > 1 && t.sgrBytes > trackerSGRMaxBytes {
		t.sgrBytes -= len(t.sgr[0])
		t.sgr = t.sgr[1:]
	}
}

func (t *lagTracker) applyDECModes(params []byte, set bool) {
	mode, digits := 0, 0
	for i := 0; i <= len(params); i++ {
		if i < len(params) && params[i] != ';' {
			mode = min(mode*10+int(params[i]-'0'), 1<<20)
			digits++
			continue
		}
		if digits > 0 {
			t.applyDECMode(mode, set)
		}
		mode, digits = 0, 0
	}
}

// applyDECMode 只跟踪规格 5.2 列出的模式；同步输出、焦点上报等其余模式一律不重发。
func (t *lagTracker) applyDECMode(mode int, set bool) {
	switch mode {
	case 1:
		t.appCursor = set
	case 6:
		t.origin = set
	case 7:
		t.autowrap = set
	case 25:
		t.cursorVis = set
	case 47, 1047, 1049:
		if set {
			t.altSetter = strconv.Itoa(mode)
		}
		t.altScreen = set
	case 2004:
		t.bracketed = set
	case 9, 1000, 1002, 1003:
		if set {
			t.mouseProto = strconv.Itoa(mode)
		} else {
			t.mouseProto = ""
		}
	case 1005, 1006, 1015:
		if set {
			t.mouseEnc = strconv.Itoa(mode)
		} else {
			t.mouseEnc = ""
		}
	}
}

// softReset 对应 DECSTR：SGR 与 1、6、7、25、2004 回到默认，备用屏幕与鼠标保持。
func (t *lagTracker) softReset() {
	t.appCursor, t.origin, t.bracketed = false, false, false
	t.autowrap, t.cursorVis = true, true
	t.sgr, t.sgrBytes = nil, 0
}

// reset 对应 RIS（ESC c）：全部回到新终端的默认状态。
func (t *lagTracker) reset() {
	t.softReset()
	t.altScreen, t.altSetter, t.mouseProto, t.mouseEnc = false, "", "", ""
}

// prefix 生成重放前缀，按规格 5.2 的固定顺序拼接：备用屏幕 → 记录的 SGR → 1、6、2004 →
// 7、25（xterm 默认开，关掉时必须显式关）→ 鼠标协议 → 鼠标编码。没有可恢复的模式或
// SGR 时返回空。前缀不改变跟踪状态，返回的切片可由调用方随意持有。
func (t *lagTracker) prefix() []byte {
	var head, tail []byte
	if t.altScreen {
		head = t.appendMode(head, t.altSetter, true)
	}
	for _, seq := range t.sgr {
		head = append(head, seq...)
	}
	if t.appCursor {
		head = t.appendMode(head, "1", true)
	}
	if t.origin {
		head = t.appendMode(head, "6", true)
	}
	if t.bracketed {
		head = t.appendMode(head, "2004", true)
	}
	if t.mouseProto != "" {
		tail = t.appendMode(tail, t.mouseProto, true)
	}
	if t.mouseEnc != "" {
		tail = t.appendMode(tail, t.mouseEnc, true)
	}
	if len(head) == 0 && len(tail) == 0 && t.autowrap && t.cursorVis {
		return nil
	}
	out := make([]byte, 0, len(head)+len(tail)+13)
	out = append(out, head...)
	out = t.appendMode(out, "7", t.autowrap)
	out = t.appendMode(out, "25", t.cursorVis)
	return append(out, tail...)
}

// appendMode 追加一条 DEC 私有模式的置位（h）或复位（l）序列。
func (t *lagTracker) appendMode(out []byte, mode string, set bool) []byte {
	out = append(out, "\x1b[?"...)
	out = append(out, mode...)
	if set {
		return append(out, 'h')
	}
	return append(out, 'l')
}

// trackerOnly 判断 b 是否只含 set 里的字节（空切片为真）。
func trackerOnly(b []byte, set string) bool {
	for _, c := range b {
		if strings.IndexByte(set, c) < 0 {
			return false
		}
	}
	return true
}

// trackerDecimalList 判断参数是否只含十进制数字与分号且至少有一个数字。
func trackerDecimalList(b []byte) bool {
	digits := 0
	for _, c := range b {
		if c == ';' {
			continue
		}
		if c < '0' || c > '9' {
			return false
		}
		digits++
	}
	return digits > 0
}
