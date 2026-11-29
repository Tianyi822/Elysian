package terminals

import (
	"bytes"
	"math/rand/v2"
	"regexp"
	"strings"
	"testing"
)

// defaultsTail 是 xterm 默认开启的 7（自动换行）与 25（光标可见）：前缀只要非空，
// 这两个模式就必须显式给出。
const defaultsTail = "\x1b[?7h\x1b[?25h"

// trackerPrefixOf 把 input 喂给全新跟踪器后返回它生成的前缀。
func trackerPrefixOf(input string) string {
	tr := newLagTracker()
	tr.feed([]byte(input))
	return string(tr.prefix())
}

// 性质断言（规格 10.1）：前缀整体只能是 ESC\[[?\d;:]+[hlm] 的重复。
var trackerWhitelist = regexp.MustCompile(`^(?:\x1b\[[?\d;:]+[hlm])*$`)

// trackerGroup 按规格 5.2 的固定拼接顺序给白名单序列编号，未知形态返回 -1。
func trackerGroup(seq string) int {
	switch {
	case seq == "\x1b[?47h" || seq == "\x1b[?1047h" || seq == "\x1b[?1049h":
		return 0
	case strings.HasSuffix(seq, "m"):
		return 1
	case seq == "\x1b[?1h":
		return 2
	case seq == "\x1b[?6h":
		return 3
	case seq == "\x1b[?2004h":
		return 4
	case seq == "\x1b[?7h" || seq == "\x1b[?7l":
		return 5
	case seq == "\x1b[?25h" || seq == "\x1b[?25l":
		return 6
	case seq == "\x1b[?9h" || seq == "\x1b[?1000h" || seq == "\x1b[?1002h" || seq == "\x1b[?1003h":
		return 7
	case seq == "\x1b[?1005h" || seq == "\x1b[?1006h" || seq == "\x1b[?1015h":
		return 8
	}
	return -1
}

// splitWhitelist 按白名单形状切分前缀，任何一处不符即失败。
func splitWhitelist(t *testing.T, prefix string) []string {
	t.Helper()
	var seqs []string
	for i := 0; i < len(prefix); {
		start := i
		if i+2 > len(prefix) || prefix[i] != '\x1b' || prefix[i+1] != '[' {
			t.Fatalf("前缀第 %d 字节起不是 ESC [：%q", i, prefix[start:])
		}
		i += 2
		for i < len(prefix) && strings.IndexByte("?0123456789;:", prefix[i]) >= 0 {
			i++
		}
		if i == start+2 || i >= len(prefix) || strings.IndexByte("hlm", prefix[i]) < 0 {
			t.Fatalf("前缀第 %d 字节起不是白名单序列：%q", start, prefix[start:])
		}
		i++
		seqs = append(seqs, prefix[start:i])
	}
	return seqs
}

// assertPrefixShape 核对每一条前缀性质：整体只含白名单序列、总长 ≤512、按固定顺序拼接、
// 模式序列各至多一条、单条 SGR ≤64 字节且必在输入里逐字节出现过（跟踪器只重发，不杜撰）。
func assertPrefixShape(t *testing.T, prefix string, input []byte) {
	t.Helper()
	if !trackerWhitelist.MatchString(prefix) {
		t.Fatalf("前缀含白名单之外的字节：%q", prefix)
	}
	if len(prefix) > 512 {
		t.Fatalf("前缀 %d 字节，超过 512：%q", len(prefix), prefix)
	}
	last := 0
	seen := map[int]int{}
	for _, seq := range splitWhitelist(t, prefix) {
		group := trackerGroup(seq)
		if group < 0 {
			t.Fatalf("前缀含未登记的序列 %q", seq)
		}
		if group < last {
			t.Fatalf("前缀顺序不符规格：%q", prefix)
		}
		last = group
		seen[group]++
		if group != 1 {
			if seen[group] > 1 {
				t.Fatalf("模式序列 %q 重复出现：%q", seq, prefix)
			}
			continue
		}
		if len(seq) > 64 {
			t.Fatalf("SGR %q 超过 64 字节", seq)
		}
		if seq != "\x1b[0m" && !bytes.Contains(input, []byte(seq)) {
			t.Fatalf("前缀杜撰了输入里没有的 SGR %q", seq)
		}
	}
}

const (
	trackerParamAlphabet = "?0123456789;:<=>$#\" "
	trackerFinalAlphabet = "hlmnpquJKcz!"
)

// trackerFuzzStream 用片段词表加随机字节拼出确定性流，覆盖全部被跟踪序列、查询、
// 私有标记、字符串、复位与残缺序列。
func trackerFuzzStream(rng *rand.Rand, fragments int) []byte {
	vocab := []string{
		"\x1b[?1h", "\x1b[?1l", "\x1b[?6h", "\x1b[?6l", "\x1b[?7h", "\x1b[?7l", "\x1b[?25h", "\x1b[?25l",
		"\x1b[?47h", "\x1b[?47l", "\x1b[?1047h", "\x1b[?1047l", "\x1b[?1049h", "\x1b[?1049l", "\x1b[?2004h", "\x1b[?2004l",
		"\x1b[?9h", "\x1b[?9l", "\x1b[?1000h", "\x1b[?1002h", "\x1b[?1003h", "\x1b[?1000l", "\x1b[?1002l", "\x1b[?1003l",
		"\x1b[?1005h", "\x1b[?1006h", "\x1b[?1015h", "\x1b[?1005l", "\x1b[?1006l", "\x1b[?1015l",
		"\x1b[?1;2004;1049h", "\x1b[?7;25l", "\x1b[?12;25h", "\x1b[?1049;1006h",
		"\x1b[m", "\x1b[0m", "\x1b[1m", "\x1b[31;1m", "\x1b[38;5;196m", "\x1b[38:2:10:20:30m", "\x1b[4:3m", "\x1b[48;2;1;2;3;58;5;7m",
		"\x1b[6n", "\x1b[5n", "\x1b[c", "\x1b[>c", "\x1b[>0q", "\x1b[?1049$p", "\x1b[?u", "\x1b[=c",
		"\x1b[?1m", "\x1b[>1m", "\x1b[<1m", "\x1b[=1m", "\x1b[#1m", "\x1b[$1m", "\x1b[\"1m", "\x1b[1 m", "\x1b[1 q",
		"\x1b[?2026h", "\x1b[?2026l", "\x1b[?1004h", "\x1b[?1004l", "\x1b[?12l", "\x1b[?1001h", "\x1b[?1016h", "\x1b[?1048h",
		"\x1b[4h", "\x1b[20h", "\x1b[1049h", "\x1b[2J", "\x1b[H", "\x1b[K", "\x1b[1;2J",
		"\x1b]0;title\x07", "\x1b]52;c;aGVsbG8=\x1b\\", "\x1b]0;a[?1049hb\x07", "\x1b]133;A\x1b\\", "\x1b]10;?\x07",
		"\x1bP+q544e\x1b\\", "\x1bP$q\"p\x1b\\", "\x1b_Ga=base64\x1b\\", "\x1b^pm\x1b\\", "\x1bXsos\x07", "\x1b_apc[?1049h\x07",
		"\x1b[!p", "\x1b[1!p", "\x1b[?1!p", "\x1b[!!p", "\x1bc", "\x1b(Bc",
		"\x1b7", "\x1b8", "\x1b=", "\x1b>", "\x1b(B", "\x1b)0", "\x1b#8", "\x1b%G", "\x1b F", "\x1b\\", "\x1b\x1b",
		"\x18", "\x1a", "\x07", "\x7f", "\r\n", "中文😀", "plain text", "\x00", "\x9b", "\xc2\x9b",
	}
	var out []byte
	for i := 0; i < fragments; i++ {
		switch rng.IntN(10) {
		case 0: // 随机字节：切出残缺序列、半个 UTF-8 字符等
			out = append(out, ringStream(1+rng.IntN(24), rng.Uint64())...)
		case 1: // 随机形态的 CSI：任意参数字节与终字节
			out = append(out, '\x1b', '[')
			for j := rng.IntN(70); j > 0; j-- {
				out = append(out, trackerParamAlphabet[rng.IntN(len(trackerParamAlphabet))])
			}
			out = append(out, trackerFinalAlphabet[rng.IntN(len(trackerFinalAlphabet))])
		case 2: // 随机两字节转义
			out = append(out, '\x1b', byte(0x20+rng.IntN(0x5f)))
		default:
			out = append(out, vocab[rng.IntN(len(vocab))]...)
		}
	}
	return out
}

func TestTrackerPrefixWhitelist(t *testing.T) {
	sgr64 := "\x1b[" + strings.Repeat("1;", 30) + "1m" // 2 + 60 + 2 = 64
	sgr65 := "\x1b[" + strings.Repeat("1;", 31) + "m"  // 2 + 62 + 1 = 65
	sgr66 := "\x1b[" + strings.Repeat("1;", 31) + "1m" // 66
	cases := []struct{ name, input, want string }{
		{"空输入没有前缀", "", ""},
		{"只有默认态的 7 与 25 不产生前缀", "\x1b[?7h\x1b[?25h", ""},
		{"全部被跟踪的模式按固定顺序拼接",
			"\x1b[?1006h\x1b[?1003h\x1b[?25l\x1b[?7l\x1b[?2004h\x1b[?6h\x1b[?1h\x1b[1;31m\x1b[?1049h",
			"\x1b[?1049h\x1b[1;31m\x1b[?1h\x1b[?6h\x1b[?2004h\x1b[?7l\x1b[?25l\x1b[?1003h\x1b[?1006h"},
		{"只关自动换行", "\x1b[?7l", "\x1b[?7l\x1b[?25h"},
		{"只隐藏光标", "\x1b[?25l", "\x1b[?7h\x1b[?25l"},
		{"多条 SGR 按出现顺序保留原始字节", "中文\x1b[1m text \x1b[38;5;196m", "\x1b[1m\x1b[38;5;196m" + defaultsTail},
		{"空参数 SGR 是复位，记为语义等价的 ESC[0m", "\x1b[1m\x1b[m", "\x1b[1m\x1b[0m" + defaultsTail},
		{"冒号子参数原样保留", "\x1b[38:2:10:20:30;4:3m", "\x1b[38:2:10:20:30;4:3m" + defaultsTail},
		{"备用屏幕取最后置位者", "\x1b[?47h\x1b[?1047h", "\x1b[?1047h" + defaultsTail},
		{"备用屏幕被任一复位序列退出", "\x1b[?1049h\x1b[?47l", ""},
		{"鼠标协议取最后置位者", "\x1b[?9h\x1b[?1000h\x1b[?1002h\x1b[?1003h", defaultsTail + "\x1b[?1003h"},
		{"鼠标协议被任一复位序列清除", "\x1b[?1003h\x1b[?1000l", ""},
		{"鼠标编码取最后置位者", "\x1b[?1006h\x1b[?1015h\x1b[?1005h", defaultsTail + "\x1b[?1005h"},
		{"鼠标编码被任一复位序列清除", "\x1b[?1005h\x1b[?1006l", ""},
		{"一条序列带多个模式", "\x1b[?1;6;2004h\x1b[?7;25l", "\x1b[?1h\x1b[?6h\x1b[?2004h\x1b[?7l\x1b[?25l"},
		{"SGR 恰好 64 字节保留", sgr64, sgr64 + defaultsTail},
		{"SGR 65 字节不记录", sgr65, ""},
		{"SGR 66 字节不记录", sgr66, ""},
		{"过长的 CSI 不影响之后的序列", sgr66 + "\x1b[32m", "\x1b[32m" + defaultsTail},
		{"序列里夹着 C0 或 DEL 不记录", "\x1b[3\x001m\x1b[31\x7fm\x1b[4\n5m", ""},
		{"序列里的 C0 使 DEC 形态不成立", "\x1b[?25\x07l", ""},
		{"ESC 与 [ 之间夹着 C0 的不是 CSI", "\x1b\n[31m\x1b[32m", "\x1b[32m" + defaultsTail},
		{"RIS（ESC c）复位全部模式与 SGR", "\x1b[?1049h\x1b[31m\x1b[?7l\x1b[?1003h\x1bc", ""},
		{"RIS 只认 ESC c 本身", "\x1b[?1049h\x1b(Bc", "\x1b[?1049h" + defaultsTail},
		{"DECSTR（CSI ! p）复位 SGR 与 1、6、7、25、2004，保留备用屏幕与鼠标",
			"\x1b[?1049h\x1b[31m\x1b[?1h\x1b[?6h\x1b[?2004h\x1b[?7l\x1b[?25l\x1b[?1003h\x1b[!p",
			"\x1b[?1049h\x1b[?7h\x1b[?25h\x1b[?1003h"},
		{"DECSTR 的参数不参与识别", "\x1b[31m\x1b[1!p", ""},
		{"带私有标记或多余中间字节的 CSI p 不是 DECSTR", "\x1b[31m\x1b[?1!p\x1b[!!p\x1b[ !p", "\x1b[31m" + defaultsTail},
	}
	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			if got := trackerPrefixOf(tc.input); got != tc.want {
				t.Fatalf("前缀不符\n got: %q\nwant: %q", got, tc.want)
			}
			assertPrefixShape(t, tc.want, []byte(tc.input))
		})
	}

	t.Run("记录的 SGR 总量有界，最新的优先保留", func(t *testing.T) {
		var input strings.Builder
		var seqs []string
		for i := 0; i < 100; i++ {
			seq := "\x1b[" + strings.Repeat("1;", 28) + string(rune('0'+i%10)) + "m" // 每条 60 字节
			seqs = append(seqs, seq)
			input.WriteString(seq)
		}
		got := trackerPrefixOf(input.String())
		assertPrefixShape(t, got, []byte(input.String()))
		sgrPart := strings.TrimSuffix(got, defaultsTail)
		if !strings.HasSuffix(sgrPart, seqs[len(seqs)-1]) {
			t.Fatalf("最新的 SGR 被丢弃：%q", got)
		}
		if strings.Contains(got, seqs[0]) {
			t.Fatalf("最旧的 SGR 仍占着预算：%q", got)
		}
		if !strings.HasSuffix(input.String(), sgrPart) {
			t.Fatalf("保留的不是最新的连续若干条：%q", sgrPart)
		}
	})

	t.Run("prefix 不改变跟踪状态，返回的是独立切片", func(t *testing.T) {
		tr := newLagTracker()
		tr.feed([]byte("\x1b[?1049h\x1b[31m"))
		first := tr.prefix()
		for i := range first {
			first[i] = 'x'
		}
		if second := tr.prefix(); string(second) != "\x1b[?1049h\x1b[31m"+defaultsTail {
			t.Fatalf("第二次生成的前缀被第一次的返回值影响：%q", second)
		}
	})

	t.Run("性质：前缀只含白名单序列、不超过 512 字节、按固定顺序拼接", func(t *testing.T) {
		for seed := uint64(1); seed <= 5; seed++ {
			rng := rand.New(rand.NewPCG(seed, seed*7919))
			for i := 0; i < 400; i++ {
				stream := trackerFuzzStream(rng, 1+rng.IntN(40))
				assertPrefixShape(t, trackerPrefixOf(string(stream)), stream)
			}
		}
	})
}

func TestTrackerIgnoresQueriesAndPrivateMarkers(t *testing.T) {
	never := []string{
		// 终端查询
		"\x1b[6n", "\x1b[5n", "\x1b[c", "\x1b[>c", "\x1b[>0q", "\x1b[=c", "\x1b[0c", "\x1b[?1049$p", "\x1b[?u", "\x1b[=5u",
		// 带私有标记或中间字节的 CSI … m
		"\x1b[?1m", "\x1b[>1m", "\x1b[<1m", "\x1b[=1m", "\x1b[#1m", "\x1b[$1m", "\x1b[\"1m", "\x1b[1 m", "\x1b[1 q", "\x1b[?38;5;1m", "\x1b[>4;2m",
		// 不重发的模式：同步输出 2026、焦点上报 1004、闪烁 12、高亮鼠标 1001、SGR 像素鼠标 1016、保存光标 1048 等
		"\x1b[?2026h", "\x1b[?1004h", "\x1b[?12l", "\x1b[?1001h", "\x1b[?3h", "\x1b[?5h", "\x1b[?8h", "\x1b[?40h", "\x1b[?45h", "\x1b[?66h", "\x1b[?1016h", "\x1b[?1048h", "\x1b[?7727h",
		// 没有 ? 的数字模式是 ANSI 模式，不是 DEC 私有模式
		"\x1b[4h", "\x1b[20h", "\x1b[1049h",
		// DEC 私有形态要求 ? 之后是数字与分号
		"\x1b[?h", "\x1b[?;h", "\x1b[?1049:h",
	}
	for _, seq := range never {
		if got := trackerPrefixOf(seq); got != "" {
			t.Errorf("%q 不应被重发，前缀却为 %q", seq, got)
		}
	}
	if got := trackerPrefixOf(strings.Join(never, "")); got != "" {
		t.Fatalf("查询与私有标记连起来之后仍不应产生前缀：%q", got)
	}
	// 夹在已跟踪状态之间：结果与没有它们时逐字节相同，任何一条都没有进前缀。
	before, after := "\x1b[?1049h\x1b[31m", "\x1b[?1003h"
	input := before + strings.Join(never, "") + after
	got, want := trackerPrefixOf(input), "\x1b[?1049h\x1b[31m"+defaultsTail+"\x1b[?1003h"
	if got != want {
		t.Fatalf("查询改变了前缀\n got: %q\nwant: %q", got, want)
	}
	for _, seq := range never {
		if strings.Contains(got, seq) {
			t.Fatalf("查询 %q 进了前缀", seq)
		}
	}
	assertPrefixShape(t, got, []byte(input))
}

func TestTrackerSkipsOscDcsStrings(t *testing.T) {
	// 仿 CSI 字节不带 ESC。成段出现在字符串里时，跟踪器必须停在接受字符串内容的状态上，
	// 一条都不被当成序列——没有字符串状态的扫描器同样认不出它们，但会在状态断言上露馅。
	lookalike := "0;title[?1049h[31m[?1003h[?1h"
	ends := map[string]string{"\x07": "BEL", "\x1b\\": "ST"}
	for _, intro := range []string{"]", "P", "^", "_", "X"} {
		for end := range ends {
			t.Run("ESC"+intro+"…"+ends[end], func(t *testing.T) {
				tr := newLagTracker()
				tr.feed([]byte("\x1b" + intro))
				if tr.state != trackerString {
					t.Fatalf("ESC%s 没有进入字符串状态：%v", intro, tr.state)
				}
				// 内容分多次到达，夹着仿 CSI 字节与其他 C0：始终停在字符串状态，什么都不记录。
				for _, piece := range []string{lookalike[:7], "\n", lookalike[7:]} {
					tr.feed([]byte(piece))
					if tr.state != trackerString {
						t.Fatalf("字符串内容 %q 提前结束了字符串（状态 %v）", piece, tr.state)
					}
				}
				if got := string(tr.prefix()); got != "" {
					t.Fatalf("字符串内容被跟踪：%q", got)
				}
				// 终止符逐字节到达：BEL，或 ESC \（ST）。
				for i := 0; i < len(end); i++ {
					tr.feed([]byte{end[i]})
				}
				if tr.state != trackerGround {
					t.Fatalf("终止符之后没有回到普通状态：%v", tr.state)
				}
				if got := string(tr.prefix()); got != "" {
					t.Fatalf("终止符被当成序列：%q", got)
				}
				// 字符串正常结束，之后的序列照常跟踪。
				tr.feed([]byte("\x1b[?1049h\x1b[31m"))
				if got, want := string(tr.prefix()), "\x1b[?1049h\x1b[31m"+defaultsTail; got != want {
					t.Fatalf("字符串结束后跟踪器没有回到正常状态\n got: %q\nwant: %q", got, want)
				}
			})
		}
	}

	// 真实查询字符串：OSC 52／133／10／4、XTGETTCAP、DECRQSS、kitty APC、PM、SOS 永不被重发。
	queries := []string{
		"\x1b]52;c;aGVsbG8=\x07", "\x1b]133;A\x1b\\", "\x1b]10;?\x07", "\x1b]4;1;?\x07",
		"\x1bP+q544e\x1b\\", "\x1bP$q\"p\x1b\\", "\x1b_Gf=100,s=100;a=base64\x1b\\", "\x1b^pm\x1b\\", "\x1bXsos\x1b\\",
	}
	for _, q := range queries {
		if got := trackerPrefixOf(q); got != "" {
			t.Errorf("查询字符串 %q 产生了前缀 %q", q, got)
		}
		if got, want := trackerPrefixOf(q+"\x1b[32m"), "\x1b[32m"+defaultsTail; got != want {
			t.Errorf("查询字符串 %q 之后的前缀 %q，应为 %q", q, got, want)
		}
	}

	// 字符串内的其他 C0 不结束字符串：其中的仿 CSI 字节仍不被跟踪。
	if got, want := trackerPrefixOf("\x1b]0;a\nb[?1049h\x07\x1b[31m"), "\x1b[31m"+defaultsTail; got != want {
		t.Fatalf("字符串内的 C0 提前结束了字符串：%q", got)
	}
	// 没有终止符的字符串一直吞下去：BEL 以外的 C0、DEL、非 ASCII 与仿 CSI 字节都不结束它，
	// 什么都不记录。
	for _, intro := range []string{"]", "P", "^", "_", "X"} {
		tr := newLagTracker()
		tr.feed([]byte("\x1b" + intro + "unterminated\x00\x1f\x7f\xc2\x9b"))
		tr.feed([]byte("[?1049h[31m"))
		if tr.state != trackerString {
			t.Errorf("ESC%s 的未终止字符串被内容提前结束（状态 %v）", intro, tr.state)
		}
		if got := string(tr.prefix()); got != "" {
			t.Errorf("ESC%s 的未终止字符串内容被跟踪：%q", intro, got)
		}
	}

	// 字符串内的 ESC 按 DEC 解析器与 xterm.js 6.0.0 的全局规则结束字符串并开启新序列，
	// ESC \ 就是 ST，因此 ESC 之后开始的模式设置与真实终端一致地被跟踪。
	for str, want := range map[string]string{
		"\x1b]0;abc\x1b[?1049h":  "\x1b[?1049h" + defaultsTail,
		"\x1bP+q544e\x1b[?1049h": "\x1b[?1049h" + defaultsTail,
		"\x1b_apc\x1b[31m":       "\x1b[31m" + defaultsTail,
		"\x1b^pm\x1b[?2004h":     "\x1b[?2004h" + defaultsTail,
		"\x1bXsos\x1b[?6h":       "\x1b[?6h" + defaultsTail,
	} {
		if got := trackerPrefixOf(str); got != want {
			t.Errorf("%q 之后应跟踪新序列\n got: %q\nwant: %q", str, got, want)
		}
	}

	// CAN／SUB 取消进行中的字符串与序列：被取消的 SGR 不记录，之后的序列照常跟踪。
	for str, want := range map[string]string{
		"\x1b]0;abc\x18\x1b[31m": "\x1b[31m" + defaultsTail,
		"\x1bPq\x1a\x1b[31m":     "\x1b[31m" + defaultsTail,
		"\x1b[3\x1a1m\x1b[?1h":   "\x1b[?1h" + defaultsTail,
		"\x1b[?10\x18\x1b[?1h":   "\x1b[?1h" + defaultsTail,
		"\x1b(\x18\x1b[31m":      "\x1b[31m" + defaultsTail,
		"\x1b\x18\x1b[31m":       "\x1b[31m" + defaultsTail,
		"\x1b[31m\x1b(\x18":      "\x1b[31m" + defaultsTail,
	} {
		if got := trackerPrefixOf(str); got != want {
			t.Errorf("%q 被取消后前缀为 %q，应为 %q", str, got, want)
		}
	}

	// 上限 4096 字节：字符串吞到这个长度仍未结束就不再视为字符串。
	tr := newLagTracker()
	tr.feed([]byte("\x1b]" + strings.Repeat("a", 4095)))
	if tr.state != trackerString {
		t.Fatalf("未到上限就离开了字符串状态：%v", tr.state)
	}
	tr.feed([]byte("a"))
	if tr.state != trackerGround {
		t.Fatalf("超过 4096 字节仍在字符串状态：%v", tr.state)
	}
	// 离开字符串状态后：不带 ESC 的仿 CSI 字节依旧不是序列，真正的序列照常跟踪。
	tr.feed([]byte("[?1049h"))
	if got := string(tr.prefix()); got != "" {
		t.Fatalf("仿 CSI 字节被跟踪：%q", got)
	}
	tr.feed([]byte("\x1b[?1049h"))
	if got := string(tr.prefix()); got != "\x1b[?1049h"+defaultsTail {
		t.Fatalf("超过上限之后的序列未被跟踪：%q", got)
	}
}

func TestTrackerHandlesSplitSequences(t *testing.T) {
	sample := "root@host:~$ \x1b[?2004h\x1b[?1h\x1b[?1049h\x1bP+q544e\x1b\\\x1b[?1000;1006h\x1b[1;38;2;10;20;30m中文😀\x1b[6n\x1b]0;标题\x07\x1b[?7l\x1b[?47l\x1b[m"
	whole := trackerPrefixOf(sample)
	want := "\x1b[1;38;2;10;20;30m\x1b[0m\x1b[?1h\x1b[?2004h\x1b[?7l\x1b[?25h\x1b[?1000h\x1b[?1006h"
	if whole != want {
		t.Fatalf("整段喂入的前缀不符\n got: %q\nwant: %q", whole, want)
	}
	assertPrefixShape(t, whole, []byte(sample))

	fed := func(chunks ...[]byte) string {
		tr := newLagTracker()
		for _, c := range chunks {
			tr.feed(c)
		}
		return string(tr.prefix())
	}
	data := []byte(sample)
	// 逐字节。
	chunks := make([][]byte, len(data))
	for i, b := range data {
		chunks[i] = []byte{b}
	}
	if got := fed(chunks...); got != whole {
		t.Fatalf("逐字节喂入结果不同：%q", got)
	}
	// 任意位置切成两段：序列在任意一处断开都不影响结果。
	for i := 0; i <= len(data); i++ {
		if got := fed(data[:i], data[i:]); got != whole {
			t.Fatalf("在第 %d 字节处切开结果不同：%q", i, got)
		}
	}
	// 伪随机流、伪随机分块：与整段喂入一致。
	rng := rand.New(rand.NewPCG(11, 22))
	for i := 0; i < 400; i++ {
		fuzz := trackerFuzzStream(rng, 1+rng.IntN(60))
		reference := trackerPrefixOf(string(fuzz))
		assertPrefixShape(t, reference, fuzz)
		tr := newLagTracker()
		for len(fuzz) > 0 {
			n := min(1+rng.IntN(9), len(fuzz))
			tr.feed(fuzz[:n])
			fuzz = fuzz[n:]
		}
		if got := string(tr.prefix()); got != reference {
			t.Fatalf("分块喂入结果不同\n got: %q\nwant: %q", got, reference)
		}
	}

	// 经环形缓冲按 16 KiB 整块淘汰喂入：序列跨块边界时的状态与把被淘汰前缀整段喂入一致。
	block, capBytes := TERMINAL_REPLAY_BLOCK_BYTES, TERMINAL_REPLAY_BYTES
	for seed := uint64(1); seed <= 6; seed++ {
		var out []byte
		rng := rand.New(rand.NewPCG(seed, seed*31))
		for len(out) < capBytes+3*block {
			out = append(out, trackerFuzzStream(rng, 20)...)
			out = append(out, bytes.Repeat([]byte(" "), rng.IntN(2000))...)
		}
		all := out[:capBytes+3*block]
		out = all
		ringTr := newLagTracker()
		ring := newReplayRing(ringTr.feed)
		for len(out) > 0 {
			n := min(1+rng.IntN(40000), len(out))
			ring.write(out[:n])
			out = out[n:]
		}
		if ring.base != int64(3*block) {
			t.Fatalf("种子 %d：base=%d，应为 %d", seed, ring.base, 3*block)
		}
		direct := newLagTracker()
		direct.feed(all[:3*block])
		if got, want := string(ringTr.prefix()), string(direct.prefix()); got != want {
			t.Fatalf("种子 %d：按块淘汰喂入与前缀整段喂入不一致\n got: %q\nwant: %q", seed, got, want)
		}
	}

	// 一条序列恰好跨在块边界上（ESC [ ? 在块尾，1049h 在下一块）。
	straddle := append(bytes.Repeat([]byte("x"), block-3), []byte("\x1b[?1049h\x1b[31m")...)
	straddle = append(straddle, bytes.Repeat([]byte("y"), capBytes+2*block-len(straddle))...)
	tr := newLagTracker()
	ring := newReplayRing(tr.feed)
	ring.write(straddle)
	if ring.base != int64(2*block) {
		t.Fatalf("base=%d，应为 %d", ring.base, 2*block)
	}
	if got := string(tr.prefix()); got != "\x1b[?1049h\x1b[31m"+defaultsTail {
		t.Fatalf("跨块的序列未被跟踪：%q", got)
	}
}
