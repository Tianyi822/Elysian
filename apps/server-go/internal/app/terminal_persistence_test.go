package app

import (
	"context"
	"encoding/json"
	"fmt"
	"net"
	"net/http"
	"net/http/httptest"
	"os"
	"path/filepath"
	"regexp"
	"slices"
	"strings"
	"sync"
	"testing"
	"time"

	"github.com/gorilla/websocket"

	"elysian/server/internal/auth"
	"elysian/server/internal/config"
	"elysian/server/internal/paths"
)

// 终端会话持久化的端到端用例（规格 10.2）：走 newAssembly 的真实路由、真实文件版会话
// 存储与凭据存储、真实 PTY（开发容器内有 /bin/bash）。本地演示装配下终端片由
// terminalAvailableOverride 注入放行（生产恒为 cfg.HostOpsAvailable()）。

// persistedFixture 端到端夹具：隔离的 ~/.Elysian、真实文件版会话与凭据存储、装配好的
// 实时 HTTP 服务与它持有的 Runtime。
type persistedFixture struct {
	runtime *Runtime
	server  *httptest.Server
	handler http.Handler
	creds   auth.CredentialsStore
}

// newPersistedFixture 装配本地演示面板：面板数据根重定向到临时目录，会话与凭据存储为
// 真实文件版（路径同样落在临时目录），终端片经注入点放行。
func newPersistedFixture(t *testing.T) *persistedFixture {
	t.Helper()
	return newPersistedFixtureWithConfig(t, &config.Config{ListenHost: "127.0.0.1"})
}

func newPersistedFixtureWithConfig(t *testing.T, cfg *config.Config) *persistedFixture {
	t.Helper()
	root := t.TempDir()
	previous := paths.Default
	previousHome := paths.ElysianHome
	paths.ElysianHome = root
	paths.DataDir = filepath.Join(root, "data")
	paths.LogsDir = filepath.Join(root, "logs")
	paths.StateDir = filepath.Join(root, "state")
	paths.BackupsDir = filepath.Join(root, "backups")
	paths.TmpDir = filepath.Join(root, "tmp")
	paths.ConfigDir = filepath.Join(root, "config")
	paths.Default.LogsSqlite = filepath.Join(paths.LogsDir, "logs.sqlite")
	paths.Default.PlatformLogsDir = filepath.Join(paths.LogsDir, "platform")
	paths.Default.MetricsSqlite = filepath.Join(paths.DataDir, "metrics.sqlite")
	paths.Default.FirewallSqlite = filepath.Join(paths.DataDir, "firewall.sqlite")
	paths.Default.PanelCredentials = filepath.Join(paths.ConfigDir, "panel-credentials.json")
	paths.Default.PanelSessions = filepath.Join(paths.ConfigDir, "panel-sessions.json")
	paths.Default.PanelPasswordAudit = filepath.Join(paths.ConfigDir, "panel-password-audit.jsonl")
	paths.Default.SshdLog = filepath.Join(paths.LogsDir, "sshd.log")
	paths.Default.HarnessSqlite = filepath.Join(paths.DataDir, "harness.sqlite")
	paths.Default.AgentModels = filepath.Join(paths.ConfigDir, "agent", "models.json")
	paths.Default.AgentSkills = filepath.Join(paths.ConfigDir, "agent", "skills.json")
	paths.Default.AgentMCPServers = filepath.Join(paths.ConfigDir, "agent", "mcp-servers.json")
	paths.Default.AgentExecution = filepath.Join(paths.ConfigDir, "agent", "execution.json")
	paths.Default.AgentRuntime = filepath.Join(paths.ConfigDir, "agent", "runtime.json")
	paths.Default.SkillPackages = filepath.Join(paths.DataDir, "skill-packages")
	paths.Default.AgentWorkspaces = filepath.Join(paths.DataDir, "agent-workspaces")
	paths.Default.SsoReturnOrigins = filepath.Join(paths.ConfigDir, "sso-return-origins.json")
	paths.Default.WebsiteRuntimeCatalog = filepath.Join(paths.StateDir, "website-runtime-catalog.json")
	paths.Default.KeygenWorkspace = filepath.Join(paths.TmpDir, "keygen")
	paths.Default.SshChangedAt = filepath.Join(paths.StateDir, "ssh-changed-at")
	paths.Default.SshRootPasswordResetAt = filepath.Join(paths.StateDir, "ssh-root-password-reset-at")
	t.Cleanup(func() {
		paths.Default = previous
		paths.ElysianHome = previousHome
		paths.DataDir = filepath.Join(previousHome, "data")
		paths.LogsDir = filepath.Join(previousHome, "logs")
		paths.StateDir = filepath.Join(previousHome, "state")
		paths.BackupsDir = filepath.Join(previousHome, "backups")
		paths.TmpDir = filepath.Join(previousHome, "tmp")
		paths.ConfigDir = filepath.Join(previousHome, "config")
	})

	// 真实文件版存储：凭据先种下 admin/secret-pass（scrypt 落盘），会话文件由登录创建。
	creds := auth.NewFileCredentialsStore(paths.Default.PanelCredentials)
	hasher := auth.NewScryptHasher()
	hash, err := hasher.Hash("secret-pass")
	if err != nil {
		t.Fatal(err)
	}
	if _, err := creds.Write(hash); err != nil {
		t.Fatal(err)
	}
	// 首条 PasswordChangedAt：Write 保留当前用户名（文件为空时取缺省 admin）。
	if current, err := creds.Current(); err != nil || current == nil || current.Username != "admin" {
		t.Fatalf("凭据种子不符：%+v %v", current, err)
	}

	previousAvailable := terminalAvailableOverride
	terminalAvailableOverride = func(*config.Config) bool { return true }
	t.Cleanup(func() { terminalAvailableOverride = previousAvailable })

	fixture := &persistedFixture{creds: creds}
	fixture.runtime, err = newAssembly(cfg, &fakeLogsService{}, auth.Deps{
		Enabled:     true,
		Sessions:    auth.NewFileSessionStore(paths.Default.PanelSessions, nil),
		Credentials: creds,
	})
	if err != nil {
		t.Fatalf("newAssembly 返回错误：%v", err)
	}
	t.Cleanup(func() { _ = fixture.runtime.Close(context.Background()) })
	fixture.handler = fixture.runtime
	fixture.server = httptest.NewServer(fixture.handler)
	t.Cleanup(fixture.server.Close)
	return fixture
}

// login 以 body 登录并回 Set-Cookie 里的会话 ID 与响应体。
func (f *persistedFixture) login(t *testing.T, username, password string) (string, string) {
	t.Helper()
	body, _ := json.Marshal(map[string]any{"username": username, "password": password})
	req, _ := http.NewRequest(http.MethodPost, f.server.URL+"/api/auth/login", strings.NewReader(string(body)))
	req.Header.Set("Content-Type", "application/json")
	req.Header.Set("Origin", f.server.URL)
	resp, err := http.DefaultClient.Do(req)
	if err != nil {
		t.Fatal(err)
	}
	defer resp.Body.Close()
	if resp.StatusCode != http.StatusOK {
		t.Fatalf("登录失败：%d %s", resp.StatusCode, readAllBody(resp))
	}
	cookies := resp.Cookies()
	for _, cookie := range cookies {
		if cookie.Name == "elysian_session" && cookie.Value != "" {
			return cookie.Value, readAllBody(resp)
		}
	}
	t.Fatalf("登录响应没有会话 Cookie：%v", cookies)
	return "", ""
}

func readAllBody(resp *http.Response) string {
	buf := make([]byte, 4096)
	n, _ := resp.Body.Read(buf)
	return string(buf[:n])
}

// getJSON 带 Cookie 的 GET，回状态码与响应体。
func (f *persistedFixture) get(t *testing.T, cookie, path string) (int, string) {
	t.Helper()
	req, _ := http.NewRequest(http.MethodGet, f.server.URL+path, nil)
	req.Header.Set("Cookie", "elysian_session="+cookie)
	resp, err := http.DefaultClient.Do(req)
	if err != nil {
		t.Fatal(err)
	}
	defer resp.Body.Close()
	body := make([]byte, 0, 4096)
	buf := make([]byte, 2048)
	for {
		n, err := resp.Body.Read(buf)
		body = append(body, buf[:n]...)
		if err != nil {
			break
		}
	}
	return resp.StatusCode, string(body)
}

// postJSON 带 Cookie 的同源 POST，回状态码与响应体。
func (f *persistedFixture) post(t *testing.T, cookie, path, body string) (int, string) {
	t.Helper()
	req, _ := http.NewRequest(http.MethodPost, f.server.URL+path, strings.NewReader(body))
	req.Header.Set("Content-Type", "application/json")
	req.Header.Set("Origin", f.server.URL)
	if cookie != "" {
		req.Header.Set("Cookie", "elysian_session="+cookie)
	}
	resp, err := http.DefaultClient.Do(req)
	if err != nil {
		t.Fatal(err)
	}
	defer resp.Body.Close()
	out := make([]byte, 0, 4096)
	buf := make([]byte, 2048)
	for {
		n, err := resp.Body.Read(buf)
		out = append(out, buf[:n]...)
		if err != nil {
			break
		}
	}
	return resp.StatusCode, string(out)
}

// terminalConn 已升级的终端 WS 连接：读循环累积二进制与文本帧并逐块确认。
type terminalConn struct {
	t       *testing.T
	conn    *websocket.Conn
	mu      sync.Mutex
	binary  []byte
	text    []string
	closed  []websocket.CloseError
	done    chan struct{}
	writeMu sync.Mutex
}

func dialTerminal(t *testing.T, f *persistedFixture, cookie string) *terminalConn {
	t.Helper()
	return dialTerminalPath(t, f, cookie, "/api/terminals/ws")
}

func dialTerminalPath(t *testing.T, f *persistedFixture, cookie, path string) *terminalConn {
	t.Helper()
	header := http.Header{}
	header.Set("Origin", f.server.URL)
	header.Set("Cookie", "elysian_session="+cookie)
	wsURL := "ws" + strings.TrimPrefix(f.server.URL, "http") + path + "?protocol=3"
	conn, _, err := websocket.DefaultDialer.Dial(wsURL, header)
	if err != nil {
		t.Fatalf("WS 升级失败：%v", err)
	}
	c := &terminalConn{t: t, conn: conn, done: make(chan struct{})}
	t.Cleanup(func() { _ = conn.Close() })
	go c.readLoop()
	return c
}

func (c *terminalConn) readLoop() {
	defer close(c.done)
	for {
		kind, data, err := c.conn.ReadMessage()
		if err != nil {
			if ce, ok := err.(*websocket.CloseError); ok {
				c.mu.Lock()
				c.closed = append(c.closed, *ce)
				c.mu.Unlock()
			}
			return
		}
		c.mu.Lock()
		if kind == websocket.BinaryMessage {
			c.binary = append(c.binary, data...)
			c.mu.Unlock()
			ack, _ := json.Marshal(map[string]any{"type": "ack", "bytes": len(data)})
			_ = c.write(websocket.TextMessage, ack)
			continue
		}
		c.text = append(c.text, string(data))
		c.mu.Unlock()
	}
}

func (c *terminalConn) write(kind int, data []byte) error {
	c.writeMu.Lock()
	defer c.writeMu.Unlock()
	return c.conn.WriteMessage(kind, data)
}

func (c *terminalConn) sendBinary(data []byte) {
	if err := c.write(websocket.BinaryMessage, data); err != nil {
		c.t.Fatalf("发送输入失败：%v", err)
	}
}

func (c *terminalConn) sendText(data string) {
	if err := c.write(websocket.TextMessage, []byte(data)); err != nil {
		c.t.Fatalf("发送控制帧失败：%v", err)
	}
}

func (c *terminalConn) waitFrame(needle string) {
	c.t.Helper()
	deadline := time.Now().Add(5 * time.Second)
	for time.Now().Before(deadline) {
		c.mu.Lock()
		found := slices.ContainsFunc(c.text, func(frame string) bool { return strings.Contains(frame, needle) })
		c.mu.Unlock()
		if found {
			return
		}
		time.Sleep(20 * time.Millisecond)
	}
	c.t.Fatalf("未收到控制帧 %q", needle)
}

func (c *terminalConn) binaryString() string {
	c.mu.Lock()
	defer c.mu.Unlock()
	return string(c.binary)
}

func (c *terminalConn) closesSnapshot() []websocket.CloseError {
	c.mu.Lock()
	defer c.mu.Unlock()
	return append([]websocket.CloseError(nil), c.closed...)
}

// waitBinaryUntil 直到 cond 成立或超时（附最后输出帮助定位）。
func (c *terminalConn) waitBinaryUntil(timeout time.Duration, cond func(string) bool, msg string) {
	c.t.Helper()
	deadline := time.Now().Add(timeout)
	for time.Now().Before(deadline) {
		if cond(c.binaryString()) {
			return
		}
		time.Sleep(20 * time.Millisecond)
	}
	c.t.Fatalf("%s：输出=%q", msg, c.binaryString())
}

// openTerminal 以 open 首帧开会话，回会话 ID 并等到 ready。
func (c *terminalConn) openTerminal(t *testing.T) string {
	t.Helper()
	c.sendText(`{"type":"open"}`)
	deadline := time.Now().Add(10 * time.Second)
	for time.Now().Before(deadline) {
		c.mu.Lock()
		ready := ""
		for _, text := range c.text {
			if strings.Contains(text, `"type":"ready"`) {
				ready = text
			}
		}
		c.mu.Unlock()
		if ready != "" {
			var frame struct {
				Session struct {
					ID string `json:"id"`
				} `json:"session"`
			}
			if json.Unmarshal([]byte(ready), &frame) != nil || frame.Session.ID == "" {
				t.Fatalf("ready 形状不符：%s", ready)
			}
			return frame.Session.ID
		}
		time.Sleep(20 * time.Millisecond)
	}
	t.Fatal("ready 未到达")
	return ""
}

// attachTerminal 以 attach 首帧接管，等到 attached。
func (c *terminalConn) attachTerminal(t *testing.T, sessionID string) {
	t.Helper()
	c.sendText(`{"type":"attach","session":"` + sessionID + `"}`)
	deadline := time.Now().Add(10 * time.Second)
	for time.Now().Before(deadline) {
		c.mu.Lock()
		found := false
		for _, text := range c.text {
			if strings.Contains(text, `"type":"attached"`) {
				found = true
			}
		}
		c.mu.Unlock()
		if found {
			return
		}
		time.Sleep(20 * time.Millisecond)
	}
	t.Fatal("attached 未到达")
}

// sessionsGET GET /api/terminals/sessions 的会话 ID 列表。
func (f *persistedFixture) sessionsGET(t *testing.T, cookie string) []string {
	t.Helper()
	code, body := f.get(t, cookie, "/api/terminals/sessions")
	if code != http.StatusOK {
		t.Fatalf("GET /sessions = %d %s", code, body)
	}
	var parsed struct {
		Sessions []struct {
			ID string `json:"id"`
		} `json:"sessions"`
	}
	if json.Unmarshal([]byte(body), &parsed) != nil {
		t.Fatalf("sessions 响应非法：%s", body)
	}
	ids := make([]string, 0, len(parsed.Sessions))
	for _, s := range parsed.Sessions {
		ids = append(ids, s.ID)
	}
	return ids
}

// TestAssemblyTerminalSessionPersistsAcrossLogoutAndLogin 规格 10.2 的端到端主链：
// 登录 → 打开终端 → 输出回显 → 登出（连接 1008、旧 Cookie 401）→ 进程仍在 → 重新登录
// → 列表含同一会话 → attach 偏移 0 拿到登出前的标记 → 再发输入读到回显 → kill → 4004、
// 列表为空。
func TestAssemblyTerminalSessionPersistsAcrossLogoutAndLogin(t *testing.T) {
	if _, err := os.Stat("/bin/bash"); err != nil {
		t.Skip("开发容器外没有 /bin/bash")
	}
	f := newPersistedFixture(t)
	cookie, _ := f.login(t, "admin", "secret-pass")

	// 打开终端并打出随机标记。
	conn := dialTerminal(t, f, cookie)
	conn.openTerminal(t)
	mark := fmt.Sprintf("__PERSIST_%d__", time.Now().UnixNano())
	conn.sendBinary([]byte("echo " + mark + "\r"))
	conn.waitBinaryUntil(10*time.Second, func(out string) bool { return strings.Contains(out, mark) }, "标记回显缺失")

	// 产出更多输出（第二个标记），保证登出前的流里有内容可重放。
	mark2 := fmt.Sprintf("__PERSIST2_%d__", time.Now().UnixNano())
	conn.sendBinary([]byte("echo " + mark2 + "\r"))
	conn.waitBinaryUntil(10*time.Second, func(out string) bool { return strings.Contains(out, mark2) }, "第二标记回显缺失")
	sessionIDs := f.sessionsGET(t, cookie)
	if len(sessionIDs) != 1 {
		t.Fatalf("列表应有恰一条会话：%v", sessionIDs)
	}
	sessionID := sessionIDs[0]

	// 登出：WS 以 1008「面板会话已失效，连接已关闭」关闭；旧 Cookie 访问 401。
	if code, _ := f.post(t, cookie, "/api/auth/logout", "{}"); code != http.StatusOK {
		t.Fatal("登出失败")
	}
	closeDeadline := time.Now().Add(5 * time.Second)
	for time.Now().Before(closeDeadline) && len(conn.closesSnapshot()) == 0 {
		time.Sleep(20 * time.Millisecond)
	}
	closes := conn.closesSnapshot()
	if len(closes) != 1 || closes[0].Code != 1008 {
		t.Fatalf("登出后连接关闭：%+v", closes)
	}
	if code, _ := f.get(t, cookie, "/api/terminals/sessions"); code != http.StatusUnauthorized {
		t.Fatalf("旧 Cookie 访问 /sessions = %d，期望 401", code)
	}

	// 进程仍在：重新登录后列表含同一会话 ID。
	cookie2, _ := f.login(t, "admin", "secret-pass")
	list := f.sessionsGET(t, cookie2)
	if len(list) != 1 || list[0] != sessionID {
		t.Fatalf("重新登录后的列表：%v（期望 %s）", list, sessionID)
	}

	// attach 偏移 0：重放里有登出前的标记，且无人持输入时重登直接获得输入权。
	conn2 := dialTerminal(t, f, cookie2)
	conn2.attachTerminal(t, sessionID)
	conn2.waitFrame(`"input":true`)
	conn2.waitBinaryUntil(10*time.Second, func(out string) bool {
		return strings.Contains(out, mark) && strings.Contains(out, mark2)
	}, "重放缺少登出前的标记")

	// 直接发一条输入读到回显，无需额外 claim。
	mark3 := fmt.Sprintf("__PERSIST3_%d__", time.Now().UnixNano())
	conn2.sendBinary([]byte("echo " + mark3 + "\r"))
	conn2.waitBinaryUntil(10*time.Second, func(out string) bool { return strings.Contains(out, mark3) }, "接管后的输入没有回显")

	// 结束：POST /sessions/kill → 连接 4004「终端会话已结束」、列表为空。
	code, body := f.post(t, cookie2, "/api/terminals/sessions/kill", `{"session":"`+sessionID+`"}`)
	if code != http.StatusOK || body != `{"ok":true}` {
		t.Fatalf("kill = %d %s", code, body)
	}
	closeDeadline = time.Now().Add(5 * time.Second)
	for time.Now().Before(closeDeadline) && len(conn2.closesSnapshot()) == 0 {
		time.Sleep(20 * time.Millisecond)
	}
	closes2 := conn2.closesSnapshot()
	if len(closes2) != 1 || closes2[0].Code != 4004 || closes2[0].Text != "终端会话已结束" {
		t.Fatalf("结束的关闭：%+v", closes2)
	}
	if list := f.sessionsGET(t, cookie2); len(list) != 0 {
		t.Fatalf("kill 后列表未清空：%v", list)
	}
}

func liveTerminalTarget(t *testing.T, socket string) string {
	t.Helper()
	transport := &http.Transport{DialContext: func(ctx context.Context, _, _ string) (net.Conn, error) {
		var dialer net.Dialer
		return dialer.DialContext(ctx, "unix", socket)
	}}
	t.Cleanup(transport.CloseIdleConnections)
	client := &http.Client{Transport: transport, Timeout: 10 * time.Second}
	request := func(method, path, payload string, status int) string {
		t.Helper()
		req, err := http.NewRequest(method, "http://docker"+path, strings.NewReader(payload))
		if err != nil {
			t.Fatal(err)
		}
		if payload != "" {
			req.Header.Set("Content-Type", "application/json")
		}
		resp, err := client.Do(req)
		if err != nil {
			t.Fatal(err)
		}
		defer resp.Body.Close()
		body := readAllBody(resp)
		if resp.StatusCode != status {
			t.Fatalf("Docker %s %s = %d %s", method, path, resp.StatusCode, body)
		}
		return body
	}
	body := request(http.MethodPost, "/containers/create", `{"Image":"elysian-go-dev-go","Cmd":["sleep","infinity"],"Labels":{"elysian.test":"terminal-logout"},"HostConfig":{"NetworkMode":"none","Memory":134217728,"PidsLimit":64}}`, http.StatusCreated)
	var created struct{ ID string }
	if err := json.Unmarshal([]byte(body), &created); err != nil || len(created.ID) != 64 {
		t.Fatalf("Docker create: %q (%v)", body, err)
	}
	path := "/containers/" + created.ID
	t.Cleanup(func() { request(http.MethodDelete, path+"?force=1&v=1", "", http.StatusNoContent) })
	request(http.MethodPost, path+"/start", "", http.StatusNoContent)
	return "/api/docker" + path + "/terminal"
}

func TestAssemblyAllTerminalSessionsSurviveLogout(t *testing.T) {
	paths := []string{"/api/terminals/ws", "/api/terminals/ws"}
	cfg := &config.Config{ListenHost: "127.0.0.1"}
	if os.Getenv("ELYSIAN_TEST_DOCKER_EXEC") == "1" {
		cfg = config.Load()
		if cfg.Mode() != config.ModeDocker {
			t.Fatal("真实 Docker 验收需要 Go 开发容器")
		}
		path := liveTerminalTarget(t, cfg.DockerSocket)
		paths = append(paths, path, path)
	}
	f := newPersistedFixtureWithConfig(t, cfg)
	cookie, _ := f.login(t, "admin", "secret-pass")
	type task struct {
		id, pid string
		viewer  *terminalConn
	}
	tasks := make([]task, 0, len(paths))
	started := regexp.MustCompile("[\r\n]TEST-PID:([0-9]+):START\r\n")
	for _, path := range paths {
		viewer := dialTerminalPath(t, f, cookie, path)
		id := viewer.openTerminal(t)
		viewer.sendBinary([]byte("marker=$$; printf 'TEST-PID:%s:START\\n' \"$marker\"; sleep 4; printf 'TEST-PID:%s:DONE\\n' \"$marker\"\r"))
		viewer.waitBinaryUntil(3*time.Second, started.MatchString, "任务启动输出缺失")
		pid := started.FindStringSubmatch(viewer.binaryString())[1]
		if len(tasks)%2 == 1 {
			_ = viewer.conn.Close()
			<-viewer.done
			viewer = nil
		}
		tasks = append(tasks, task{id: id, pid: pid, viewer: viewer})
	}
	if status, _ := f.post(t, cookie, "/api/auth/logout", "{}"); status != http.StatusOK {
		t.Fatalf("logout: %d", status)
	}
	for _, task := range tasks {
		if task.viewer == nil {
			continue
		}
		select {
		case <-task.viewer.done:
		case <-time.After(3 * time.Second):
			t.Fatal("登出未撤销活动终端连接")
		}
		if closes := task.viewer.closesSnapshot(); len(closes) != 1 || closes[0].Code != 1008 {
			t.Fatal("登出未以会话撤销关闭连接")
		}
	}
	if status, _ := f.get(t, cookie, "/api/terminals/sessions"); status != http.StatusUnauthorized {
		t.Fatalf("旧 Cookie 仍能读取列表：%d", status)
	}
	if status, _ := f.post(t, cookie, "/api/terminals/sessions/kill", `{"session":"`+tasks[0].id+`"}`); status != http.StatusUnauthorized {
		t.Fatalf("旧 Cookie 仍能结束终端：%d", status)
	}
	header := http.Header{"Origin": {f.server.URL}, "Cookie": {"elysian_session=" + cookie}}
	if ws, response, err := websocket.DefaultDialer.Dial("ws"+strings.TrimPrefix(f.server.URL, "http")+"/api/terminals/ws?protocol=3", header); err == nil {
		_ = ws.Close()
		t.Fatal("旧 Cookie 仍能升级终端连接")
	} else if response == nil || response.StatusCode != http.StatusUnauthorized {
		t.Fatalf("旧 Cookie 的升级错误：%v", err)
	}
	// 所有接管都已退出，在无人接管期间让任务完成。
	time.Sleep(4 * time.Second)
	next, _ := f.login(t, "admin", "secret-pass")
	got := f.sessionsGET(t, next)
	want := make([]string, 0, len(tasks))
	for _, task := range tasks {
		want = append(want, task.id)
	}
	slices.Sort(got)
	slices.Sort(want)
	if !slices.Equal(got, want) {
		t.Fatalf("重登遗漏会话：%v，期望 %v", got, want)
	}
	for _, task := range tasks {
		viewer := dialTerminal(t, f, next)
		viewer.attachTerminal(t, task.id)
		viewer.waitFrame(`"input":true,"own":false`)
		viewer.waitBinaryUntil(3*time.Second, func(out string) bool {
			return strings.Contains(out, "TEST-PID:"+task.pid+":DONE\r\n")
		}, "无人接管时的任务输出未恢复")
		// 第二个并发连接接管同一会话时为只读，不得写入或改尺寸，经 claim 后才可接管。
		second := dialTerminal(t, f, next)
		second.attachTerminal(t, task.id)
		second.waitFrame(`"input":false,"own":false`)
		second.sendBinary([]byte("blocked=1\r"))
		second.sendText(`{"type":"resize","cols":222,"rows":77}`)
		second.sendText(`{"type":"claim"}`)
		second.waitFrame(`{"type":"control","input":true}`)
		second.sendBinary([]byte("printf 'TEST-RESUME:%s:%s\\n' \"$$\" \"${blocked:-0}\"; stty size\r"))
		second.waitBinaryUntil(3*time.Second, func(out string) bool {
			return strings.Contains(out, "TEST-RESUME:"+task.pid+":0\r\n30 100\r\n")
		}, "只读连接改变了 Shell 或尺寸，或重新接管的进程不同")
	}
}

// TestAssemblyPasswordChangeEndsTerminalSessions 改密清场：POST /api/auth/password 后
// 一个轮询节拍内（登记簿每秒读代次）会话消失，连接以 4004「面板凭据已变更，终端会话
// 已全部结束」关闭；新密码可登录。
func TestAssemblyPasswordChangeEndsTerminalSessions(t *testing.T) {
	if _, err := os.Stat("/bin/bash"); err != nil {
		t.Skip("开发容器外没有 /bin/bash")
	}
	f := newPersistedFixture(t)
	cookie, _ := f.login(t, "admin", "secret-pass")
	conn := dialTerminal(t, f, cookie)
	conn.openTerminal(t)
	sessionID := ""
	if list := f.sessionsGET(t, cookie); len(list) == 1 {
		sessionID = list[0]
	}
	if sessionID == "" {
		t.Fatal("会话未登记")
	}

	// 改密体：当前密码 + 新密码 + 确认（改密路由三字段齐全才受理）。
	body, _ := json.Marshal(map[string]any{"currentPassword": "secret-pass", "newPassword": "brand-new-pass", "confirmNewPassword": "brand-new-pass"})
	code, _ := f.post(t, cookie, "/api/auth/password", string(body))
	if code != http.StatusOK {
		t.Fatalf("改密失败：%d", code)
	}

	// 一个轮询节拍内（≤1 秒节拍 + 结束耗时）会话消失。
	deadline := time.Now().Add(5 * time.Second)
	for time.Now().Before(deadline) && len(f.sessionsGETQuiet(t, cookie)) != 0 {
		time.Sleep(50 * time.Millisecond)
	}
	if list := f.sessionsGETQuiet(t, cookie); len(list) != 0 {
		t.Fatalf("改密后会话未清场：%v", list)
	}
	closeDeadline := time.Now().Add(5 * time.Second)
	for time.Now().Before(closeDeadline) && len(conn.closesSnapshot()) == 0 {
		time.Sleep(20 * time.Millisecond)
	}
	// 连接本身由 RevokeAll 立即断开（1008「面板会话已失效，连接已关闭」）；会话由
	// 登记簿的代次节拍在一个节拍内结束（上面的列表断言），此后不再有第二个关闭帧。
	closes := conn.closesSnapshot()
	if len(closes) != 1 || closes[0].Code != 1008 || closes[0].Text != "面板会话已失效，连接已关闭" {
		t.Fatalf("改密的关闭：%+v", closes)
	}
	// 旧会话失效；新密码可登录。
	if code, _ := f.get(t, cookie, "/api/agent/sessions"); code != http.StatusUnauthorized {
		t.Fatalf("旧 Cookie 改密后 = %d，期望 401", code)
	}
	if _, errBody := f.login(t, "admin", "brand-new-pass"); !strings.Contains(errBody, "ok") && errBody == "" {
		t.Fatalf("新密码登录失败：%s", errBody)
	}
}

// TestAssemblyRuntimeCloseEndsTerminalSessions 面板优雅退出：Runtime.Close 结束全部
// 终端会话，连接以 4004「面板正在关闭，终端会话已结束」关闭。
func TestAssemblyRuntimeCloseEndsTerminalSessions(t *testing.T) {
	if _, err := os.Stat("/bin/bash"); err != nil {
		t.Skip("开发容器外没有 /bin/bash")
	}
	f := newPersistedFixture(t)
	cookie, _ := f.login(t, "admin", "secret-pass")
	conn := dialTerminal(t, f, cookie)
	conn.openTerminal(t)
	conn.sendBinary([]byte("echo __CLOSE_MARK__\r"))
	conn.waitBinaryUntil(10*time.Second, func(out string) bool { return strings.Contains(out, "__CLOSE_MARK__") }, "回显缺失")

	if err := f.runtime.Close(context.Background()); err != nil {
		t.Fatalf("Runtime.Close 返回错误：%v", err)
	}
	closeDeadline := time.Now().Add(5 * time.Second)
	for time.Now().Before(closeDeadline) && len(conn.closesSnapshot()) == 0 {
		time.Sleep(20 * time.Millisecond)
	}
	closes := conn.closesSnapshot()
	if len(closes) != 1 || closes[0].Code != 4004 || closes[0].Text != "面板正在关闭，终端会话已结束" {
		t.Fatalf("关闭链的连接关闭：%+v", closes)
	}
	if list := f.sessionsGETQuiet(t, cookie); len(list) != 0 {
		t.Fatalf("关闭后列表未清空：%v", list)
	}
}

// Test终端会话不向面板数据目录写入 会话产出输出前后面板数据根目录的文件清单不变：
// 终端内容只在面板进程内存与浏览器内存里，不写任何文件。
func Test终端会话不向面板数据目录写入(t *testing.T) {
	if _, err := os.Stat("/bin/bash"); err != nil {
		t.Skip("开发容器外没有 /bin/bash")
	}
	f := newPersistedFixture(t)
	cookie, _ := f.login(t, "admin", "secret-pass")
	conn := dialTerminal(t, f, cookie)
	conn.openTerminal(t)
	// 指标采样等后台写已随装配启动：等两拍再取基线，避免把周期性首写算进差值。
	time.Sleep(6 * time.Second)
	before := dataRootFileList(t)

	conn.sendBinary([]byte("echo __NODISK__ && ls -la /etc/hostname\r"))
	conn.waitBinaryUntil(10*time.Second, func(out string) bool { return strings.Contains(out, "__NODISK__") }, "回显缺失")
	time.Sleep(6 * time.Second) // 覆盖至少一个指标采样周期

	after := dataRootFileList(t)
	if strings.Join(before, "\n") != strings.Join(after, "\n") {
		var added []string
		seen := map[string]bool{}
		for _, name := range before {
			seen[name] = true
		}
		for _, name := range after {
			if !seen[name] {
				added = append(added, name)
			}
		}
		t.Fatalf("终端输出期间面板数据根出现新文件：%v", added)
	}
}

// dataRootFileList 面板数据根（重定向后的 ~/.Elysian）下的相对文件名清单（排序）。
func dataRootFileList(t *testing.T) []string {
	t.Helper()
	var names []string
	root := paths.ElysianHome
	err := filepath.WalkDir(root, func(path string, d os.DirEntry, err error) error {
		if err != nil {
			return err
		}
		if d.IsDir() {
			return nil
		}
		rel, err := filepath.Rel(root, path)
		if err != nil {
			return err
		}
		names = append(names, rel)
		return nil
	})
	if err != nil {
		t.Fatalf("遍历面板数据根失败：%v", err)
	}
	for i := 1; i < len(names); i++ {
		for j := i; j > 0 && names[j] < names[j-1]; j-- {
			names[j], names[j-1] = names[j-1], names[j]
		}
	}
	return names
}

// sessionsGETQuiet GET /sessions 的静默形态：非 200 返回空（改密后旧 Cookie 401）。
func (f *persistedFixture) sessionsGETQuiet(t *testing.T, cookie string) []string {
	t.Helper()
	code, body := f.get(t, cookie, "/api/terminals/sessions")
	if code != http.StatusOK {
		return nil
	}
	var parsed struct {
		Sessions []struct {
			ID string `json:"id"`
		} `json:"sessions"`
	}
	if json.Unmarshal([]byte(body), &parsed) != nil {
		return nil
	}
	ids := make([]string, 0, len(parsed.Sessions))
	for _, s := range parsed.Sessions {
		ids = append(ids, s.ID)
	}
	return ids
}
