// Package app 的装配测试：对齐 TS app.test.ts 的组装冒烟锚点（挂载形态、容器边界
// 文案、日志片无关容器边界），外加装配层特有的接线锚点——审计先于鉴权（401 也落
// failure）、整片 503 不记操作日志、登录-会话-登出最小链路。全部经 newAssembly 以
// 假件注入，不碰真实 ~/.Elysian。
package app

import (
	"context"
	"encoding/json"
	"errors"
	"net/http"
	"net/http/httptest"
	"path/filepath"
	"strings"
	"sync"
	"testing"

	"elysian/server/internal/auth"
	"elysian/server/internal/config"
	"elysian/server/internal/logs"
	"elysian/server/internal/middleware"
	"elysian/server/internal/paths"
	"elysian/server/internal/seam"
	"elysian/server/web"
)

// fakeCredentialsStore 测试凭据：恒无凭据（dev 账号路径不依赖凭据文件）。
type fakeCredentialsStore struct{}

func (fakeCredentialsStore) Current() (*auth.PanelCredentials, error) { return nil, nil }
func (fakeCredentialsStore) Update(*auth.PanelCredentials, string, string) (*auth.PanelCredentials, error) {
	return nil, nil
}
func (fakeCredentialsStore) Write(string) (*auth.PanelCredentials, error) {
	return nil, nil
}

// fakeLogsService 假日志服务：记录调用、返回固定形状，不碰文件系统。
type fakeLogsService struct {
	mu         sync.Mutex
	operations []seam.OperationRecord
	runtimes   [][3]string // level, source, message
	logins     []logs.LoginRecord
}

func (f *fakeLogsService) Runtime(level, source, message string) {
	f.mu.Lock()
	defer f.mu.Unlock()
	f.runtimes = append(f.runtimes, [3]string{level, source, message})
}

func (f *fakeLogsService) RecordOperation(rec seam.OperationRecord) {
	f.mu.Lock()
	defer f.mu.Unlock()
	f.operations = append(f.operations, rec)
}

// RecordLogin 实现 logs.LoginRecorder（审计中间件类型断言取得）。
func (f *fakeLogsService) RecordLogin(input logs.LoginRecord) {
	f.mu.Lock()
	defer f.mu.Unlock()
	f.logins = append(f.logins, input)
}

func (f *fakeLogsService) snapshot() (ops []seam.OperationRecord, logins []logs.LoginRecord) {
	f.mu.Lock()
	defer f.mu.Unlock()
	return append([]seam.OperationRecord(nil), f.operations...),
		append([]logs.LoginRecord(nil), f.logins...)
}

// newAssemblyHandler 组装测试入口：Enabled 与假件由用例给全，恒 LocalDemo 模式
// （容器门禁域整片 503、docker 不探测 socket）。
func newAssemblyHandler(t *testing.T, appLogs seam.Logs, authDeps auth.Deps) http.Handler {
	t.Helper()
	if authDeps.Sessions == nil {
		authDeps.Sessions = auth.NewMemorySessionStore(nil)
	}
	if authDeps.Credentials == nil {
		authDeps.Credentials = fakeCredentialsStore{}
	}
	handler, err := newAssembly(&config.Config{ListenHost: "127.0.0.1"}, appLogs, authDeps)
	if err != nil {
		t.Fatalf("newAssembly 返回错误：%v", err)
	}
	return handler
}

// newTestHandler 无鉴权演示语义（Enabled=false）的组装：与 TS createApp({auth:{enabled:false}}) 同形。
func newTestHandler(t *testing.T) http.Handler {
	t.Helper()
	return newAssemblyHandler(t, &fakeLogsService{}, auth.Deps{Enabled: false})
}

// sameOriginRequest 构造同源写请求（Host 与 Origin 一致且命中允许主机名表）。
func sameOriginRequest(method, target string, body string) *http.Request {
	r := httptest.NewRequest(method, target, strings.NewReader(body))
	r.Host = "127.0.0.1:48101"
	r.Header.Set("Origin", "http://127.0.0.1:48101")
	r.Header.Set("Content-Type", "application/json")
	return r
}

func TestHealth(t *testing.T) {
	rec := httptest.NewRecorder()
	newTestHandler(t).ServeHTTP(rec, httptest.NewRequest(http.MethodGet, "/api/health", nil))
	if rec.Code != http.StatusOK {
		t.Errorf("状态码 = %d，期望 200", rec.Code)
	}
	if got := rec.Header().Get("Content-Type"); got != "application/json; charset=utf-8" {
		t.Errorf("Content-Type = %q，期望 application/json; charset=utf-8", got)
	}
	if rec.Body.String() != `{"ok":true}` {
		t.Errorf("响应体 = %q，期望 {\"ok\":true}", rec.Body.String())
	}
}

func TestRequestIDOutermost(t *testing.T) {
	rec := httptest.NewRecorder()
	newTestHandler(t).ServeHTTP(rec, httptest.NewRequest(http.MethodGet, "/api/health", nil))
	if rec.Header().Get(middleware.RequestIDHeader) == "" {
		t.Error("最外层应写入 X-Request-Id 响应头")
	}
}

func TestStripTailSlashBeforeRouting(t *testing.T) {
	rec := httptest.NewRecorder()
	newTestHandler(t).ServeHTTP(rec, httptest.NewRequest(http.MethodGet, "/api/health/", nil))
	if rec.Code != http.StatusOK {
		t.Errorf("带尾斜杠的 health 应剥斜杠后命中：状态码 = %d，期望 200", rec.Code)
	}
}

func TestContainerWorkspaceMountedLifecycle(t *testing.T) {
	previousConfigDir := paths.ConfigDir
	paths.ConfigDir = t.TempDir()
	t.Cleanup(func() { paths.ConfigDir = previousConfigDir })
	sessions := auth.NewMemorySessionStore(nil)
	session, _, err := sessions.Create("none", "", "admin")
	if err != nil {
		t.Fatal(err)
	}
	handler, err := newAssembly(&config.Config{ListenHost: "127.0.0.1", MountRoot: t.TempDir()}, &fakeLogsService{}, auth.Deps{Enabled: true, Credentials: fakeCredentialsStore{}, Sessions: sessions}, func(*config.Config, seam.DockerViews) (http.Handler, func(context.Context) error, error) {
		return nil, nil, errors.New("Agent unavailable")
	})
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { _ = handler.Close(context.Background()) })
	request := func(method, target, body string, status int) *httptest.ResponseRecorder {
		t.Helper()
		rec := httptest.NewRecorder()
		req := sameOriginRequest(method, target, body)
		req.Header.Set("Cookie", "elysian_session="+session.ID)
		if method == http.MethodPut {
			req.Header.Set("Content-Type", "text/plain")
		}
		handler.ServeHTTP(rec, req)
		if rec.Code != status {
			t.Fatalf("%s %s = %d %s，期望 %d", method, target, rec.Code, rec.Body.String(), status)
		}
		return rec
	}
	// 走完整装配与尾斜杠中间件，使用前端实际请求的 URL，避免子路由单测漏掉挂载 404。
	for _, target := range []string{"/api/container-apps", "/api/container-apps/"} {
		if body := request(http.MethodGet, target, "", http.StatusOK).Body.String(); body != `{"apps":[]}` {
			t.Fatalf("空清单应返回数组：%s", body)
		}
	}
	created := request(http.MethodPost, "/api/container-apps", `{"slug":"route-check","displayName":"路由检查"}`, http.StatusCreated)
	if !strings.Contains(created.Body.String(), `"files":[]`) {
		t.Fatalf("新工作区应返回空文件数组：%s", created.Body.String())
	}
	request(http.MethodGet, "/api/container-apps/route-check/files", "", http.StatusOK)
	request(http.MethodGet, "/api/agent/runs", "", 503)
	request(http.MethodGet, "/api/platform/memory", "", 200)
	request(http.MethodPut, "/api/container-apps/route-check/content?path=a.txt", "hello", 200)
	if body := request(http.MethodGet, "/api/container-apps/route-check/content?path=a.txt", "", 200).Body.String(); !strings.Contains(body, "hello") {
		t.Fatal(body)
	}
	request(http.MethodDelete, "/api/container-apps/route-check/files?path=a.txt", "", 204)
	// Docker 不可用只限制构建，文件管理仍能创建、读取与删除。
	request(http.MethodGet, "/api/container-apps/route-check/builds", "", http.StatusServiceUnavailable)
	request(http.MethodDelete, "/api/container-apps/route-check/", "", http.StatusNoContent)
	request(http.MethodGet, "/api/container-apps/route-check/files", "", http.StatusNotFound)
}

func TestGlobalAPINotFoundPlainText(t *testing.T) {
	rec := httptest.NewRecorder()
	newTestHandler(t).ServeHTTP(rec, httptest.NewRequest(http.MethodGet, "/api/nope", nil))
	if rec.Code != http.StatusNotFound {
		t.Errorf("状态码 = %d，期望 404", rec.Code)
	}
	if got := rec.Header().Get("Content-Type"); got != "text/plain; charset=utf-8" {
		t.Errorf("全局 /api 404 应为纯文本，Content-Type = %q", got)
	}
}

func TestSPAPlaceholder(t *testing.T) {
	// 占位 dist 只有 .gitkeep、没有 index.html：非 /api 路径如实 404（纯文本），
	// 待发布构建拷入真实 dist 后回落 index.html。
	rec := httptest.NewRecorder()
	spaHandler(web.Bundle{})(rec, httptest.NewRequest(http.MethodGet, "/dashboard", nil))
	if rec.Code != http.StatusNotFound {
		t.Errorf("状态码 = %d，期望 404", rec.Code)
	}
}

func Test平台内存挂载与形状(t *testing.T) {
	rec := httptest.NewRecorder()
	newTestHandler(t).ServeHTTP(rec, httptest.NewRequest(http.MethodGet, "/api/platform/memory", nil))
	if rec.Code != http.StatusOK {
		t.Fatalf("状态码 = %d，期望 200", rec.Code)
	}
	var body map[string]any
	if err := json.Unmarshal(rec.Body.Bytes(), &body); err != nil {
		t.Fatalf("响应体不是内存采样对象：%v（%s）", err, rec.Body.String())
	}
	if len(body) != 12 {
		t.Fatalf("键集 = %v，期望内存分项、系统总量、来源与采样时间共十二键", body)
	}
	for _, key := range []string{"heapUsedMb", "heapTotalMb", "heapUnusedMb", "heapRetainedMb", "heapReleasedMb", "runtimeOtherMb", "heapLiveMb", "gcCount"} {
		value, ok := body[key].(float64)
		if !ok || value < 0 {
			t.Fatalf("键 %s 缺失或非有限非负：%v", key, value)
		}
	}
	source, ok := body["rssSource"].(string)
	if !ok || (source != "smaps-rollup" && source != "smaps" && source != "statm" && source != "unavailable") {
		t.Fatalf("实际常驻内存来源无效：%v", body["rssSource"])
	}
	if source == "unavailable" {
		if body["rssMb"] != nil {
			t.Fatal("不可用来源必须返回 null")
		}
	} else if rss, ok := body["rssMb"].(float64); !ok || rss < 0 {
		t.Fatalf("系统常驻内存读数无效：%v", body["rssMb"])
	}
	if at, ok := body["sampledAt"].(string); !ok || at == "" {
		t.Fatal("采样时间缺失")
	}
	if body["systemTotalMb"] != nil {
		if total, ok := body["systemTotalMb"].(float64); !ok || total <= 0 {
			t.Fatal("系统总内存参照无效")
		}
	}
	if rec.Header().Get("Cache-Control") != "no-store" {
		t.Fatal("实时采样不能被缓存")
	}
}

func Test容器门禁域非容器环境整片503文案(t *testing.T) {
	handler := newTestHandler(t)
	// path 与期望文案对（TS app.test.ts 同表）；未知路径与带尾斜杠形同样整片 503。
	expects := [][2]string{
		{"/api/security/ssh/overview", "真实 SSH 管理仅在 Docker 容器内或正式安装中可用"},
		{"/api/security/users", "真实用户管理仅在 Docker 容器内可用"},
		{"/api/security/users/", "真实用户管理仅在 Docker 容器内可用"},
		{"/api/security/users/nowhere", "真实用户管理仅在 Docker 容器内可用"},
		{"/api/security/firewall", "真实防火墙仅在 Docker 容器内可用"},
		{"/api/security/firewall/toggles", "真实防火墙仅在 Docker 容器内可用"},
		{"/api/security/firewall/nowhere", "真实防火墙仅在 Docker 容器内可用"},
		{"/api/docker/containers", "真实容器管理仅在 Docker 容器内可用"},
		{"/api/files/entries?path=%2Fvar%2Flog", "真实文件管理仅在 Docker 容器内可用"},
		{"/api/files/search?keyword=log", "真实文件管理仅在 Docker 容器内可用"},
		{"/api/files/nowhere", "真实文件管理仅在 Docker 容器内可用"},
		{"/api/terminals/status", "真实终端仅在 Docker 容器内可用"},
		{"/api/terminals/ws", "真实终端仅在 Docker 容器内可用"},
		{"/api/terminals/nowhere", "真实终端仅在 Docker 容器内可用"},
		{"/api/databases", "真实数据库仅在 Docker 环境可用"},
		{"/api/websites", "真实网站管理仅在 Docker 环境可用"},
	}
	for _, item := range expects {
		rec := httptest.NewRecorder()
		handler.ServeHTTP(rec, httptest.NewRequest(http.MethodGet, item[0], nil))
		if rec.Code != http.StatusServiceUnavailable {
			t.Errorf("GET %s 状态码 = %d，期望 503", item[0], rec.Code)
			continue
		}
		if rec.Body.String() != `{"error":"`+item[1]+`"}` {
			t.Errorf("GET %s 响应体 = %q，期望 %q", item[0], rec.Body.String(), `{"error":"`+item[1]+`"}`)
		}
	}
}

func Test日志片无关容器边界读端点与404文案(t *testing.T) {
	// 日志片与容器边界无关：真实打开（临时目录，不碰 ~/.Elysian），读端点照常 200。
	svc := logs.OpenService(filepath.Join(t.TempDir(), "logs.sqlite"), nil)
	t.Cleanup(func() { _ = svc.Close() })
	handler := newAssemblyHandler(t, svc, auth.Deps{Enabled: false})
	runtime := handler.(*Runtime)
	t.Cleanup(func() { _ = runtime.Close(context.Background()) })

	rec := httptest.NewRecorder()
	handler.ServeHTTP(rec, httptest.NewRequest(http.MethodGet, "/api/logs/runtime", nil))
	if rec.Code != http.StatusOK {
		t.Fatalf("GET /api/logs/runtime 状态码 = %d，期望 200", rec.Code)
	}
	if got := rec.Header().Get("Cache-Control"); got != "no-store" {
		t.Errorf("Cache-Control = %q，期望 no-store", got)
	}
	var runtimeBody struct {
		Entries []map[string]any `json:"entries"`
	}
	if err := json.Unmarshal(rec.Body.Bytes(), &runtimeBody); err != nil {
		t.Fatalf("运行日志响应不是 JSON：%v", err)
	}
	if len(runtimeBody.Entries) != 0 {
		t.Fatalf("空库 entries 应为空：%v", runtimeBody.Entries)
	}

	rec = httptest.NewRecorder()
	handler.ServeHTTP(rec, httptest.NewRequest(http.MethodGet, "/api/logs/nowhere", nil))
	if rec.Code != http.StatusNotFound {
		t.Fatalf("GET /api/logs/nowhere 状态码 = %d，期望 404", rec.Code)
	}
	if rec.Body.String() != `{"error":"未知日志端点：GET /nowhere"}` {
		t.Errorf("响应体 = %q", rec.Body.String())
	}
	if err := runtime.Close(context.Background()); err != nil {
		t.Fatal(err)
	}
	rec = httptest.NewRecorder()
	logs.NewRouter(logs.Deps{Service: svc}).ServeHTTP(rec, httptest.NewRequest(http.MethodGet, "/runtime", nil))
	if rec.Code != http.StatusOK {
		t.Fatalf("关闭 Runtime 不得关闭由外部注入的日志库：%d %s", rec.Code, rec.Body)
	}
}

func TestRuntimeClosesOwnedLogs(t *testing.T) {
	dir := t.TempDir()
	previous := paths.Default
	paths.Default.LogsSqlite = filepath.Join(dir, "logs.sqlite")
	paths.Default.PlatformLogsDir = filepath.Join(dir, "platform")
	t.Cleanup(func() { paths.Default = previous })
	runtime := newAssemblyHandler(t, nil, auth.Deps{Enabled: false}).(*Runtime)
	t.Cleanup(func() { _ = runtime.Close(context.Background()) })
	readLogs := func() *httptest.ResponseRecorder {
		rec := httptest.NewRecorder()
		runtime.ServeHTTP(rec, httptest.NewRequest(http.MethodGet, "/api/logs/runtime", nil))
		return rec
	}
	if rec := readLogs(); rec.Code != http.StatusOK {
		t.Fatalf("Runtime 自开的日志库应可查询：%d %s", rec.Code, rec.Body)
	}
	if err := runtime.Close(context.Background()); err != nil {
		t.Fatal(err)
	}
	if rec := readLogs(); rec.Code != http.StatusInternalServerError {
		t.Fatalf("Runtime 关闭后自开的日志库仍可查询：%d %s", rec.Code, rec.Body)
	}
}

func Test审计先于鉴权401写请求落failure操作日志(t *testing.T) {
	fake := &fakeLogsService{}
	handler := newAssemblyHandler(t, fake, auth.Deps{Enabled: true})

	rec := httptest.NewRecorder()
	handler.ServeHTTP(rec, sameOriginRequest(http.MethodPost, "/api/docker/containers", `{"image":"nginx"}`))
	if rec.Code != http.StatusUnauthorized {
		t.Fatalf("状态码 = %d，期望 401（鉴权先于片内可用性）", rec.Code)
	}
	if rec.Body.String() != `{"error":"未登录或会话已过期"}` {
		t.Fatalf("响应体 = %q", rec.Body.String())
	}
	ops, logins := fake.snapshot()
	if len(ops) != 1 {
		t.Fatalf("操作日志应恰一条（审计先于鉴权、无双重记账）：%+v", ops)
	}
	op := ops[0]
	if op.Category != "containers" || op.Result != "failure" || op.Method != http.MethodPost ||
		op.Path != "/api/docker/containers" || op.HTTPStatus == nil || *op.HTTPStatus != 401 {
		t.Fatalf("操作日志字段：%+v", op)
	}
	if len(logins) != 0 {
		t.Fatalf("非登录端点不应落登录日志：%+v", logins)
	}
}

func Test整片503不记操作日志(t *testing.T) {
	fake := &fakeLogsService{}
	handler := newAssemblyHandler(t, fake, auth.Deps{Enabled: false})

	rec := httptest.NewRecorder()
	handler.ServeHTTP(rec, sameOriginRequest(http.MethodPost, "/api/files/copy", `{"from":"/a","to":"/b"}`))
	if rec.Code != http.StatusServiceUnavailable {
		t.Fatalf("状态码 = %d，期望 503", rec.Code)
	}
	ops, _ := fake.snapshot()
	if len(ops) != 0 {
		t.Fatalf("整片 503（服务未发生）不应记操作日志：%+v", ops)
	}
}

// 鉴权豁免双尾斜杠不放行（authConfig.test.ts:32 锚点在真实装配栈的对齐）：TS
// requireSession 收到原始未归一路径，双尾斜杠形剥单个尾斜杠后不在豁免清单、无会话
// 必 401；StripTailSlash 与豁免判定若各自剥一层会把双斜杠误判为豁免——无会话请求
// 越过 401 闸门、最终落到路由层 404 而非 TS 的 401，本锚点钉死豁免判定以剥前原始
// 路径为准。
func Test鉴权豁免双尾斜杠不放行(t *testing.T) {
	handler := newAssemblyHandler(t, &fakeLogsService{}, auth.Deps{Enabled: true})
	for _, item := range []struct {
		method string
		path   string
	}{
		{http.MethodGet, "/api/health//"},
		{http.MethodGet, "/api/auth/session//"},
		{http.MethodPost, "/api/auth/login//"},
		{http.MethodPost, "/api/auth/logout//"},
	} {
		var req *http.Request
		if item.method == http.MethodPost {
			req = sameOriginRequest(item.method, item.path, "")
		} else {
			req = httptest.NewRequest(item.method, item.path, nil)
		}
		rec := httptest.NewRecorder()
		handler.ServeHTTP(rec, req)
		if rec.Code != http.StatusUnauthorized {
			t.Errorf("%s %s 状态码 = %d，期望 401（双尾斜杠不在豁免清单）", item.method, item.path, rec.Code)
		}
	}
}

func Test登录会话登出最小链路(t *testing.T) {
	fake := &fakeLogsService{}
	handler := newAssemblyHandler(t, fake, auth.Deps{Enabled: true, DevAccount: true})

	// 登录失败：错误文案逐字 + failure 操作日志与登录日志各一条。
	rec := httptest.NewRecorder()
	handler.ServeHTTP(rec, sameOriginRequest(http.MethodPost, "/api/auth/login",
		`{"username":"dev","password":"wrong-password"}`))
	if rec.Code != http.StatusUnauthorized || rec.Body.String() != `{"error":"用户名或密码错误"}` {
		t.Fatalf("登录失败响应 = %d %s", rec.Code, rec.Body.String())
	}
	ops, logins := fake.snapshot()
	if len(ops) != 1 || ops[0].Category != "auth" || ops[0].Action != "登录面板" || ops[0].Result != "failure" {
		t.Fatalf("失败登录操作日志：%+v", ops)
	}
	if len(logins) != 1 || logins[0].Status != "failure" {
		t.Fatalf("失败登录登录日志：%+v", logins)
	}

	// 登录成功：Set-Cookie 逐字前缀 + 会话可探测。
	rec = httptest.NewRecorder()
	handler.ServeHTTP(rec, sameOriginRequest(http.MethodPost, "/api/auth/login",
		`{"username":"dev","password":"dev-elysian"}`))
	if rec.Code != http.StatusOK || rec.Body.String() != `{"ok":true}` {
		t.Fatalf("登录成功响应 = %d %s", rec.Code, rec.Body.String())
	}
	cookie := rec.Header().Get("Set-Cookie")
	if !strings.HasPrefix(cookie, "elysian_session=") || !strings.Contains(cookie, "Path=/; HttpOnly; SameSite=Lax; Max-Age=604800") {
		t.Fatalf("Set-Cookie = %q", cookie)
	}
	sessionID := strings.TrimSuffix(strings.TrimPrefix(cookie, "elysian_session="), "; Path=/; HttpOnly; SameSite=Lax; Max-Age=604800")
	if len(sessionID) != 43 {
		t.Fatalf("会话 id 长度 = %d，期望 43（%q）", len(sessionID), sessionID)
	}

	// 会话探测：authenticated:true 且带 devAccount 标记。
	rec = httptest.NewRecorder()
	sessionReq := httptest.NewRequest(http.MethodGet, "/api/auth/session", nil)
	sessionReq.Header.Set("Cookie", "elysian_session="+sessionID)
	handler.ServeHTTP(rec, sessionReq)
	if rec.Code != http.StatusOK || rec.Body.String() != `{"authenticated":true,"devAccount":true,"username":"dev"}` {
		t.Fatalf("会话探测 = %d %s", rec.Code, rec.Body.String())
	}

	// 会话有效时可达容器片：LocalDemo 整片 503 文案（鉴权已过、路由已命中挂载）。
	rec = httptest.NewRecorder()
	dockerReq := httptest.NewRequest(http.MethodGet, "/api/docker/containers", nil)
	dockerReq.Header.Set("Cookie", "elysian_session="+sessionID)
	handler.ServeHTTP(rec, dockerReq)
	if rec.Code != http.StatusServiceUnavailable || rec.Body.String() != `{"error":"真实容器管理仅在 Docker 容器内可用"}` {
		t.Fatalf("带会话访问容器片 = %d %s", rec.Code, rec.Body.String())
	}

	// 登出：幂等清 Cookie；会话即刻失效（下次探测未登录）。
	rec = httptest.NewRecorder()
	logoutReq := sameOriginRequest(http.MethodPost, "/api/auth/logout", "")
	logoutReq.Header.Set("Cookie", "elysian_session="+sessionID)
	handler.ServeHTTP(rec, logoutReq)
	if rec.Code != http.StatusOK || rec.Body.String() != `{"ok":true}` {
		t.Fatalf("登出响应 = %d %s", rec.Code, rec.Body.String())
	}
	if cookie := rec.Header().Get("Set-Cookie"); !strings.HasPrefix(cookie, "elysian_session=; Path=/; HttpOnly; SameSite=Lax; Max-Age=0") {
		t.Fatalf("登出 Set-Cookie = %q", cookie)
	}
	rec = httptest.NewRecorder()
	sessionReq = httptest.NewRequest(http.MethodGet, "/api/auth/session", nil)
	sessionReq.Header.Set("Cookie", "elysian_session="+sessionID)
	handler.ServeHTTP(rec, sessionReq)
	if rec.Code != http.StatusOK || rec.Body.String() != `{"authenticated":false,"devAccount":true}` {
		t.Fatalf("登出后会话探测 = %d %s", rec.Code, rec.Body.String())
	}
	// 成功登录的登录日志（failure 一条 + success 一条）。
	_, logins = fake.snapshot()
	if len(logins) != 2 || logins[1].Status != "success" {
		t.Fatalf("登录日志序列：%+v", logins)
	}
}
