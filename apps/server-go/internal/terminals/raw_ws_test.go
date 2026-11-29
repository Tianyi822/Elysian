package terminals

import (
	"bytes"
	"encoding/json"
	"net/http"
	"net/http/httptest"
	"strings"
	"sync"
	"testing"
	"time"

	"github.com/gorilla/websocket"

	"elysian/server/internal/seam"
)

// The browser-facing protocol is exercised against a real Linux PTY. xterm
// rendering is tested by the web suite; this verifies unmodified transport
// （v3 首帧 open → ready → 字节往返 → resize → 自然退出）。
func TestRawWebSocketNativeShellRoundtrip(t *testing.T) {
	home := t.TempDir()
	identity := func() seam.TerminalIdentity {
		return seam.TerminalIdentity{User: "test", HostLabel: "linux", HomeDir: home}
	}
	reg, kit := NewRegistry(RegistryDeps{
		Host:         newHostDeps(),
		HostIdentity: identity,
		Epoch:        func() (string, error) { return "none", nil },
	})
	t.Cleanup(func() { _ = reg.Close(shutdownReason, 3*time.Second) })
	server := httptest.NewServer(newRouterWithRegistry(Deps{Available: true}, reg, kit))
	defer server.Close()
	headers := http.Header{"Origin": []string{server.URL}}
	client, _, err := websocket.DefaultDialer.Dial("ws"+strings.TrimPrefix(server.URL, "http")+"/ws?protocol=3", headers)
	if err != nil {
		t.Fatal(err)
	}
	defer client.Close()
	// v3 首帧：open。
	if err := client.WriteMessage(websocket.TextMessage, []byte(`{"type":"open"}`)); err != nil {
		t.Fatal(err)
	}
	_, ready, err := client.ReadMessage()
	if err != nil {
		t.Fatal(err)
	}
	var frame frameReady
	if json.Unmarshal(ready, &frame) != nil || frame.Protocol != 3 || frame.Session.Kind != "host" || !frame.Input || !frame.Own {
		t.Fatalf("ready %s", ready)
	}
	var writeMu sync.Mutex
	write := func(typ int, data []byte) error {
		writeMu.Lock()
		defer writeMu.Unlock()
		return client.WriteMessage(typ, data)
	}
	var mu sync.Mutex
	var output bytes.Buffer
	done := make(chan struct{})
	go func() {
		defer close(done)
		for {
			kind, data, err := client.ReadMessage()
			if err != nil {
				return
			}
			if kind == websocket.BinaryMessage {
				mu.Lock()
				output.Write(data)
				mu.Unlock()
				ack, _ := json.Marshal(map[string]any{"type": "ack", "bytes": len(data)})
				if write(websocket.TextMessage, ack) != nil {
					return
				}
			}
		}
	}()
	if err := write(websocket.TextMessage, []byte(`{"type":"resize","cols":113,"rows":37}`)); err != nil {
		t.Fatal(err)
	}
	if err := write(websocket.BinaryMessage, []byte("printf '__WS:%s__\\n' '中文'; stty size; printf '\\033[31mCOLOR\\033[0m'\r")); err != nil {
		t.Fatal(err)
	}
	waitFor(t, func() bool {
		mu.Lock()
		defer mu.Unlock()
		text := output.String()
		return strings.Contains(text, "__WS:中文__") && strings.Contains(text, "37 113") && strings.Contains(text, "\x1b[31mCOLOR\x1b[0m")
	}, "raw WS byte/resize roundtrip failed")
	if err := write(websocket.BinaryMessage, []byte("exit 0\r")); err != nil {
		t.Fatal(err)
	}
	select {
	case <-done:
	case <-time.After(10 * time.Second):
		t.Fatal("websocket exit did not close")
	}
	waitFor(t, func() bool { return reg.count() == 0 }, "raw websocket left active process")
}
