package app

import (
	"context"
	"errors"
	"net/http"
	"net/http/httptest"
	"strings"
	"sync/atomic"
	"testing"
	"time"

	"elysian/server/internal/auth"
	"elysian/server/internal/config"
	"elysian/server/internal/seam"
)

func TestLocalDemoAgentReportsUnavailableWithoutStartingResources(t *testing.T) {
	handler, closeResource, err := newProductionHarness(&config.Config{}, nil)
	if err != nil || closeResource != nil {
		t.Fatalf("演示模式不得创建资源：%v", err)
	}
	rec := httptest.NewRecorder()
	handler.ServeHTTP(rec, httptest.NewRequest(http.MethodGet, "/runtime", nil))
	if rec.Code != http.StatusOK || !strings.Contains(rec.Body.String(), `"available":false`) {
		t.Fatalf("应报告不可用：%d %s", rec.Code, rec.Body.String())
	}
	rec = httptest.NewRecorder()
	handler.ServeHTTP(rec, sameOriginRequest(http.MethodPost, "/runs", `{}`))
	if rec.Code != http.StatusServiceUnavailable {
		t.Fatalf("演示任务不能伪装为已创建：%d %s", rec.Code, rec.Body.String())
	}
}

func TestAgentAssemblyIsBehindSessionGuard(t *testing.T) {
	var requests, closes atomic.Int32
	factory := func(*config.Config, seam.DockerViews) (http.Handler, func(context.Context) error, error) {
		return http.HandlerFunc(func(w http.ResponseWriter, _ *http.Request) { requests.Add(1); w.WriteHeader(http.StatusNoContent) }),
			func(context.Context) error { closes.Add(1); return nil }, nil
	}
	runtime, err := newAssembly(&config.Config{}, &fakeLogsService{}, auth.Deps{Enabled: true, Credentials: fakeCredentialsStore{}, Sessions: auth.NewMemorySessionStore(nil)}, factory)
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { _ = runtime.Close(context.Background()) })
	for _, target := range []string{"/api/agent/runtime", "/api/agent/runs", "/api/agent/sessions", "/api/agent/sessions/s/messages", "/api/agent/runs/r/model-requests", "/api/agent/runs/r/output", "/api/agent/memory-spaces", "/api/agent/memory-extractions", "/api/agent/wiki/spaces", "/api/agent/sessions/s/authorizations"} {
		rec := httptest.NewRecorder()
		runtime.ServeHTTP(rec, httptest.NewRequest(http.MethodGet, target, nil))
		if rec.Code != http.StatusUnauthorized {
			t.Fatalf("%s 必须鉴权：%d", target, rec.Code)
		}
	}
	rec := httptest.NewRecorder()
	runtime.ServeHTTP(rec, httptest.NewRequest(http.MethodDelete, "/api/agent/sessions/s/authorizations/a", nil))
	if rec.Code != http.StatusUnauthorized {
		t.Fatalf("旧授权撤回路径必须鉴权：%d", rec.Code)
	}
	if requests.Load() != 0 {
		t.Fatal("未登录请求进入了 Agent 路由")
	}
	if err := runtime.Close(context.Background()); err != nil {
		t.Fatal(err)
	}
	if err := runtime.Close(context.Background()); err != nil {
		t.Fatal(err)
	}
	if closes.Load() != 1 {
		t.Fatalf("资源只应关闭一次：%d", closes.Load())
	}
}

func TestAgentStorageFailureDoesNotStopPanel(t *testing.T) {
	logs := &fakeLogsService{}
	factory := func(*config.Config, seam.DockerViews) (http.Handler, func(context.Context) error, error) {
		return nil, nil, errors.New("测试存储不可写")
	}
	runtime, err := newAssembly(&config.Config{}, logs, auth.Deps{Enabled: false, Credentials: fakeCredentialsStore{}, Sessions: auth.NewMemorySessionStore(nil)}, factory)
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { _ = runtime.Close(context.Background()) })
	for _, test := range []struct {
		path   string
		status int
	}{{"/api/health", 200}, {"/api/agent/runtime", 200}, {"/api/agent/runs", 503}} {
		rec := httptest.NewRecorder()
		runtime.ServeHTTP(rec, httptest.NewRequest(http.MethodGet, test.path, nil))
		if rec.Code != test.status {
			t.Fatalf("%s：%d %s", test.path, rec.Code, rec.Body.String())
		}
	}
	logs.mu.Lock()
	defer logs.mu.Unlock()
	if len(logs.runtimes) == 0 || logs.runtimes[0][1] != "server.agent" {
		t.Fatal("装配失败必须写运行日志")
	}
}

func TestRuntimeCloseCanContinueWaitingAfterTimeout(t *testing.T) {
	started, release := make(chan struct{}), make(chan struct{})
	runtime := &Runtime{closeDone: make(chan struct{}), closeFuncs: []func(context.Context) error{func(context.Context) error { close(started); <-release; return nil }}}
	ctx, cancel := context.WithCancel(context.Background())
	cancel()
	if err := runtime.Close(ctx); !errors.Is(err, context.Canceled) {
		t.Fatalf("等待应取消：%v", err)
	}
	<-started
	close(release)
	wait, stop := context.WithTimeout(context.Background(), time.Second)
	defer stop()
	if err := runtime.Close(wait); err != nil {
		t.Fatalf("再次关闭应能等同一次收尾：%v", err)
	}
}

func TestRuntimeDrainConnectionsBeforeCloseIsIdempotent(t *testing.T) {
	var order []string
	var drainCount, closeCount atomic.Int32
	runtime := &Runtime{
		closeDone: make(chan struct{}),
		drainFuncs: []func(context.Context) error{
			func(context.Context) error {
				drainCount.Add(1)
				order = append(order, "drain")
				return nil
			},
		},
		closeFuncs: []func(context.Context) error{
			func(context.Context) error {
				closeCount.Add(1)
				order = append(order, "close")
				return nil
			},
		},
	}
	if err := runtime.DrainConnections(context.Background()); err != nil {
		t.Fatalf("DrainConnections 失败：%v", err)
	}
	if drainCount.Load() != 1 || closeCount.Load() != 0 {
		t.Fatalf("阶段 A 后不应提前关闭存储：drain=%d close=%d", drainCount.Load(), closeCount.Load())
	}
	if err := runtime.Close(context.Background()); err != nil {
		t.Fatalf("Close 失败：%v", err)
	}
	if drainCount.Load() != 1 || closeCount.Load() != 1 {
		t.Fatalf("两阶段清理各应只执行一次：drain=%d close=%d", drainCount.Load(), closeCount.Load())
	}
	if len(order) != 2 || order[0] != "drain" || order[1] != "close" {
		t.Fatalf("执行顺序不符：%v", order)
	}
}

func TestEventsSSERevokedOnLogoutAndDrainUnblocksServerShutdown(t *testing.T) {
	store := auth.NewMemorySessionStore(nil)
	session, _, err := store.Create("none", "")
	if err != nil {
		t.Fatal(err)
	}
	connections := auth.NewSessionConnections()
	factory := func(*config.Config, seam.DockerViews) (http.Handler, func(context.Context) error, error) {
		return http.NotFoundHandler(), nil, nil
	}
	runtime, err := newAssembly(&config.Config{}, &fakeLogsService{}, auth.Deps{
		Enabled:      true,
		Credentials:  fakeCredentialsStore{},
		Sessions:     store,
		SessionConns: connections,
	}, factory)
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { _ = runtime.Close(context.Background()) })

	// 1. 登出应立即中断 /api/events 长连接
	srv := httptest.NewServer(runtime)
	defer srv.Close()
	req, err := http.NewRequest(http.MethodGet, srv.URL+"/api/events", nil)
	if err != nil {
		t.Fatal(err)
	}
	req.Header.Set("Cookie", "elysian_session="+session.ID)
	resp, err := srv.Client().Do(req)
	if err != nil {
		t.Fatalf("连接 /api/events 失败：%v", err)
	}
	defer resp.Body.Close()
	if resp.StatusCode != http.StatusOK {
		t.Fatalf("期望 200，实际 %d", resp.StatusCode)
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
	logout := sameOriginRequest(http.MethodPost, "/api/auth/logout", "")
	logout.Header.Set("Cookie", "elysian_session="+session.ID)
	rec := httptest.NewRecorder()
	runtime.ServeHTTP(rec, logout)
	if rec.Code != http.StatusOK {
		t.Fatalf("登出失败：%d", rec.Code)
	}
	select {
	case <-eof:
	case <-time.After(2 * time.Second):
		t.Fatal("登出未中断 /api/events SSE 连接")
	}

	// 2. DrainConnections 应立即结束活跃 /api/events 连接，使 HTTP Server 毫秒级关停
	session2, _, err := store.Create("none", "")
	if err != nil {
		t.Fatal(err)
	}
	req2, err := http.NewRequest(http.MethodGet, srv.URL+"/api/events", nil)
	if err != nil {
		t.Fatal(err)
	}
	req2.Header.Set("Cookie", "elysian_session="+session2.ID)
	resp2, err := srv.Client().Do(req2)
	if err != nil {
		t.Fatalf("二次连接 /api/events 失败：%v", err)
	}
	defer resp2.Body.Close()
	eof2 := make(chan struct{})
	go func() {
		defer close(eof2)
		buf := make([]byte, 256)
		for {
			if _, readErr := resp2.Body.Read(buf); readErr != nil {
				return
			}
		}
	}()
	if err := runtime.DrainConnections(context.Background()); err != nil {
		t.Fatalf("DrainConnections 失败：%v", err)
	}
	select {
	case <-eof2:
	case <-time.After(2 * time.Second):
		t.Fatal("DrainConnections 未中断 /api/events SSE 连接")
	}

	// 3. DrainConnections 后迟到重连的 Agent SSE 应立即 503，不再被重新接受
	req3 := httptest.NewRequest(http.MethodGet, "/api/agent/runs/run-1/output", nil)
	req3.Header.Set("Cookie", "elysian_session="+session2.ID)
	rec3 := httptest.NewRecorder()
	runtime.ServeHTTP(rec3, req3)
	if rec3.Code != http.StatusServiceUnavailable {
		t.Fatalf("关停排空期间新 SSE 重连应回 503，实际 %d %s", rec3.Code, rec3.Body.String())
	}
}
