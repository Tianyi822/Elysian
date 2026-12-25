package metrics

import (
	"net/http"
	"net/http/httptest"
	"testing"
	"time"
)

func TestSampleHubCloseUnblocksSubscriberAndRejectsNewSubscribes(t *testing.T) {
	hub := newSampleHub(time.Now)
	frames, cancel, err := hub.subscribe("")
	if err != nil {
		t.Fatalf("首次订阅失败：%v", err)
	}
	defer cancel()

	hub.Close()
	select {
	case _, ok := <-frames:
		if ok {
			t.Fatal("关闭后不应继续收到帧")
		}
	case <-time.After(time.Second):
		t.Fatal("Close 未关闭订阅者通道")
	}

	if _, _, err := hub.subscribe(""); err == nil {
		t.Fatal("关闭后新订阅应返回错误")
	}

	svc := &Service{hub: hub}
	h := &handlers{service: svc}
	rec := httptest.NewRecorder()
	h.events(rec, httptest.NewRequest(http.MethodGet, "/api/events", nil))
	if rec.Code != http.StatusServiceUnavailable {
		t.Fatalf("关闭后 /api/events 应回 503，实际 %d", rec.Code)
	}
}
