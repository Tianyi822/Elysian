package terminals

import (
	"encoding/json"
	"strings"
	"testing"
)

func TestRawControlFrames(t *testing.T) {
	for _, input := range []string{`{"type":"resize","cols":100,"rows":30}`, `{"type":"ack","bytes":32768}`, `{"type":"ping"}`, `{"type":"claim"}`} {
		if _, ok, reason := parseClientFrame([]byte(input)); !ok {
			t.Fatalf("%s: %s", input, reason)
		}
	}
	for _, input := range []string{`{"type":"input","data":"ls"}`, `{"type":"interrupt"}`, `{"type":"resize","cols":0,"rows":30}`, `{"type":"resize","cols":1001,"rows":30}`, `{"type":"resize","cols":3.5,"rows":30}`, `{"type":"ack","bytes":0}`, `{"type":"ack","bytes":262145}`, `null`, `[]`, `not json`, strings.Repeat("x", 8193)} {
		if _, ok, _ := parseClientFrame([]byte(input)); ok {
			t.Fatalf("accepted %s", input)
		}
	}
}

func TestReadyHasNoEmulatedPromptOrCompletion(t *testing.T) {
	const hostReady = `{"type":"ready","protocol":3,"session":{"id":"id","kind":"host","user":"root","hostLabel":"h"},"cols":100,"rows":30,"attached":1,"input":true,"own":true}`
	encoded, err := json.Marshal(frameReady{
		Type: "ready", Protocol: terminalProtocol,
		Session: frameSession{ID: "id", Kind: "host", User: "root", HostLabel: "h"},
		Cols:    TERMINAL_COLS, Rows: TERMINAL_ROWS,
		Attached: 1, Input: true, Own: true,
	})
	if err != nil || string(encoded) != hostReady {
		t.Fatalf("ready: %s %v（期望 %s）", encoded, err, hostReady)
	}
	// 容器会话的 ready 带 containerId。
	encoded, err = json.Marshal(frameReady{
		Type: "ready", Protocol: terminalProtocol,
		Session:  frameSession{ID: "id", Kind: "container", User: "root", HostLabel: "h", ContainerID: strings.Repeat("c", 64)},
		Attached: 1, Input: true, Own: true,
	})
	if err != nil || !strings.Contains(string(encoded), `"containerId"`) {
		t.Fatalf("container ready: %s %v", encoded, err)
	}
}

func TestAttachedFrameShape(t *testing.T) {
	encoded, err := json.Marshal(frameAttached{
		Type: "attached", Protocol: terminalProtocol,
		Session: frameSession{ID: "id", Kind: "container", User: "root", HostLabel: "h", ContainerID: strings.Repeat("c", 64)},
		From:    16, End: 800, Truncated: true, PrefixBytes: 24,
		Cols: 120, Rows: 40, Attached: 2, Input: false, Own: false,
	})
	if err != nil {
		t.Fatal(err)
	}
	for _, want := range []string{`"type":"attached"`, `"protocol":3`, `"kind":"container"`, `"from":16`, `"end":800`, `"truncated":true`, `"prefixBytes":24`, `"cols":120`, `"rows":40`, `"attached":2`, `"input":false`, `"own":false`} {
		if !strings.Contains(string(encoded), want) {
			t.Fatalf("attached 缺 %s：%s", want, encoded)
		}
	}
}

func TestFirstFrameParsing(t *testing.T) {
	frame, ok, reason := parseFirstFrame([]byte(`{"type":"open"}`))
	if !ok || reason != "" || frame.typ != firstFrameOpen {
		t.Fatalf("open 首帧：%+v ok=%v %q", frame, ok, reason)
	}
	frame, ok, reason = parseFirstFrame([]byte(`{"type":"attach","session":"0123abcd-1234-4abc-8def-0123abcdabcd"}`))
	if !ok || frame.typ != firstFrameAttach || frame.session != "0123abcd-1234-4abc-8def-0123abcdabcd" || frame.hasOffset {
		t.Fatalf("attach 首帧（缺省偏移）：%+v ok=%v %q", frame, ok, reason)
	}
	frame, ok, reason = parseFirstFrame([]byte(`{"type":"attach","session":"0123abcd-1234-4abc-8def-0123abcdabcd","offset":1024}`))
	if !ok || !frame.hasOffset || frame.offset != 1024 {
		t.Fatalf("attach 首帧（带偏移）：%+v ok=%v %q", frame, ok, reason)
	}
	for _, input := range []string{
		`{"type":"attach","session":""}`,
		`{"type":"attach"}`,
		`{"type":"attach","session":"短"}`,
		`{"type":"attach","session":"0123abcd-1234-4abc-8def-0123abcdabcd0"}`,
		`{"type":"attach","session":"0123abcd-1234-4abc-8def-0123abcdabcd","offset":-1}`,
		`{"type":"attach","session":"0123abcd-1234-4abc-8def-0123abcdabcd","offset":1.5}`,
		`{"type":"ping"}`,
		`{"type":"resize","cols":100,"rows":30}`,
		`{"type":"claim"}`,
		`[]`,
		`not json`,
		strings.Repeat("x", 8193),
	} {
		if _, ok, reason := parseFirstFrame([]byte(input)); ok {
			t.Fatalf("accepted %s", input)
		} else if !strings.Contains("终端消息不是有效 JSON 终端消息过大 终端接管请求无效 终端消息类型不允许", reason) {
			t.Fatalf("%s 的原因不符：%q", input, reason)
		}
	}
}
