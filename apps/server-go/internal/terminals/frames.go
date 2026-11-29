package terminals

import (
	"encoding/json"
	"regexp"

	"elysian/server/internal/shared"
)

const (
	clientFrameResize = "resize"
	clientFrameAck    = "ack"
	clientFramePing   = "ping"
	clientFrameClaim  = "claim"
)

// terminalProtocol 协议号：v3（首帧 open／attach，接管与多连接）。
const terminalProtocol = 3

type clientFrame struct {
	typ               string
	cols, rows, bytes int
}

func parseClientFrame(text []byte) (clientFrame, bool, string) {
	if len(text) == 0 || len(text) > TERMINAL_FRAME_MAX_BYTES {
		return clientFrame{}, false, "终端消息过大"
	}
	var frame struct {
		Type  string `json:"type"`
		Cols  int    `json:"cols"`
		Rows  int    `json:"rows"`
		Bytes int    `json:"bytes"`
	}
	if json.Unmarshal(text, &frame) != nil {
		return clientFrame{}, false, "终端消息不是有效 JSON"
	}
	f := clientFrame{typ: frame.Type, cols: frame.Cols, rows: frame.Rows, bytes: frame.Bytes}
	switch f.typ {
	case clientFrameResize:
		if f.cols < 1 || f.cols > 1000 || f.rows < 1 || f.rows > 1000 {
			return clientFrame{}, false, "终端窗口尺寸无效"
		}
	case clientFrameAck:
		if f.bytes < 1 || f.bytes > TERMINAL_CREDIT_BYTES {
			return clientFrame{}, false, "终端输出确认无效"
		}
	case clientFramePing, clientFrameClaim:
	default:
		return clientFrame{}, false, "终端消息类型不允许"
	}
	return f, true, ""
}

// ---------- 首帧（升级后的第一条消息）：open 或 attach ----------

const (
	firstFrameOpen   = "open"
	firstFrameAttach = "attach"
)

// uuidV4Shape 会话 ID 必须是 UUIDv4 形状（非空、≤64 字节）；随机标识统一小写。
var uuidV4Shape = regexp.MustCompile(`^[0-9a-f]{8}-[0-9a-f]{4}-4[0-9a-f]{3}-[89ab][0-9a-f]{3}-[0-9a-f]{12}$`)

type firstFrame struct {
	typ       string // firstFrameOpen | firstFrameAttach
	session   string // 仅 attach：会话 ID
	offset    int64  // 仅 attach：可选，缺省 0
	hasOffset bool
}

// parseFirstFrame 首帧校验：文本帧且是 open／attach；attach 的会话 ID 非空、≤64 字节、
// UUIDv4 形状，offset 是 0 ≤ offset 的整数（不超过流末端的判定在接管时做）。
// 失败返回的 reason 即 1008 关闭原因。
func parseFirstFrame(text []byte) (firstFrame, bool, string) {
	if len(text) == 0 || len(text) > TERMINAL_FRAME_MAX_BYTES {
		return firstFrame{}, false, "终端消息过大"
	}
	var frame struct {
		Type    string  `json:"type"`
		Session *string `json:"session"`
		Offset  *int64  `json:"offset"`
	}
	if json.Unmarshal(text, &frame) != nil {
		return firstFrame{}, false, "终端消息不是有效 JSON"
	}
	switch frame.Type {
	case firstFrameOpen:
		return firstFrame{typ: firstFrameOpen}, true, ""
	case firstFrameAttach:
		invalid := func() (firstFrame, bool, string) { return firstFrame{}, false, attachInvalidReason }
		if frame.Session == nil || *frame.Session == "" || len(*frame.Session) > 64 || !uuidV4Shape.MatchString(*frame.Session) {
			return invalid()
		}
		result := firstFrame{typ: firstFrameAttach, session: *frame.Session}
		if frame.Offset != nil {
			if *frame.Offset < 0 {
				return invalid()
			}
			result.offset, result.hasOffset = *frame.Offset, true
		}
		return result, true, ""
	default:
		return firstFrame{}, false, "终端消息类型不允许"
	}
}

// ---------- 服务端帧 ----------

type terminalFrame interface{ isTerminalFrame() }

type framePong struct {
	Type string `json:"type"`
}

func (framePong) isTerminalFrame() {}

var pongFrame = framePong{Type: "pong"}

type frameSession struct {
	ID          string `json:"id"`
	Kind        string `json:"kind"`
	User        string `json:"user"`
	HostLabel   string `json:"hostLabel"`
	ContainerID string `json:"containerId,omitempty"` // 仅容器会话
}

// frameReady open 成功且进程就绪；随后二进制从流起点连续发送。打开者随即持有输入权。
type frameReady struct {
	Type     string       `json:"type"`
	Protocol int          `json:"protocol"`
	Session  frameSession `json:"session"`
	Cols     int          `json:"cols"`
	Rows     int          `json:"rows"`
	Attached int          `json:"attached"`
	Input    bool         `json:"input"`
	Own      bool         `json:"own"`
}

func (frameReady) isTerminalFrame() {}

// frameAttached attach 成功；随后二进制从 from 起连续发送到 end 并继续实时输出。
type frameAttached struct {
	Type        string       `json:"type"`
	Protocol    int          `json:"protocol"`
	Session     frameSession `json:"session"`
	From        int64        `json:"from"`
	End         int64        `json:"end"`
	Truncated   bool         `json:"truncated"`
	PrefixBytes int          `json:"prefixBytes"`
	Cols        int          `json:"cols"`
	Rows        int          `json:"rows"`
	Attached    int          `json:"attached"`
	Input       bool         `json:"input"`
	Own         bool         `json:"own"`
}

func (frameAttached) isTerminalFrame() {}

type frameResized struct {
	Type string `json:"type"`
	Cols int    `json:"cols"`
	Rows int    `json:"rows"`
}

func (frameResized) isTerminalFrame() {}

type framePeers struct {
	Type     string `json:"type"`
	Attached int    `json:"attached"`
}

func (framePeers) isTerminalFrame() {}

type frameControl struct {
	Type  string `json:"type"`
	Input bool   `json:"input"`
}

func (frameControl) isTerminalFrame() {}

type frameExit struct {
	Type     string `json:"type"`
	ExitCode int    `json:"exitCode"`
}

func (frameExit) isTerminalFrame() {}

var (
	claimGrantedFrame = frameControl{Type: "control", Input: true}
	claimRevokedFrame = frameControl{Type: "control", Input: false}
)

// marshalFrame 编码服务端帧；失败由调用方按写出失败处理（只关这一条连接）。
func marshalFrame(frame terminalFrame) ([]byte, error) {
	return shared.MarshalJSON(frame)
}
