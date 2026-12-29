package cron

import (
	"encoding/json"
	"io"
	"net/http"
	"sync"
	"time"

	"elysian/server/internal/shared"
)

// 通知只使快照失效。订阅成功后客户端重新取快照，无需保存历史帧。
type changeHub struct {
	mu      sync.Mutex
	clients map[chan string]struct{}
	closed  bool
}

func (h *changeHub) subscribe() (chan string, func()) {
	h.mu.Lock()
	defer h.mu.Unlock()
	if h.closed || len(h.clients) >= 64 {
		return nil, nil
	}
	if h.clients == nil {
		h.clients = make(map[chan string]struct{})
	}
	ch := make(chan string, 32)
	h.clients[ch] = struct{}{}
	return ch, func() { h.mu.Lock(); delete(h.clients, ch); h.mu.Unlock() }
}

func (h *changeHub) publish(id, kind string) {
	h.mu.Lock()
	defer h.mu.Unlock()
	if len(h.clients) == 0 {
		return
	}
	data, _ := json.Marshal(map[string]string{"jobId": id, "kind": kind})
	frame := "data: " + string(data) + "\n\n"
	for ch := range h.clients {
		select {
		case ch <- frame:
		default:
			delete(h.clients, ch)
			close(ch)
		}
	}
}

func (h *changeHub) close() {
	h.mu.Lock()
	defer h.mu.Unlock()
	h.closed = true
	for ch := range h.clients {
		close(ch)
		delete(h.clients, ch)
	}
}

func (h *changeHub) serve(w http.ResponseWriter, r *http.Request) {
	ch, leave := h.subscribe()
	if ch == nil {
		shared.SendError(w, http.StatusServiceUnavailable, "定时任务订阅暂不可用")
		return
	}
	defer leave()
	w.Header().Set("Content-Type", "text/event-stream; charset=utf-8")
	w.Header().Set("Cache-Control", "no-cache, no-transform")
	w.Header().Set("X-Accel-Buffering", "no")
	rc := http.NewResponseController(w)
	write := func(frame string) bool {
		_ = rc.SetWriteDeadline(time.Now().Add(15 * time.Second))
		defer rc.SetWriteDeadline(time.Time{})
		_, err := io.WriteString(w, frame)
		return err == nil && rc.Flush() == nil
	}
	if !write("retry: 3000\n\n") {
		return
	}
	tick := time.NewTicker(15 * time.Second)
	defer tick.Stop()
	for {
		select {
		case <-r.Context().Done():
			return
		case frame, ok := <-ch:
			if !ok || !write(frame) {
				return
			}
		case <-tick.C:
			if !write(": heartbeat\n\n") {
				return
			}
		}
	}
}
