package terminals

import (
	"context"
	"encoding/json"
	"errors"
	"net/http"
	"net/http/httptest"
	"strings"
	"sync/atomic"
	"testing"
	"time"

	"github.com/go-chi/chi/v5"
	"github.com/gorilla/websocket"

	"elysian/server/internal/seam"
	"elysian/server/internal/shared"
)

// 终端路由的守卫链测试（盘点 §8.5 对等移植）：503 整片（含未知路径）、/status 200、
// /ws 升级前同源校验矩阵、未知路径 404 剥前缀文案、操作日志记录与撤销接线、协议 v3 门、
// GET /sessions 与 POST /sessions/kill。升级路径用真实 gorilla 握手（httptest.Server
// 支持劫持），对齐 TS 版经 mocked upgradeWebSocket 验证传参的锚点。

// mountedRouter 按装配层形态挂到 shared.TerminalMount（不可用时走 503 分支）。
func mountedRouter(deps Deps, reg *Registry, kit seam.TerminalKit) chi.Router {
	var sub chi.Router
	if !deps.Available {
		sub = unavailableRouter()
	} else {
		sub = newRouterWithRegistry(deps, reg, kit)
	}
	parent := chi.NewRouter()
	parent.Mount(shared.TerminalMount, sub)
	return parent
}

// routerFixture 可用片 + 假 PTY 登记簿。
func routerFixture(t *testing.T, logs *fakeLogs) (chi.Router, *Registry, *fakePty, *fakeLogs) {
	t.Helper()
	p := newFakePty()
	if logs == nil {
		logs = &fakeLogs{}
	}
	reg, kit := NewRegistry(RegistryDeps{
		Host: seam.TerminalHostDeps{SpawnPty: func(_ context.Context, _ seam.ShellSessionSpec, _ seam.TerminalIdentity) (seam.PtyProcess, error) {
			return p, nil
		}},
		HostIdentity: func() seam.TerminalIdentity {
			return seam.TerminalIdentity{User: "root", HostLabel: "host", HomeDir: "/root"}
		},
		Epoch: func() (string, error) { return "none", nil },
		Logs:  logs,
	})
	t.Cleanup(func() { _ = reg.Close(shutdownReason, time.Second) })
	deps := Deps{Available: true, Registry: reg, Kit: kit}
	return mountedRouter(deps, reg, kit), reg, p, logs
}

func doRequest(t *testing.T, handler http.Handler, method, path string, header map[string]string) (int, string) {
	t.Helper()
	req := httptest.NewRequest(method, "http://localhost:5173"+path, nil)
	// 与 TS 版测试的 req() 同口径：缺省带同源头（Origin 与 Host 一致）；显式传
	// 空串表示删除该头（Origin 缺失用例）。
	req.Header.Set("Origin", "http://localhost:5173")
	for k, v := range header {
		if v == "" {
			req.Header.Del(k)
			continue
		}
		req.Header.Set(k, v)
	}
	// httptest.NewRequest 以 URL 推 Host；显式 Host 用例经 req.Header["Host"] 覆盖。
	if hosts := req.Header.Values("Host"); len(hosts) > 0 {
		req.Host = hosts[0]
		req.Header.Del("Host")
	}
	rec := httptest.NewRecorder()
	handler.ServeHTTP(rec, req)
	return rec.Code, rec.Body.String()
}

func Test不可用时一律503(t *testing.T) {
	handler := mountedRouter(Deps{Available: false}, nil, nil)
	for _, tc := range []struct{ method, path string }{
		{"GET", "/status"},
		{"GET", "/ws"},
		{"POST", "/ws"},
		{"GET", "/sessions"},
		{"POST", "/sessions/kill"},
		{"GET", "/nowhere"},
	} {
		code, body := doRequest(t, handler, tc.method, shared.TerminalMount+tc.path, nil)
		if code != http.StatusServiceUnavailable {
			t.Fatalf("%s %s = %d，期望 503", tc.method, tc.path, code)
		}
		if body != `{"error":"真实终端仅在 Docker 容器内可用"}` {
			t.Fatalf("%s %s 文案 = %s", tc.method, tc.path, body)
		}
	}
}

func TestStatus可用时返回200OK(t *testing.T) {
	handler, _, _, _ := routerFixture(t, nil)
	code, body := doRequest(t, handler, "GET", shared.TerminalMount+"/status", nil)
	if code != http.StatusOK {
		t.Fatalf("status = %d，期望 200", code)
	}
	if body != `{"ok":true}` {
		t.Fatalf("status 体 = %s", body)
	}
}

func TestWs升级前置同源校验矩阵(t *testing.T) {
	handler, _, _, _ := routerFixture(t, nil)
	cases := []struct {
		name   string
		header map[string]string
	}{
		{"Origin 缺失即拒", map[string]string{"Origin": ""}},
		{"Origin host 与 Host 不一致", map[string]string{"Origin": "http://evil.example"}},
		{"Origin 端口与 Host 不一致", map[string]string{"Origin": "http://localhost:9999"}},
		{"Host hostname 不在回环名单（rebinding 形）", map[string]string{
			"Host": "evil.example:5173", "Origin": "http://evil.example:5173"}},
		{"Host 是畸形值", map[string]string{"Host": "http://a b", "Origin": "http://a b"}},
	}
	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			code, body := doRequest(t, handler, "GET", shared.TerminalMount+"/ws", tc.header)
			if code != http.StatusForbidden {
				t.Fatalf("= %d，期望 403", code)
			}
			if body != `{"error":"请求来源不允许"}` {
				t.Fatalf("文案 = %s", body)
			}
		})
	}
}

func Test未知路径404且文案剥挂载前缀(t *testing.T) {
	handler, _, _, _ := routerFixture(t, nil)
	code, body := doRequest(t, handler, "GET", shared.TerminalMount+"/nowhere", nil)
	if code != http.StatusNotFound {
		t.Fatalf("= %d，期望 404", code)
	}
	if body != `{"error":"未知终端端点：GET /nowhere"}` {
		t.Fatalf("文案 = %s", body)
	}
}

func Test同源写方法打已知路径落404剥前缀(t *testing.T) {
	handler, _, _, _ := routerFixture(t, nil)
	code, body := doRequest(t, handler, "POST", shared.TerminalMount+"/ws?protocol=3", nil)
	if code != http.StatusNotFound {
		t.Fatalf("= %d，期望 404", code)
	}
	if body != `{"error":"未知终端端点：POST /ws"}` {
		t.Fatalf("文案 = %s", body)
	}
}

func Test跨源写未知路径先403后404(t *testing.T) {
	handler, _, _, _ := routerFixture(t, nil)
	code, body := doRequest(t, handler, "POST", shared.TerminalMount+"/nowhere", map[string]string{"Origin": ""})
	if code != http.StatusForbidden {
		t.Fatalf("= %d，期望 403", code)
	}
	if body != `{"error":"请求来源不允许"}` {
		t.Fatalf("文案 = %s", body)
	}
}

func TestHostOpenAuditRecordsAdmission(t *testing.T) {
	logs := &fakeLogs{}
	handler, reg, _, _ := routerFixture(t, logs)
	reg.deps.HostMax = 1
	code, _ := doRequest(t, handler, "GET", shared.TerminalMount+"/ws?protocol=3", nil)
	if code != http.StatusBadRequest {
		t.Fatalf("无 Upgrade 头 = %d，期望 400", code)
	}
	doRequest(t, handler, "GET", shared.TerminalMount+"/ws", map[string]string{"Origin": ""})
	if got := len(logs.snapshot()); got != 0 {
		t.Fatalf("未升级不应记打开日志，共 %d 条", got)
	}
	first, _ := wsOpenFor(t, handler, "")
	defer first.Close()
	waitFor(t, func() bool { return len(logs.snapshot()) == 1 }, "成功打开未记日志")
	second := dialTerminalWs(t, handler, "", "?protocol=3")
	defer second.Close()
	if err := second.WriteJSON(map[string]string{"type": "open"}); err != nil {
		t.Fatal(err)
	}
	_, _, err := second.ReadMessage()
	if !websocket.IsCloseError(err, 1008) {
		t.Fatalf("超额打开未拒绝：%v", err)
	}
	waitFor(t, func() bool { return len(logs.snapshot()) == 2 }, "超额打开未记日志")
	for i, result := range []string{"success", "failure"} {
		rec := logs.snapshot()[i]
		if rec.Category != "terminals" || rec.Action != "打开本机终端会话" || rec.Result != result ||
			rec.Method != "GET" || rec.Path != shared.TerminalMount+"/ws" || rec.Target != nil ||
			rec.Summary != nil || rec.HTTPStatus != nil {
			t.Fatalf("打开操作日志：%+v", rec)
		}
	}
}

// revocationRouter 挂共享撤销表的可用片（撤销接线测试用）。
func revocationRouter(t *testing.T, connections *testSessionConnections) chi.Router {
	t.Helper()
	reg, kit := NewRegistry(RegistryDeps{
		Host: seam.TerminalHostDeps{SpawnPty: func(context.Context, seam.ShellSessionSpec, seam.TerminalIdentity) (seam.PtyProcess, error) {
			return newFakePty(), nil
		}},
		HostIdentity: func() seam.TerminalIdentity { return seam.TerminalIdentity{User: "root", HostLabel: "host"} },
		Epoch:        func() (string, error) { return "none", nil },
	})
	t.Cleanup(func() { _ = reg.Close(shutdownReason, time.Second) })
	return mountedRouter(Deps{Available: true, SessionConns: connections, Registry: reg, Kit: kit}, reg, kit)
}

func dialTerminalWs(t *testing.T, handler http.Handler, cookie, query string) *websocket.Conn {
	t.Helper()
	srv := httptest.NewServer(handler)
	t.Cleanup(srv.Close)
	url := "ws" + strings.TrimPrefix(srv.URL, "http") + shared.TerminalMount + "/ws" + query
	header := http.Header{}
	header.Set("Origin", srv.URL) // Origin 与 Host（URL 推得）一致，hostname 127.0.0.1 在回环名单
	if cookie != "" {
		header.Set("Cookie", cookie)
	}
	conn, _, err := websocket.DefaultDialer.Dial(url, header)
	if err != nil {
		t.Fatalf("合法升级失败：%v", err)
	}
	return conn
}

// wsOpenFor 开一条会话并回 (连接, 会话 ID)。
func wsOpenFor(t *testing.T, handler http.Handler, cookie string) (*websocket.Conn, string) {
	t.Helper()
	conn := dialTerminalWs(t, handler, cookie, "?protocol=3")
	if err := conn.WriteMessage(websocket.TextMessage, []byte(`{"type":"open"}`)); err != nil {
		t.Fatal(err)
	}
	_, payload, err := conn.ReadMessage()
	if err != nil {
		t.Fatalf("ready 读取失败：%v", err)
	}
	var frame struct {
		Type    string `json:"type"`
		Session struct {
			ID string `json:"id"`
		} `json:"session"`
	}
	if json.Unmarshal(payload, &frame) != nil || frame.Type != "ready" || frame.Session.ID == "" {
		t.Fatalf("首帧不是 ready：%s", payload)
	}
	return conn, frame.Session.ID
}

func TestWs合法升级的撤销接线带Cookie(t *testing.T) {
	connections := newTestSessionConnections()
	handler := revocationRouter(t, connections)
	conn := dialTerminalWs(t, handler, "elysian_session=abc", "?protocol=3")
	defer conn.Close()
	waitFor(t, func() bool { return connections.count("abc") >= 1 }, "onOpen 未登记 closer")
	// revoke 触发 closer：连接以 1008 + 中文 reason 关闭（closer 先自摘再关闭）。
	connections.Revoke("abc")
	_, _, err := conn.ReadMessage()
	closeErr, ok := err.(*websocket.CloseError)
	if !ok || closeErr.Code != seam.SessionRevokedCloseCode || closeErr.Text != seam.SessionRevokedCloseReason {
		t.Fatalf("撤销后应收到 1008 撤销关闭：%v", err)
	}
	if got := connections.count("abc"); got != 0 {
		t.Fatalf("closer 应先自摘，残留 %d", got)
	}
}

func TestWs合法升级不带Cookie不登记(t *testing.T) {
	connections := newTestSessionConnections()
	handler := revocationRouter(t, connections)
	conn := dialTerminalWs(t, handler, "", "?protocol=3")
	defer conn.Close()
	time.Sleep(100 * time.Millisecond) // OnOpen 在升级后立即执行
	if got := connections.count("abc"); got != 0 {
		t.Fatalf("不带 Cookie 不应登记，得 %d", got)
	}
}

func TestWs合法升级onClose注销closer(t *testing.T) {
	connections := newTestSessionConnections()
	handler := revocationRouter(t, connections)
	conn := dialTerminalWs(t, handler, "elysian_session=abc", "?protocol=3")
	waitFor(t, func() bool { return connections.count("abc") >= 1 }, "onOpen 未登记 closer")
	_ = conn.Close() // 客户端断开 → 服务端读循环结束 → OnClose 注销
	waitFor(t, func() bool { return connections.count("abc") == 0 }, "onClose 未注销 closer")
	connections.Revoke("abc") // 已注销：不重复关闭
}

func TestOldTerminalProtocolRejectedBeforeSpawn(t *testing.T) {
	handler, _, _, _ := routerFixture(t, nil)
	// 非 WS 请求仍 400。
	code, body := doRequest(t, handler, "GET", shared.TerminalMount+"/ws", nil)
	if code != 400 || !strings.Contains(body, "请刷新面板") {
		t.Fatalf("old protocol: %d %s", code, body)
	}
}

func TestOldProtocolWebSocketClosesWithRefreshHint(t *testing.T) {
	logs := &fakeLogs{}
	handler, reg, _, _ := routerFixture(t, logs)
	conn := dialTerminalWs(t, handler, "", "?protocol=2")
	defer conn.Close()
	// 升级照常完成，但立即以 1008 + 刷新提示关闭；不记操作日志、不起进程。
	_, _, err := conn.ReadMessage()
	closeErr, ok := err.(*websocket.CloseError)
	if !ok || closeErr.Code != 1008 || closeErr.Text != "终端协议已更新，请刷新面板" {
		t.Fatalf("旧协议 WS 应升级后以 1008 关闭：%v", err)
	}
	if got := len(logs.snapshot()); got != 0 {
		t.Fatalf("旧协议升级不应记操作日志：%d 条", got)
	}
	if reg.count() != 0 {
		t.Fatalf("旧协议升级起了进程：%d", reg.count())
	}
}

func TestSessionsListShapeAndNoStore(t *testing.T) {
	handler, _, _, _ := routerFixture(t, nil)
	conn, id := wsOpenFor(t, handler, "elysian_session=login-owner")
	defer conn.Close()
	req := httptest.NewRequest(http.MethodGet, "http://localhost:5173"+shared.TerminalMount+"/sessions", nil)
	req.Header.Set("Origin", "http://localhost:5173")
	req.Header.Set("Cookie", "elysian_session=login-owner")
	rec := httptest.NewRecorder()
	handler.ServeHTTP(rec, req)
	if rec.Code != http.StatusOK {
		t.Fatalf("sessions = %d（%s）", rec.Code, rec.Body.String())
	}
	if rec.Header().Get("Cache-Control") != "no-store" {
		t.Fatalf("Cache-Control = %q", rec.Header().Get("Cache-Control"))
	}
	var body struct {
		Sessions []struct {
			ID             string `json:"id"`
			Kind           string `json:"kind"`
			User           string `json:"user"`
			HostLabel      string `json:"hostLabel"`
			ContainerID    string `json:"containerId"`
			CreatedAt      int64  `json:"createdAt"`
			LastActivityAt int64  `json:"lastActivityAt"`
			Cols           int    `json:"cols"`
			Rows           int    `json:"rows"`
			Attached       int    `json:"attached"`
			Starting       bool   `json:"starting"`
			Own            bool   `json:"own"`
		} `json:"sessions"`
	}
	if err := json.Unmarshal(rec.Body.Bytes(), &body); err != nil {
		t.Fatalf("响应不是合法 JSON：%v %s", err, rec.Body.String())
	}
	if len(body.Sessions) != 1 {
		t.Fatalf("列表 %d 条", len(body.Sessions))
	}
	info := body.Sessions[0]
	if info.ID != id || info.Kind != "host" || info.User != "root" || info.HostLabel == "" ||
		info.ContainerID != "" || info.CreatedAt <= 0 || info.LastActivityAt <= 0 ||
		info.Cols != TERMINAL_COLS || info.Rows != TERMINAL_ROWS || info.Attached != 1 || info.Starting || !info.Own {
		t.Fatalf("列表条目不符：%+v", info)
	}
	if strings.Contains(rec.Body.String(), "login-owner") {
		t.Fatal("响应包含登录会话 ID")
	}
}

func TestSessionsListOwnFlagPerRequester(t *testing.T) {
	handler, _, _, _ := routerFixture(t, nil)
	conn, _ := wsOpenFor(t, handler, "elysian_session=login-a")
	defer conn.Close()
	read := func(cookie string) string {
		req := httptest.NewRequest(http.MethodGet, "http://localhost:5173"+shared.TerminalMount+"/sessions", nil)
		req.Header.Set("Origin", "http://localhost:5173")
		req.Header.Set("Cookie", cookie)
		rec := httptest.NewRecorder()
		handler.ServeHTTP(rec, req)
		if rec.Code != http.StatusOK {
			t.Fatalf("sessions = %d", rec.Code)
		}
		return rec.Body.String()
	}
	bodyA, bodyB := read("elysian_session=login-a"), read("elysian_session=login-b")
	var parsedA, parsedB struct {
		Sessions []struct {
			ID  string `json:"id"`
			Own bool   `json:"own"`
		} `json:"sessions"`
	}
	if json.Unmarshal([]byte(bodyA), &parsedA) != nil || len(parsedA.Sessions) != 1 || !parsedA.Sessions[0].Own {
		t.Fatalf("创建者视角应 own:true：%s", bodyA)
	}
	if json.Unmarshal([]byte(bodyB), &parsedB) != nil || len(parsedB.Sessions) != 1 || parsedB.Sessions[0].Own {
		t.Fatalf("其他登录视角应 own:false：%s", bodyB)
	}
	if parsedA.Sessions[0].ID != parsedB.Sessions[0].ID {
		t.Fatal("两个视角看到的不是同一条会话")
	}
	for _, body := range []string{bodyA, bodyB} {
		if strings.Contains(body, "login-a") || strings.Contains(body, "login-b") {
			t.Fatalf("响应包含登录会话 ID：%s", body)
		}
	}
}

func TestSessionsNoCorsHeaders(t *testing.T) {
	handler, _, _, _ := routerFixture(t, nil)
	req := httptest.NewRequest(http.MethodGet, "http://localhost:5173"+shared.TerminalMount+"/sessions", nil)
	req.Header.Set("Origin", "http://evil.example")
	req.Header.Set("Cookie", "elysian_session=login-a")
	rec := httptest.NewRecorder()
	handler.ServeHTTP(rec, req)
	for name := range rec.Header() {
		if strings.HasPrefix(strings.ToLower(name), "access-control-") {
			t.Fatalf("响应带 CORS 头：%s", name)
		}
	}
}

func TestKillGuardChain(t *testing.T) {
	handler, reg, pty, _ := routerFixture(t, nil)
	post := func(t *testing.T, body, contentType string) (int, string) {
		t.Helper()
		req := httptest.NewRequest(http.MethodPost, "http://localhost:5173"+shared.TerminalMount+"/sessions/kill", strings.NewReader(body))
		req.Header.Set("Origin", "http://localhost:5173")
		if contentType != "" {
			req.Header.Set("Content-Type", contentType)
		}
		rec := httptest.NewRecorder()
		handler.ServeHTTP(rec, req)
		return rec.Code, rec.Body.String()
	}
	// 读体守卫：缺 Content-Type 415、超限 413、坏 JSON 与缺会话 400。
	if code, _ := post(t, `{"session":"x"}`, "text/plain"); code != http.StatusUnsupportedMediaType {
		t.Fatalf("非 JSON 应 415：%d", code)
	}
	if code, _ := post(t, `{"session":"`+strings.Repeat("a", 70000)+`"}`, "application/json"); code != http.StatusRequestEntityTooLarge {
		t.Fatalf("超限体应 413：%d", code)
	}
	if code, _ := post(t, `not json`, "application/json"); code != http.StatusBadRequest {
		t.Fatalf("坏 JSON 应 400：%d", code)
	}
	if code, _ := post(t, `{}`, "application/json"); code != http.StatusBadRequest {
		t.Fatalf("缺会话应 400：%d", code)
	}
	// 未知或已结束：404 固定文案。
	if code, body := post(t, `{"session":"`+strings.Repeat("a", 12)+`"}`, "application/json"); code != http.StatusNotFound || body != `{"error":"终端会话不存在或已结束"}` {
		t.Fatalf("未知会话 = %d %s", code, body)
	}
	// 真会话：200 + 连接 4004 + 列表为空 + 进程恰杀一次。
	conn, id := wsOpenFor(t, handler, "elysian_session=login-owner")
	code, body := post(t, `{"session":"`+id+`"}`, "application/json")
	if code != http.StatusOK || body != `{"ok":true}` {
		t.Fatalf("kill = %d %s", code, body)
	}
	_, _, err := conn.ReadMessage()
	closeErr, ok := err.(*websocket.CloseError)
	if !ok || closeErr.Code != 4004 || closeErr.Text != TERMINAL_ENDED_REASON {
		t.Fatalf("被结束的连接应收到 4004：%v", err)
	}
	if reg.count() != 0 || pty.killCountValue() != 1 {
		t.Fatalf("kill 后未回收：%d %d", reg.count(), pty.killCountValue())
	}
	// 幂等：再杀同一条 → 404。
	if code, _ := post(t, `{"session":"`+id+`"}`, "application/json"); code != http.StatusNotFound {
		t.Fatalf("重复 kill 应 404：%d", code)
	}
}

func TestKillCrossOrigin403(t *testing.T) {
	handler, _, _, _ := routerFixture(t, nil)
	req := httptest.NewRequest(http.MethodPost, "http://localhost:5173"+shared.TerminalMount+"/sessions/kill", strings.NewReader(`{"session":"x"}`))
	req.Header.Set("Content-Type", "application/json")
	req.Header.Set("Origin", "http://evil.example")
	rec := httptest.NewRecorder()
	handler.ServeHTTP(rec, req)
	if rec.Code != http.StatusForbidden || rec.Body.String() != `{"error":"请求来源不允许"}` {
		t.Fatalf("跨源 kill = %d %s", rec.Code, rec.Body.String())
	}
}

type pendingTerminalCleanup struct {
	*fakePty
	unconfirmed atomic.Bool
}

func (p *pendingTerminalCleanup) Kill() error {
	if p.unconfirmed.Load() {
		return errors.New("original process still running")
	}
	return p.fakePty.Kill()
}

func TestKillUnconfirmedRetainsQuotaAndRejectsAttach(t *testing.T) {
	handler, reg, pty, _ := routerFixture(t, nil)
	process := &pendingTerminalCleanup{fakePty: pty}
	process.unconfirmed.Store(true)
	defer process.unconfirmed.Store(false)
	reg.deps.HostMax = 1
	reg.deps.Host.SpawnPty = func(context.Context, seam.ShellSessionSpec, seam.TerminalIdentity) (seam.PtyProcess, error) {
		return process, nil
	}
	conn, id := wsOpenFor(t, handler, "elysian_session=owner")
	defer conn.Close()
	postKill := func() int {
		req := httptest.NewRequest(http.MethodPost, "http://localhost"+shared.TerminalMount+"/sessions/kill",
			strings.NewReader(`{"session":"`+id+`"}`))
		req.Header.Set("Origin", "http://localhost")
		req.Header.Set("Content-Type", "application/json")
		rec := httptest.NewRecorder()
		handler.ServeHTTP(rec, req)
		return rec.Code
	}
	if status := postKill(); status != http.StatusServiceUnavailable {
		t.Fatalf("unconfirmed cleanup was reported as HTTP %d", status)
	}
	if reg.count() != 1 || len(reg.List(loginTagOf("owner"))) != 0 {
		t.Fatal("isolated session must retain its quota and leave the active list")
	}
	viewer := &frameRecorder{}
	if sub, _, code, _ := reg.attachFor(context.Background(), viewer, id, 0, loginTagOf("owner")); sub != nil || code != 4004 {
		t.Fatalf("isolated session attach: %v %d", sub, code)
	}
	if _, code, _ := reg.open(context.Background(), viewer, loginTagOf("owner"), seam.TerminalTarget{Kind: "host"}, seam.TerminalHostDeps{}, nil); code != 1008 {
		t.Fatalf("isolated session quota was released: %d", code)
	}
	process.unconfirmed.Store(false)
	if status := postKill(); status != http.StatusOK && status != http.StatusNotFound {
		t.Fatalf("confirmed cleanup: HTTP %d", status)
	}
	if reg.count() != 0 || pty.killCountValue() != 1 {
		t.Fatal("confirmed cleanup did not release the quota exactly once")
	}
}

func TestOperationLogForOpenAttachKill(t *testing.T) {
	logs := &fakeLogs{}
	handler, reg, _, _ := routerFixture(t, logs)
	conn, id := wsOpenFor(t, handler, "elysian_session=login-owner")
	defer conn.Close()
	// attach 成功后显式记录：目标「本机」，不含会话 ID。
	second := dialTerminalWs(t, handler, "elysian_session=login-owner", "?protocol=3")
	defer second.Close()
	if err := second.WriteMessage(websocket.TextMessage, []byte(`{"type":"attach","session":"`+id+`"}`)); err != nil {
		t.Fatal(err)
	}
	waitFor(t, func() bool { return len(logs.snapshot()) == 2 }, "attach 没有记操作日志")
	records := logs.snapshot()
	attachRec := records[0]
	if attachRec.Action != "接管终端会话" {
		attachRec = records[1]
	}
	if attachRec.Category != "terminals" || attachRec.Action != "接管终端会话" || attachRec.Result != "success" ||
		attachRec.Target == nil || *attachRec.Target != "本机" || attachRec.Method != "GET" ||
		attachRec.Path != shared.TerminalMount+"/ws" || attachRec.HTTPStatus != nil {
		t.Fatalf("attach 操作日志：%+v", attachRec)
	}
	if strings.Contains(attachRec.Action+" "+*attachRec.Target, id) {
		t.Fatal("attach 日志包含会话 ID")
	}
	// 结束走描述符表（app 级审计中间件）；片内不重复记录。
	if found, err := reg.Kill(id); !found || err != nil {
		t.Fatal("kill 失败")
	}
	if len(logs.snapshot()) != 2 {
		t.Fatalf("片内不应重复记录 kill：%d", len(logs.snapshot()))
	}
}
