package terminals

import (
	"context"
	"encoding/json"
	"net/http"
	"net/http/httptest"
	"os"
	"path/filepath"
	"strings"
	"sync"
	"testing"
	"time"

	"elysian/server/internal/applog"
	"elysian/server/internal/middleware"
	"elysian/server/internal/seam"
	"elysian/server/internal/shared"
)

// connEnv 连接胶水夹具：登记簿 + kit + 一条已升级的假连接。
type connEnv struct {
	reg     *Registry
	kit     seam.TerminalKit
	events  seam.TerminalConnEvents
	conn    *fakeWsConn
	pty     *fakePty
	clk     clock
	ticks   *fakeTicks
	session string
}

func newConnEnv(t *testing.T, clk clock, revocation seam.SessionConnections, sessionID string) *connEnv {
	return newConnEnvWithMax(t, clk, revocation, sessionID, TERMINAL_MAX_SESSIONS)
}

// newConnEnvWithMax 指定本机会话上限的夹具变体（上限测试用）。
func newConnEnvWithMax(t *testing.T, clk clock, revocation seam.SessionConnections, sessionID string, hostMax int) *connEnv {
	t.Helper()
	p := newFakePty()
	ticks := newFakeTicks("epoch-1")
	reg, kit := NewRegistry(RegistryDeps{
		Host: seam.TerminalHostDeps{SpawnPty: func(context.Context, seam.ShellSessionSpec, seam.TerminalIdentity) (seam.PtyProcess, error) {
			return p, nil
		}},
		HostIdentity: func() seam.TerminalIdentity {
			return seam.TerminalIdentity{User: "root", HostLabel: "host", HomeDir: "/root"}
		},
		NewTimer: clk.NewTimer,
		Ticks:    ticks.ticks,
		Now:      clockNow(clk),
		Epoch:    ticks.current,
		HostMax:  hostMax,
	})
	env := connEnvOn(t, clk, revocation, sessionID, reg, kit)
	env.pty = p
	env.ticks = ticks
	return env
}

// connEnvOn 在既有登记簿上构造一条连接（上限与撤销接线测试共享登记簿用）。
func connEnvOn(t *testing.T, clk clock, revocation seam.SessionConnections, sessionID string, reg *Registry, kit seam.TerminalKit) *connEnv {
	t.Helper()
	t.Cleanup(func() { _ = reg.Close(shutdownReason, 3*time.Second) })
	events := kit.NewConnEvents(context.Background(), seam.TerminalTarget{Kind: "host"}, seam.TerminalHostDeps{}, nil, revocation, sessionID)
	env := &connEnv{reg: reg, kit: kit, events: events, conn: newFakeWsConn(), clk: clk, session: sessionID}
	t.Cleanup(events.OnClose)
	return env
}

// upgradeAndOpen 升级连接并以 open 首帧开会话，等到 ready。
func (e *connEnv) upgradeAndOpen(t *testing.T) {
	t.Helper()
	e.events.OnOpen(e.conn)
	e.events.OnMessage(e.conn, []byte(`{"type":"open"}`))
	waitFor(t, func() bool { return strings.Contains(strings.Join(e.conn.sentSnapshot(), ""), `"protocol":3`) }, "ready missing")
}

// fakeClockOf 断言夹具的钟是可控假钟（握手超时测试用）。
func fakeClockOf(t *testing.T, clk clock) *fakeClock {
	t.Helper()
	fake, ok := clk.(*fakeClock)
	if !ok {
		t.Fatal("测试期望可控假钟")
	}
	return fake
}

// binaryEvents 取连接的二进制输入能力。
func (e *connEnv) binaryEvents() seam.TerminalBinaryConnEvents {
	binary, ok := e.events.(seam.TerminalBinaryConnEvents)
	if !ok {
		e.events.OnClose()
		panic("连接胶水没有实现二进制输入能力")
	}
	return binary
}

func sessionIDFromReady(t *testing.T, conn *fakeWsConn) string {
	t.Helper()
	for _, text := range conn.sentSnapshot() {
		var frame struct {
			Type    string `json:"type"`
			Session struct {
				ID string `json:"id"`
			} `json:"session"`
		}
		if json.Unmarshal([]byte(text), &frame) == nil && frame.Type == "ready" {
			return frame.Session.ID
		}
	}
	t.Fatal("ready 帧缺失")
	return ""
}

func TestBinaryInputAndOutputAreUnchanged(t *testing.T) {
	e := newConnEnv(t, realClock{}, nil, "")
	e.upgradeAndOpen(t)
	e.binaryEvents().OnBinaryMessage(e.conn, []byte("\x1b[A\x03中文\r"))
	waitFor(t, func() bool { return len(e.pty.writesSnapshot()) == 1 }, "no input")
	if e.pty.writesSnapshot()[0] != "\x1b[A\x03中文\r" {
		t.Fatal("input changed")
	}
	e.pty.pushText("\x1b[32mhello\r\x00")
	waitFor(t, func() bool { e.conn.mu.Lock(); defer e.conn.mu.Unlock(); return len(e.conn.binary) > 0 }, "no binary output")
	e.conn.mu.Lock()
	defer e.conn.mu.Unlock()
	if string(e.conn.binary[0]) != "\x1b[32mhello\r\x00" {
		t.Fatal("output changed")
	}
}

func TestFirstFrameMustBeOpenOrAttach(t *testing.T) {
	t.Run("open 之外的首帧文本即 1008", func(t *testing.T) {
		e := newConnEnv(t, realClock{}, nil, "")
		e.events.OnOpen(e.conn)
		e.events.OnMessage(e.conn, []byte(`{"type":"resize","cols":100,"rows":30}`))
		closes := e.conn.closesSnapshot()
		if len(closes) != 1 || closes[0] != (closeRecord{1008, "终端消息类型不允许"}) {
			t.Fatalf("首帧类型门：%+v", closes)
		}
		if e.reg.count() != 0 {
			t.Fatal("被拒的首帧留下了会话")
		}
	})
	t.Run("首帧之前出现二进制即 1008", func(t *testing.T) {
		e := newConnEnv(t, realClock{}, nil, "")
		e.events.OnOpen(e.conn)
		e.binaryEvents().OnBinaryMessage(e.conn, []byte("ls\r"))
		closes := e.conn.closesSnapshot()
		if len(closes) != 1 || closes[0] != (closeRecord{1008, "终端消息类型不允许"}) {
			t.Fatalf("首帧二进制门：%+v", closes)
		}
	})
	t.Run("非法会话 ID 与坏 JSON 按解析错误关连接", func(t *testing.T) {
		e := newConnEnv(t, realClock{}, nil, "")
		e.events.OnOpen(e.conn)
		e.events.OnMessage(e.conn, []byte(`not json`))
		if closes := e.conn.closesSnapshot(); len(closes) != 1 || closes[0].code != 1008 {
			t.Fatalf("坏 JSON 首帧：%+v", closes)
		}
		e2 := newConnEnv(t, realClock{}, nil, "")
		e2.events.OnOpen(e2.conn)
		e2.events.OnMessage(e2.conn, []byte(`{"type":"attach","session":"not-a-uuid"}`))
		closes := e2.conn.closesSnapshot()
		if len(closes) != 1 || closes[0] != (closeRecord{1008, "终端接管请求无效"}) {
			t.Fatalf("非 UUID 会话 ID：%+v", closes)
		}
	})
	t.Run("合法 open 开会话", func(t *testing.T) {
		e := newConnEnv(t, realClock{}, nil, "")
		e.upgradeAndOpen(t)
		if e.reg.count() != 1 {
			t.Fatalf("open 没有登记会话：%d", e.reg.count())
		}
	})
	t.Run("合法 attach 接管既有会话", func(t *testing.T) {
		e := newConnEnv(t, realClock{}, nil, "")
		e.upgradeAndOpen(t)
		id := sessionIDFromReady(t, e.conn)
		second := newFakeWsConn()
		attachEvents := e.kit.NewConnEvents(context.Background(), seam.TerminalTarget{Kind: "host"}, seam.TerminalHostDeps{}, nil, nil, "")
		attachEvents.OnOpen(second)
		attachEvents.OnMessage(second, []byte(`{"type":"attach","session":"`+id+`"}`))
		waitFor(t, func() bool {
			for _, text := range second.sentSnapshot() {
				if strings.Contains(text, `"type":"attached"`) {
					return true
				}
			}
			return false
		}, "attached 帧缺失")
	})
	t.Run("仅宿主端点接受 attach", func(t *testing.T) {
		e := newConnEnv(t, realClock{}, nil, "")
		e.upgradeAndOpen(t)
		id := sessionIDFromReady(t, e.conn)
		for _, kind := range []string{"container", "unknown"} {
			target := seam.TerminalTarget{Kind: kind, ContainerID: strings.Repeat("c", 64)}
			events := e.kit.NewConnEvents(context.Background(), target, seam.TerminalHostDeps{}, nil, nil, "")
			conn := newFakeWsConn()
			events.OnOpen(conn)
			events.OnMessage(conn, []byte(`{"type":"attach","session":"`+id+`"}`))
			closes := conn.closesSnapshot()
			if len(closes) != 1 || closes[0] != (closeRecord{1008, "终端接管请求无效"}) {
				t.Fatalf("%s 端点的 attach：%+v", kind, closes)
			}
		}
		if e.reg.count() != 1 {
			t.Fatal("被拒绝的 attach 影响了会话")
		}
	})
}

func TestHandshakeTimeoutCloses(t *testing.T) {
	e := newConnEnv(t, newFakeClock(), nil, "")
	e.events.OnOpen(e.conn)
	fakeClockOf(t, e.clk).advance(TERMINAL_HANDSHAKE_TIMEOUT - time.Second)
	time.Sleep(15 * time.Millisecond)
	if closes := e.conn.closesSnapshot(); len(closes) != 0 {
		t.Fatalf("未到 10 秒就关闭：%+v", closes)
	}
	fakeClockOf(t, e.clk).advance(time.Second)
	waitFor(t, func() bool {
		closes := e.conn.closesSnapshot()
		return len(closes) == 1 && closes[0] == (closeRecord{1008, "终端握手超时"})
	}, "握手超时没有以 1008 关闭")
	if e.reg.count() != 0 {
		t.Fatal("握手超时留下了会话")
	}
	// 首帧已到：超时不再触发。
	e2 := newConnEnv(t, newFakeClock(), nil, "")
	e2.upgradeAndOpen(t)
	fakeClockOf(t, e2.clk).advance(TERMINAL_HANDSHAKE_TIMEOUT + time.Second)
	time.Sleep(15 * time.Millisecond)
	if closes := e2.conn.closesSnapshot(); len(closes) != 0 {
		t.Fatalf("握手完成后仍被超时关闭：%+v", closes)
	}
}

func TestRevocationDetachesWithoutKill(t *testing.T) {
	registry := newTestSessionConnections()
	e := newConnEnv(t, realClock{}, registry, "auth-session")
	e.upgradeAndOpen(t)
	id := sessionIDFromReady(t, e.conn)
	registry.Revoke("auth-session")
	waitFor(t, func() bool {
		closes := e.conn.closesSnapshot()
		return len(closes) == 1 && closes[0] == (closeRecord{seam.SessionRevokedCloseCode, seam.SessionRevokedCloseReason})
	}, "撤销没有以 1008 关闭连接")
	if e.pty.killCountValue() != 0 {
		t.Fatal("撤销结束了进程")
	}
	if e.reg.count() != 1 {
		t.Fatalf("撤销结束了会话：%d", e.reg.count())
	}
	if registry.count("auth-session") != 0 {
		t.Fatal("closer 未自摘")
	}
	// 会话保留：重新登录后可接管。
	late := &frameRecorder{}
	if sub, _, _, _ := e.reg.attachFor(context.Background(), late, id, 0, seam.TerminalLoginTagOf("next-login")); sub == nil {
		t.Fatal("撤销后会话不可接管")
	}
}

func TestRevocationDuringReplayDetachesOnlyThatSubscriber(t *testing.T) {
	registry := newTestSessionConnections()
	e := newConnEnv(t, realClock{}, registry, "auth-session")
	e.upgradeAndOpen(t)
	id := sessionIDFromReady(t, e.conn)
	// 第二条连接接管（重放阶段）。
	second := newFakeWsConn()
	attachEvents := e.kit.NewConnEvents(context.Background(), seam.TerminalTarget{Kind: "host"}, seam.TerminalHostDeps{}, nil, registry, "other-session")
	attachEvents.OnOpen(second)
	attachEvents.OnMessage(second, []byte(`{"type":"attach","session":"`+id+`"}`))
	waitFor(t, func() bool {
		for _, text := range second.sentSnapshot() {
			if strings.Contains(text, `"type":"attached"`) {
				return true
			}
		}
		return false
	}, "attached 帧缺失")
	// 第一条连接被撤销：只注销它自己。
	registry.Revoke("auth-session")
	waitFor(t, func() bool {
		closes := e.conn.closesSnapshot()
		return len(closes) == 1 && closes[0].code == seam.SessionRevokedCloseCode
	}, "被撤销的连接没有关闭")
	if len(second.closesSnapshot()) != 0 {
		t.Fatal("其他连接被波及")
	}
	if e.reg.count() != 1 || e.pty.killCountValue() != 0 {
		t.Fatal("重放中被撤销影响了会话")
	}
	// 第二条连接照常收输出。
	e.pty.pushText("still streaming")
	waitFor(t, func() bool {
		second.mu.Lock()
		defer second.mu.Unlock()
		return len(second.binary) > 0
	}, "其余订阅者没有继续收到输出")
}

func TestFramesAfterCloseAreIgnored(t *testing.T) {
	e := newConnEnv(t, realClock{}, nil, "")
	e.upgradeAndOpen(t)
	e.events.OnClose()
	e.conn.open.Store(true) // 模拟半开连接上迟到的帧
	before := len(e.conn.closesSnapshot())
	e.events.OnMessage(e.conn, []byte(`{"type":"claim"}`))
	e.binaryEvents().OnBinaryMessage(e.conn, []byte("ls\r"))
	e.events.OnMessage(e.conn, []byte(`{"type":"ping"}`))
	time.Sleep(15 * time.Millisecond)
	if len(e.conn.closesSnapshot()) != before {
		t.Fatalf("关闭后的帧产生了新关闭：%+v", e.conn.closesSnapshot())
	}
	if e.reg.count() != 1 {
		t.Fatal("关闭后的帧影响了会话")
	}
	if writes := e.pty.writesSnapshot(); len(writes) != 0 {
		t.Fatalf("关闭后的输入写进了 PTY：%q", writes)
	}
}

func TestSessionLimitRejectsBeforeRegistration(t *testing.T) {
	registry := newTestSessionConnections()
	p := newFakePty()
	ticks := newFakeTicks("epoch-1")
	reg, kit := NewRegistry(RegistryDeps{
		Host: seam.TerminalHostDeps{SpawnPty: func(context.Context, seam.ShellSessionSpec, seam.TerminalIdentity) (seam.PtyProcess, error) {
			return p, nil
		}},
		HostIdentity: func() seam.TerminalIdentity {
			return seam.TerminalIdentity{User: "root", HostLabel: "host", HomeDir: "/root"}
		},
		Epoch:   ticks.current,
		HostMax: 1,
	})
	t.Cleanup(func() { _ = reg.Close(shutdownReason, time.Second) })
	e := connEnvOn(t, realClock{}, registry, "first", reg, kit)
	e.upgradeAndOpen(t) // 上限 1 的登记簿被占满
	second := connEnvOn(t, realClock{}, registry, "second", reg, kit)
	second.events.OnOpen(second.conn)
	second.events.OnMessage(second.conn, []byte(`{"type":"open"}`))
	waitFor(t, func() bool {
		closes := second.conn.closesSnapshot()
		return len(closes) == 1 && closes[0] == (closeRecord{1008, TERMINAL_LIMIT_REASON})
	}, "超额 open 未被拒")
	if e.reg.count() != 1 || registry.count("second") != 0 {
		t.Fatalf("超额 open 留下了残留：%d %d", e.reg.count(), registry.count("second"))
	}
}

type delayedRegistry struct {
	*testSessionConnections
	entered chan struct{}
	release chan struct{}
}

func (r *delayedRegistry) Register(id string, f func()) func() {
	unregister := r.testSessionConnections.Register(id, f)
	close(r.entered)
	<-r.release
	return unregister
}

func TestCloseDuringRegistrationReclaimsLateHandle(t *testing.T) {
	registry := &delayedRegistry{newTestSessionConnections(), make(chan struct{}), make(chan struct{})}
	e := newConnEnv(t, realClock{}, registry, "s")
	var wg sync.WaitGroup
	wg.Add(1)
	go func() { defer wg.Done(); e.events.OnOpen(e.conn) }()
	<-registry.entered
	e.events.OnClose()
	close(registry.release)
	wg.Wait()
	if registry.count("s") != 0 {
		t.Fatal("迟到登记泄漏")
	}
}

const terminalPanicFixture = "fixture-terminal-panic"

type panickingFrameEvents struct{ inner sessionEvents }

func (p panickingFrameEvents) sendFrame(terminalFrame) bool  { panic(terminalPanicFixture) }
func (p panickingFrameEvents) sendData(data []byte) bool     { return p.inner.sendData(data) }
func (p panickingFrameEvents) close(code int, reason string) { p.inner.close(code, reason) }

func TestPanicLogOmitsSessionId(t *testing.T) {
	dir := t.TempDir()
	logger, err := applog.Open(dir)
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { _ = logger.Close() })
	e := newConnEnv(t, realClock{}, nil, "")
	e.upgradeAndOpen(t)
	id := sessionIDFromReady(t, e.conn)
	// 让这条订阅者的写出出口 panic：写出的任何异常都会经 recover 结束会话，面板日志
	// 不得把帧原文或会话 ID 拼进 panic 值。
	e.reg.mu.Lock()
	opener := e.reg.sessions[id].opener
	e.reg.mu.Unlock()
	opener.events = panickingFrameEvents{inner: opener.events}
	// 另一条连接接入：peers 进打开者的控制队列，写出循环把它写给 panic 出口。
	second := newFakeWsConn()
	attachEvents := e.kit.NewConnEvents(context.Background(), seam.TerminalTarget{Kind: "host"}, seam.TerminalHostDeps{}, nil, nil, "")
	attachEvents.OnOpen(second)
	attachEvents.OnMessage(second, []byte(`{"type":"attach","session":"`+id+`"}`))
	waitFor(t, func() bool { return e.reg.count() == 0 && e.pty.killCountValue() == 1 }, "写出 panic 没有结束会话")
	closes := e.conn.closesSnapshot()
	if len(closes) != 1 || closes[0].code != 1011 {
		t.Fatalf("异常改变了 WebSocket 关闭语义：%+v", closes)
	}
	data, err := os.ReadFile(filepath.Join(dir, applog.PanelLogName))
	if err != nil || !strings.Contains(string(data), terminalPanicFixture) || !strings.Contains(string(data), "writeLoop") {
		t.Fatalf("异常诊断缺失：%q %v", data, err)
	}
	if strings.Contains(string(data), id) {
		t.Fatalf("panic 诊断包含会话 ID：%q", data)
	}
}

func TestFailedKillRequestLogOmitsSessionId(t *testing.T) {
	dir := t.TempDir()
	logger, err := applog.Open(dir)
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { _ = logger.Close() })
	reg, kit := NewRegistry(RegistryDeps{
		Host: seam.TerminalHostDeps{SpawnPty: func(context.Context, seam.ShellSessionSpec, seam.TerminalIdentity) (seam.PtyProcess, error) {
			return newFakePty(), nil
		}},
		Epoch: func() (string, error) { return "none", nil },
	})
	router := newRouterWithRegistry(Deps{Available: true, Registry: reg, Kit: kit}, reg, kit)
	handler := middleware.StripTailSlash(applog.FailureLogMiddleware(router))
	missing := "deadbeef-1234-4abc-8def-deadbeefdeadf"
	req := httptest.NewRequest(http.MethodPost, "http://localhost:5173"+shared.TerminalMount+"/sessions/kill", strings.NewReader(`{"session":"`+missing+`"}`))
	req.Header.Set("Content-Type", "application/json")
	req.Header.Set("Origin", "http://localhost:5173")
	rec := httptest.NewRecorder()
	handler.ServeHTTP(rec, req)
	if rec.Code != http.StatusNotFound {
		t.Fatalf("kill = %d（%s）", rec.Code, rec.Body.String())
	}
	data, err := os.ReadFile(filepath.Join(dir, applog.PanelLogName))
	if err != nil || !strings.Contains(string(data), "POST /api/terminals/sessions/kill") {
		t.Fatalf("失败请求未落日志：%q %v", data, err)
	}
	if strings.Contains(string(data), missing) {
		t.Fatalf("失败请求日志包含会话 ID：%q", data)
	}
}

// TestFailDuringFrameEndsSession 回归（复审 鉴权-1）：处理帧 panic 的兜底必须先结束
// 会话（1011「终端消息处理失败」经 end 关掉全部订阅者的连接），而不是先注销订阅者
// 导致结束分支成为死代码。
func TestFailDuringFrameEndsSession(t *testing.T) {
	e := newConnEnv(t, realClock{}, nil, "")
	e.upgradeAndOpen(t)
	id := sessionIDFromReady(t, e.conn)
	extra := &frameRecorder{}
	e.reg.mu.Lock()
	sess := e.reg.sessions[id]
	opener := sess.opener
	e.reg.mu.Unlock()
	attachSub(t, sess, extra, 0, loginTagOf(""))
	// 直接调用 recover 兜底（OnMessage／OnBinaryMessage 的 defer 都走这里）。
	e.events.(*connEvents).failDuringFrame(opener)
	waitFor(t, func() bool { return e.reg.count() == 0 && e.pty.killCountValue() == 1 }, "帧处理 panic 没有结束会话")
	// 打开者的连接经 connSessionEvents.close 关到 fakeWsConn；attach 的 extra 是帧记录器。
	connCloses := e.conn.closesSnapshot()
	if len(connCloses) != 1 || connCloses[0] != (closeRecord{1011, "终端消息处理失败"}) {
		t.Fatalf("打开者连接的关闭：%+v", connCloses)
	}
	if closes := extra.closesSnapshot(); len(closes) != 1 || closes[0] != (closeRecord{1011, "终端消息处理失败"}) {
		t.Fatalf("attach 连接的关闭：%+v", closes)
	}
}

// TestHandshakeTimeoutDoesNotKillInFlightFirstFrame 回归（复审 协议-3）：首帧按时到达、
// 但 open 仍在处理（身份解析被测试闸门拦住）时，到点的握手计时不得关掉这条合法连接。
func TestHandshakeTimeoutDoesNotKillInFlightFirstFrame(t *testing.T) {
	clk := newFakeClock()
	p := newFakePty()
	identityGate := make(chan struct{}) // 身份解析在此等待：open 已进入、订阅者尚未登记
	entered := make(chan struct{})
	var once sync.Once
	releaseIdentity := func() { once.Do(func() { close(identityGate) }) }
	ticks := newFakeTicks("epoch-1")
	reg, kit := NewRegistry(RegistryDeps{
		Host: seam.TerminalHostDeps{SpawnPty: func(context.Context, seam.ShellSessionSpec, seam.TerminalIdentity) (seam.PtyProcess, error) {
			return p, nil
		}},
		HostIdentity: func() seam.TerminalIdentity {
			close(entered)
			<-identityGate
			return seam.TerminalIdentity{User: "root", HostLabel: "host", HomeDir: "/root"}
		},
		NewTimer: clk.NewTimer,
		Ticks:    ticks.ticks,
		Now:      clockNow(clk),
		Epoch:    ticks.current,
	})
	t.Cleanup(func() { releaseIdentity(); _ = reg.Close(shutdownReason, 3*time.Second) })
	events := kit.NewConnEvents(context.Background(), seam.TerminalTarget{Kind: "host"}, seam.TerminalHostDeps{}, nil, nil, "")
	conn := newFakeWsConn()
	events.OnOpen(conn)
	done := make(chan struct{})
	go func() {
		defer close(done)
		events.OnMessage(conn, []byte(`{"type":"open"}`))
	}()
	// 首帧已受理、open 卡在身份解析：此刻把握手计时推过时限，再放行。
	<-entered
	clk.advance(TERMINAL_HANDSHAKE_TIMEOUT + time.Second)
	releaseIdentity()
	<-done
	if closes := conn.closesSnapshot(); len(closes) != 0 {
		t.Fatalf("首帧已按时到达却被握手超时关闭：%+v", closes)
	}
	if reg.count() != 1 {
		t.Fatalf("open 未完成：%d", reg.count())
	}
	waitFor(t, func() bool { return strings.Contains(strings.Join(conn.sentSnapshot(), ""), `"type":"ready"`) }, "ready missing")
}

func TestOldConnectionCannotOpenAfterCredentialRotation(t *testing.T) {
	f := newRegistryFixture(t, false)
	ctx := seam.WithTerminalAuthorization(context.Background(), "epoch-1", func() bool { return true })
	entered, release := make(chan struct{}), make(chan struct{})
	events := newConnEvents(ctx, f.reg, seam.TerminalTarget{Kind: "host"}, f.spawnFor("host"),
		func() seam.TerminalIdentity {
			close(entered)
			<-release
			return seam.TerminalIdentity{User: "root"}
		}, nil, "old-login")
	conn := newFakeWsConn()
	events.OnOpen(conn)
	done := make(chan struct{})
	go func() {
		defer close(done)
		events.OnMessage(conn, []byte(`{"type":"open"}`))
	}()
	<-entered
	f.ticks.setEpoch("epoch-2")
	close(release)
	<-done
	if f.reg.count() != 0 || len(conn.sentSnapshot()) != 0 {
		t.Fatal("已轮换账号的旧连接登记了会话")
	}
	if got := conn.closesSnapshot(); len(got) != 1 || got[0].code != seam.SessionRevokedCloseCode {
		t.Fatalf("旧连接的关闭结果：%v", got)
	}
}
