package docker

import (
	"context"
	"net/http"
	"net/http/httptest"
	"testing"
	"time"

	"elysian/server/internal/seam"
)

func TestEventsHubCloseUnblocksSSEAndSetsNoBuffering(t *testing.T) {
	engine := newFakeEngine(func(engineCall) (int, string, bool) { return 200, "[]", true })
	engine.streamFn = func(ctx context.Context, call engineCall, onChunk func([]byte)) (seam.EngineResponse, error) {
		<-ctx.Done()
		return seam.EngineResponse{}, ctx.Err()
	}
	hub := newEventsHub(eventsHubConfig{
		transport: engine,
		schedule:  func(fn func(), ms int) func() { return func() {} },
	})
	handler := sseHandler(hub)
	srv := httptest.NewServer(handler)
	defer srv.Close()

	resp, err := srv.Client().Get(srv.URL)
	if err != nil {
		t.Fatalf("连接容器 SSE 失败：%v", err)
	}
	defer resp.Body.Close()
	if got := resp.Header.Get("X-Accel-Buffering"); got != "no" {
		t.Fatalf("X-Accel-Buffering=%q，期望 no", got)
	}

	eof := make(chan struct{})
	go func() {
		defer close(eof)
		buf := make([]byte, 256)
		for {
			if _, readErr := resp.Body.Read(buf); readErr != nil {
				return
			}
		}
	}()

	hub.Close()
	select {
	case <-eof:
	case <-time.After(2 * time.Second):
		t.Fatal("eventsHub.Close 未中断活跃容器 SSE 连接")
	}

	rec := httptest.NewRecorder()
	handler.ServeHTTP(rec, httptest.NewRequest(http.MethodGet, "/events", nil))
	if rec.Code != http.StatusServiceUnavailable {
		t.Fatalf("关闭后新 SSE 连接应回 503，实际 %d", rec.Code)
	}

	hub.onDockerLine(`{"Type":"image","Action":"pull"}`)
	hub.onDockerLine(`{"Type":"container","Action":"start","id":"abc123"}`)
	hub.mu.Lock()
	imgTimer := hub.imageResyncCancel
	debounceCount := len(hub.containerDebounce)
	hub.mu.Unlock()
	if imgTimer != nil || debounceCount != 0 {
		t.Fatalf("关闭后的引擎事件不得再调度定时器：imgTimer=%v debounceCount=%d", imgTimer != nil, debounceCount)
	}
}
