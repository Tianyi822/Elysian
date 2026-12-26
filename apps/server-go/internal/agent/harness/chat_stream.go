package harness

import (
	"encoding/json"
	"net/http"
	"time"

	hstate "elysian/server/internal/agent/harness/state"

	"github.com/go-chi/chi/v5"
)

const (
	chatStreamCoalesceInterval = 100 * time.Millisecond
	chatStreamFallbackInterval = 2 * time.Second
)

// 短连接只读流：优先按 Run 变更广播唤醒并在 100ms 窗口内合并高频增量，空闲时仅按
// 2 秒兜底核对；重连发送当前快照，不重放模型请求。每 30 秒重连；装配层绑定登录撤销
// 与被动复验，写入超时及页面离开也会回收连接。
func streamChatOutput(_ runtimeService, agent agentRuntimeService, w http.ResponseWriter, req *http.Request) {
	if req.Context().Err() != nil {
		return
	}
	id := chi.URLParam(req, "id")
	var changes <-chan struct{}
	if sub, ok := agent.(chatChangeSubscriber); ok {
		var unsub func()
		changes, unsub = sub.SubscribeChatRun(id)
		defer unsub()
	}
	read := func() (hstate.ChatOutput, error) {
		return agent.ChatSnapshot(req.Context(), id)
	}
	output, err := read()
	if err != nil {
		writeRuntimeError(w, err)
		return
	}
	lastRead := time.Now()
	w.Header().Set("Content-Type", "text/event-stream; charset=utf-8")
	w.Header().Set("X-Accel-Buffering", "no")
	controller := http.NewResponseController(w)
	defer controller.SetWriteDeadline(time.Time{})
	send := func(event string, data []byte) bool {
		if req.Context().Err() != nil {
			return false
		}
		_ = controller.SetWriteDeadline(time.Now().Add(5 * time.Second))
		if _, err := w.Write(append(append([]byte("event: "+event+"\ndata: "), data...), '\n', '\n')); err != nil {
			return false
		}
		return controller.Flush() == nil
	}
	pollInterval := chatStreamCoalesceInterval
	if changes != nil {
		pollInterval = chatStreamFallbackInterval
	}
	fallbackTick := time.NewTicker(pollInterval)
	defer fallbackTick.Stop()
	heartbeat := time.NewTicker(10 * time.Second)
	defer heartbeat.Stop()
	deadline := time.NewTimer(30 * time.Second)
	defer deadline.Stop()

	var coalesceTimer *time.Timer
	var coalesceC <-chan time.Time
	stopCoalesce := func() {
		if coalesceTimer != nil {
			if !coalesceTimer.Stop() {
				select {
				case <-coalesceTimer.C:
				default:
				}
			}
			coalesceTimer = nil
			coalesceC = nil
		}
	}
	defer stopCoalesce()

	previous := ""
	for {
		data, _ := json.Marshal(output)
		if string(data) != previous {
			if !send("output", data) {
				return
			}
			previous = string(data)
		}
		if output.Done {
			return
		}
		select {
		case <-req.Context().Done():
			return
		case <-deadline.C:
			return
		case <-heartbeat.C:
			if !send("ping", []byte("{}")) {
				return
			}
		case _, ok := <-changes:
			if !ok {
				changes = nil
			}
			elapsed := time.Since(lastRead)
			if elapsed >= chatStreamCoalesceInterval {
				stopCoalesce()
				output, err = read()
				if err != nil {
					return
				}
				lastRead = time.Now()
			} else if coalesceTimer == nil {
				coalesceTimer = time.NewTimer(chatStreamCoalesceInterval - elapsed)
				coalesceC = coalesceTimer.C
			}
		case <-coalesceC:
			coalesceTimer = nil
			coalesceC = nil
			output, err = read()
			if err != nil {
				return
			}
			lastRead = time.Now()
		case <-fallbackTick.C:
			stopCoalesce()
			output, err = read()
			if err != nil {
				return
			}
			lastRead = time.Now()
		}
	}
}
