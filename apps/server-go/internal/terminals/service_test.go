package terminals

import (
	"bytes"
	"context"
	"errors"
	"fmt"
	"os"
	"path/filepath"
	"slices"
	"strings"
	"sync"
	"sync/atomic"
	"testing"
	"time"

	"elysian/server/internal/applog"
	"elysian/server/internal/seam"
)

// ---------- 可控假连接 ----------

type closeRecord struct {
	code   int
	reason string
}

// frameRecorder 记录一条连接收到的文本帧、二进制帧与关闭，并可让写出失败、阻塞写出、
// 在关闭时回调（用来探测关闭是否发生在会话锁之外）。
type frameRecorder struct {
	mu          sync.Mutex
	frames      []terminalFrame
	data        []byte
	chunks      []int
	closes      []closeRecord
	order       []string // "T" 文本帧、"B" 二进制，按写出顺序
	failText    atomic.Bool
	failData    atomic.Bool
	autoAck     func(n int)   // 非 nil：每条二进制写出后立即按其长度确认（跟得上的连接）
	textGate    chan struct{} // 非 nil：SendText 进入后关闭 textEntered 并阻塞到它关闭
	textEntered chan struct{}
	textOnce    sync.Once
	closeHook   func()        // Close 时在记录之后、gate 之前调用
	closeGate   chan struct{} // 非 nil：Close 阻塞到它关闭
}

func (r *frameRecorder) sendFrame(f terminalFrame) bool {
	if r.failText.Load() {
		return false
	}
	if r.textGate != nil {
		r.textOnce.Do(func() { close(r.textEntered) })
		<-r.textGate
	}
	r.mu.Lock()
	r.frames = append(r.frames, f)
	r.order = append(r.order, "T")
	r.mu.Unlock()
	return true
}
func (r *frameRecorder) sendData(data []byte) bool {
	if r.failData.Load() {
		return false
	}
	r.mu.Lock()
	r.data = append(r.data, data...)
	r.chunks = append(r.chunks, len(data))
	r.order = append(r.order, "B")
	ack := r.autoAck
	r.mu.Unlock()
	if ack != nil {
		ack(len(data))
	}
	return true
}
func (r *frameRecorder) close(code int, reason string) {
	r.mu.Lock()
	r.closes = append(r.closes, closeRecord{code, reason})
	hook, gate := r.closeHook, r.closeGate
	r.mu.Unlock()
	if hook != nil {
		hook()
	}
	if gate != nil {
		<-gate
	}
}

// blockedText 让 rec 的首次文本写出阻塞到返回的放行函数被调用；entered 在写出发起后关闭。
func (r *frameRecorder) blockedText() (entered <-chan struct{}, release func()) {
	gate := make(chan struct{})
	enteredCh := make(chan struct{})
	r.textGate, r.textEntered = gate, enteredCh
	var once sync.Once
	return enteredCh, func() { once.Do(func() { close(gate) }) }
}

func (r *frameRecorder) size() int { r.mu.Lock(); defer r.mu.Unlock(); return len(r.data) }

func (r *frameRecorder) framesSnapshot() []terminalFrame {
	r.mu.Lock()
	defer r.mu.Unlock()
	return append([]terminalFrame(nil), r.frames...)
}

func (r *frameRecorder) typedFrames[T terminalFrame]() []T {
	var out []T
	for _, f := range r.framesSnapshot() {
		if v, ok := f.(T); ok {
			out = append(out, v)
		}
	}
	return out
}

func (r *frameRecorder) dataSnapshot() []byte {
	r.mu.Lock()
	defer r.mu.Unlock()
	return append([]byte(nil), r.data...)
}

func (r *frameRecorder) chunksSnapshot() []int {
	r.mu.Lock()
	defer r.mu.Unlock()
	return append([]int(nil), r.chunks...)
}

func (r *frameRecorder) closesSnapshot() []closeRecord {
	r.mu.Lock()
	defer r.mu.Unlock()
	return append([]closeRecord(nil), r.closes...)
}

func (r *frameRecorder) orderSnapshot() []string {
	r.mu.Lock()
	defer r.mu.Unlock()
	return append([]string(nil), r.order...)
}

// ---------- 夹具与读状态的小工具 ----------

type sessionFixture struct {
	reg    *Registry
	sess   *session
	opener *subscriber
	rec    *frameRecorder
	pty    *fakePty
	clk    *fakeClock
	tag    loginTag
}

func newFixtureService(spawn func(context.Context, seam.ShellSessionSpec, seam.TerminalIdentity) (seam.PtyProcess, error), clk clock) *Registry {
	reg, _ := NewRegistry(RegistryDeps{
		Host: seam.TerminalHostDeps{SpawnPty: spawn},
		HostIdentity: func() seam.TerminalIdentity {
			return seam.TerminalIdentity{User: "root", HostLabel: "host", HomeDir: "/root"}
		},
		NewTimer: clk.NewTimer,
		Now:      clockNow(clk),
		Epoch:    func() (string, error) { return "none", nil },
	})
	return reg
}

func openSession(t *testing.T, reg *Registry, rec *frameRecorder, tag loginTag) (*session, *subscriber) {
	t.Helper()
	sub, code, reason := reg.open(context.Background(), rec, tag, seam.TerminalTarget{Kind: "host"}, seam.TerminalHostDeps{}, nil)
	if sub == nil {
		t.Fatalf("打开被拒：%d %s", code, reason)
	}
	return sub.s, sub
}

func waitReady(t *testing.T, s *session) {
	t.Helper()
	waitFor(t, func() bool { s.mu.Lock(); defer s.mu.Unlock(); return s.ready }, "ready missing")
}

// fixture 打开一条进程已就绪的会话：打开者持输入权，tag 是它所属登录会话的摘要。
func fixture(t *testing.T) *sessionFixture {
	t.Helper()
	p := newFakePty()
	clk := newFakeClock()
	svc := newFixtureService(func(context.Context, seam.ShellSessionSpec, seam.TerminalIdentity) (seam.PtyProcess, error) {
		return p, nil
	}, clk)
	rec := &frameRecorder{}
	f := &sessionFixture{reg: svc, pty: p, clk: clk, rec: rec, tag: loginTagOf("login-owner")}
	f.sess, f.opener = openSession(t, svc, rec, f.tag)
	t.Cleanup(func() { f.sess.end(4004, TERMINAL_ENDED_REASON) })
	waitReady(t, f.sess)
	return f
}

// startingFixture 打开一条停在启动阶段的会话（SpawnPty 尚未返回）；release 让进程建立。
func startingFixture(t *testing.T, p *fakePty) (*sessionFixture, func()) {
	t.Helper()
	gate := make(chan struct{})
	var once sync.Once
	release := func() { once.Do(func() { close(gate) }) }
	clk := newFakeClock()
	svc := newFixtureService(func(context.Context, seam.ShellSessionSpec, seam.TerminalIdentity) (seam.PtyProcess, error) {
		<-gate
		return p, nil
	}, clk)
	rec := &frameRecorder{}
	f := &sessionFixture{reg: svc, pty: p, clk: clk, rec: rec, tag: loginTagOf("login-owner")}
	f.sess, f.opener = openSession(t, svc, rec, f.tag)
	t.Cleanup(func() { release(); f.sess.end(4004, TERMINAL_ENDED_REASON) })
	return f, release
}

// attachSub 以 rec 为连接接管会话；被拒时让测试失败。
func attachSub(t *testing.T, s *session, rec *frameRecorder, offset int64, tag loginTag) (*subscriber, *frameAttached) {
	t.Helper()
	sub, frame, code, reason := s.attach(rec, attachOptions{offset: offset, tag: tag})
	if sub == nil {
		t.Fatalf("接管被拒：%d %s", code, reason)
	}
	return sub, frame
}

// attachFast 接管一条跟得上的连接：每条二进制写出后立即确认。
func attachFast(t *testing.T, s *session, offset int64, tag loginTag) (*subscriber, *frameRecorder, *frameAttached) {
	t.Helper()
	rec := &frameRecorder{}
	sub, frame := attachSub(t, s, rec, offset, tag)
	rec.mu.Lock()
	rec.autoAck = func(n int) { sub.handleFrame(clientFrame{typ: clientFrameAck, bytes: n}) }
	rec.mu.Unlock()
	return sub, rec, frame
}

// drain 让 rec 持续确认已送出的字节，直到它收到 want 字节的二进制数据；返回全部二进制。
func drain(t *testing.T, s *session, sub *subscriber, rec *frameRecorder, want int) []byte {
	t.Helper()
	deadline := time.Now().Add(5 * time.Second)
	for {
		s.mu.Lock()
		outstanding := sub.sent - sub.acked + int64(sub.prefixPending)
		s.mu.Unlock()
		if outstanding > 0 {
			sub.handleFrame(clientFrame{typ: clientFrameAck, bytes: int(outstanding)})
		}
		if rec.size() >= want {
			return rec.dataSnapshot()
		}
		if time.Now().After(deadline) {
			t.Fatalf("只收到 %d 字节，应为 %d；关闭 %+v", rec.size(), want, rec.closesSnapshot())
		}
		time.Sleep(time.Millisecond)
	}
}

// ackRest 把订阅者已送出的字节全部确认，直到没有未确认量。
func ackRest(t *testing.T, sub *subscriber) {
	t.Helper()
	for i := 0; ; i++ {
		sent, acked, pending := sub.accounting()
		outstanding := sent - acked + pending
		if outstanding == 0 {
			return
		}
		if i > 100 {
			t.Fatal("未确认量没有清零")
		}
		sub.handleFrame(clientFrame{typ: clientFrameAck, bytes: int(outstanding)})
		time.Sleep(time.Millisecond)
	}
}

func waitDone(t *testing.T, sub *subscriber) {
	t.Helper()
	select {
	case <-sub.done:
	case <-time.After(3 * time.Second):
		t.Fatal("写出循环没有退出")
	}
}

// plainStream 不含 ESC 的确定性文本流。
// pushPaced 分块推送并等跟得上的订阅者消化，让它落后量始终远小于环形缓冲容量。真实 PTY
// 的输出受内核缓冲节流；假 PTY 一次给全部字节时，刚被唤醒的写出循环可能还没轮到运行。
func pushPaced(t *testing.T, s *session, p *fakePty, data []byte, sub *subscriber) {
	t.Helper()
	var pushed int64
	for len(data) > 0 {
		n := min(TERMINAL_DATA_MAX_BYTES, len(data))
		p.pushText(string(data[:n]))
		data = data[n:]
		pushed += int64(n)
		waitFor(t, func() bool {
			s.mu.Lock()
			defer s.mu.Unlock()
			return sub.sent >= pushed-128*1024
		}, "跟得上的订阅者没有消化输出")
	}
}

// pushBurst 推送超过环形缓冲容量的输出：前 256 KiB 等从不确认的打开者消化到确认窗口上限，
// 其余一次给完。打开者停在 256 KiB 时，淘汰起点仍在它前面，它不会被 4001 断开。
func pushBurst(t *testing.T, f *sessionFixture, data []byte) {
	t.Helper()
	head := min(len(data), TERMINAL_CREDIT_BYTES)
	pushPaced(t, f.sess, f.pty, data[:head], f.opener)
	f.pty.pushStream(data[head:])
}

func plainStream(n int) []byte {
	var out []byte
	for i := 0; len(out) < n; i++ {
		out = append(out, []byte(fmt.Sprintf("%08d the quick brown fox jumps over the lazy dog 中文输出\r\n", i))...)
	}
	return out[:n]
}

func resizeFrame(cols, rows int) clientFrame {
	return clientFrame{typ: clientFrameResize, cols: cols, rows: rows}
}

// lockFreeWithin 在限时内拿到会话锁再放开：瞬时持锁者（别的写出循环、输入协程）不算，
// 拿不到才算被压住。
func lockFreeWithin(s *session, d time.Duration) bool {
	deadline := time.Now().Add(d)
	for {
		if s.mu.TryLock() {
			s.mu.Unlock()
			return true
		}
		if time.Now().After(deadline) {
			return false
		}
		time.Sleep(time.Millisecond)
	}
}

// recorderOf 取订阅者背后的假连接。
func recorderOf(sub *subscriber) *frameRecorder { return sub.events.(*frameRecorder) }

// accounting 读订阅者的确认记账：已推送到的流偏移、已确认的流偏移与前缀待确认量。
func (sub *subscriber) accounting() (sent, acked, pending int64) {
	sub.s.mu.Lock()
	defer sub.s.mu.Unlock()
	return sub.sent, sub.acked, int64(sub.prefixPending)
}

func (s *session) ringOffsets() (base, end int64) {
	s.mu.Lock()
	defer s.mu.Unlock()
	return s.ring.base, s.ring.end
}

func (s *session) alive() bool {
	s.mu.Lock()
	defer s.mu.Unlock()
	return !s.ending && !s.exited
}

// svcCount 经登记簿的会话数（fixture 的 reg）。
func (f *sessionFixture) svcCount() int { return f.reg.count() }

func (s *session) subscriberCount() int {
	s.mu.Lock()
	defer s.mu.Unlock()
	return len(s.subs)
}

func (s *session) sizes() (target, actual [2]int, sized bool) {
	s.mu.Lock()
	defer s.mu.Unlock()
	return s.target, s.ptySize, s.ptySized
}

func (s *session) holderIs(sub *subscriber) bool {
	s.mu.Lock()
	defer s.mu.Unlock()
	return s.inputHolder == sub
}

func (sub *subscriber) state() (sent, acked int64, closed, ownsInput bool) {
	sub.s.mu.Lock()
	defer sub.s.mu.Unlock()
	return sub.sent, sub.acked, sub.closed, sub.ownsInput
}

func lastSize(p *fakePty) [2]int {
	sizes := p.sizesSnapshot()
	if len(sizes) == 0 {
		return [2]int{}
	}
	return sizes[len(sizes)-1]
}

func waitFor(t *testing.T, cond func() bool, msg string) {
	t.Helper()
	deadline := time.Now().Add(3 * time.Second)
	for !cond() {
		if time.Now().After(deadline) {
			t.Fatal(msg)
		}
		time.Sleep(time.Millisecond)
	}
}

// ---------- 既有行为（v2 单连接语义） ----------

type panickingPtyWriter struct{ *fakePty }

func (panickingPtyWriter) Write([]byte) (int, error) { panic(terminalPanicFixture) }

func TestSessionPanicLogsAndReleasesSlot(t *testing.T) {
	for _, tc := range []struct{ name, reason, stack string }{
		{"start", "终端进程异常", "(*session).start("},
		{"write", "终端输入写入失败", "(*session).writeInput("},
	} {
		t.Run(tc.name, func(t *testing.T) {
			dir := t.TempDir()
			logger, err := applog.Open(dir)
			if err != nil {
				t.Fatal(err)
			}
			t.Cleanup(func() { _ = logger.Close() })
			p := newFakePty()
			svc := newFixtureService(func(context.Context, seam.ShellSessionSpec, seam.TerminalIdentity) (seam.PtyProcess, error) {
				if tc.name == "start" {
					panic(terminalPanicFixture)
				}
				return panickingPtyWriter{p}, nil
			}, realClock{})
			recorder := &frameRecorder{}
			sub, _, _ := svc.open(context.Background(), recorder, loginTagOf("login"), seam.TerminalTarget{Kind: "host"}, seam.TerminalHostDeps{}, nil)
			if sub == nil {
				t.Fatal("open refused")
			}
			if tc.name == "write" {
				waitReady(t, sub.s)
				sub.handleInput([]byte("fixture-terminal-input"))
			}
			waitFor(t, func() bool { return svc.count() == 0 }, "异常后终端未释放会话")
			got := recorder.closesSnapshot()
			if len(got) != 1 || got[0] != (closeRecord{1011, tc.reason}) {
				t.Fatalf("异常改变了终端关闭语义：%+v", got)
			}
			data, err := os.ReadFile(filepath.Join(dir, applog.PanelLogName))
			if err != nil || !strings.Contains(string(data), terminalPanicFixture) || !strings.Contains(string(data), tc.stack) || strings.Contains(string(data), "fixture-terminal-input") {
				t.Fatalf("终端异常诊断缺失或包含客户端输入：%q %v", data, err)
			}
		})
	}
}

func TestRawReadyInputResizeAndPing(t *testing.T) {
	f := fixture(t)
	ready, ok := f.rec.framesSnapshot()[0].(frameReady)
	if !ok || ready.Protocol != terminalProtocol || ready.Session.ID == "" || ready.Session.User != "root" ||
		ready.Session.Kind != "host" || !ready.Input || !ready.Own {
		t.Fatalf("ready: %+v", ready)
	}
	data := []byte("echo 中文\r\x03\x1b[A\n")
	f.opener.handleInput(data)
	waitFor(t, func() bool { return len(f.pty.writesSnapshot()) > 0 }, "input missing")
	if !bytes.Equal([]byte(f.pty.writesSnapshot()[0]), data) {
		t.Fatalf("input rewritten: %q", f.pty.writesSnapshot())
	}
	f.opener.handleFrame(resizeFrame(142, 42))
	waitFor(t, func() bool { return lastSize(f.pty) == [2]int{142, 42} }, "resize not applied")
	f.opener.handleFrame(clientFrame{typ: clientFramePing})
	waitFor(t, func() bool { return len(f.rec.typedFrames[framePong]()) == 1 }, "pong missing")
}

func TestRawOutputPreservesBytesAndBackpressure(t *testing.T) {
	f := fixture(t)
	payload := bytes.Repeat([]byte("\x1b[31m中文\r\x00\xff"), 20000) // 小于环形缓冲容量：不触发淘汰
	f.pty.pushStream(payload)
	// 不确认的连接停在确认窗口上限，收不到更多。
	waitFor(t, func() bool { return f.rec.size() == TERMINAL_CREDIT_BYTES }, "credit window not filled")
	time.Sleep(15 * time.Millisecond)
	if f.rec.size() != TERMINAL_CREDIT_BYTES {
		t.Fatal("credit exceeded")
	}
	if got := drain(t, f.sess, f.opener, f.rec, len(payload)); !bytes.Equal(got, payload) {
		t.Fatal("PTY output altered or truncated")
	}
	for _, n := range f.rec.chunksSnapshot() {
		if n > TERMINAL_DATA_MAX_BYTES {
			t.Fatal("oversize data frame")
		}
	}
}

func TestNaturalExitSendsTailBeforeExit(t *testing.T) {
	f := fixture(t)
	f.pty.pushText("tail without newline\x1b[0m")
	f.pty.emulateExit(7)
	waitFor(t, func() bool { return f.reg.count() == 0 }, "natural exit slot not released")
	got := drain(t, f.sess, f.opener, f.rec, len("tail without newline\x1b[0m"))
	frames := f.rec.framesSnapshot()
	if string(got) != "tail without newline\x1b[0m" {
		t.Fatalf("tail: %q", got)
	}
	last, ok := frames[len(frames)-1].(frameExit)
	if !ok || last.ExitCode != 7 {
		t.Fatalf("exit: %+v", frames)
	}
	waitFor(t, func() bool {
		closes := f.rec.closesSnapshot()
		return len(closes) == 1 && closes[0] == (closeRecord{1000, ""})
	}, "exit close missing")
}

func TestSessionLimitAndRelease(t *testing.T) {
	reg := newFixtureService(func(context.Context, seam.ShellSessionSpec, seam.TerminalIdentity) (seam.PtyProcess, error) {
		return newFakePty(), nil
	}, realClock{})
	tag := loginTagOf("login")
	var opened []*session
	for i := 0; i < 5; i++ {
		sub, _, _ := reg.open(context.Background(), &frameRecorder{}, tag, seam.TerminalTarget{Kind: "host"}, seam.TerminalHostDeps{}, nil)
		if sub == nil {
			t.Fatal("early refusal")
		}
		opened = append(opened, sub.s)
	}
	if _, code, _ := reg.open(context.Background(), &frameRecorder{}, tag, seam.TerminalTarget{Kind: "host"}, seam.TerminalHostDeps{}, nil); code != 1008 {
		t.Fatal("sixth session allowed")
	}
	opened[0].end(4004, TERMINAL_ENDED_REASON)
	waitFor(t, func() bool { return reg.count() == 4 }, "released slot not counted")
	if sub, _, _ := reg.open(context.Background(), &frameRecorder{}, tag, seam.TerminalTarget{Kind: "host"}, seam.TerminalHostDeps{}, nil); sub == nil {
		t.Fatal("released slot not reusable")
	}
	for _, sess := range opened {
		sess.end(4004, TERMINAL_ENDED_REASON)
	}
	waitFor(t, func() bool { return reg.count() == 1 }, "cleanup counted")
}

func TestLateSpawnAfterCloseIsKilled(t *testing.T) {
	gate := make(chan struct{})
	entered := make(chan struct{})
	p := newFakePty()
	svc := newFixtureService(func(context.Context, seam.ShellSessionSpec, seam.TerminalIdentity) (seam.PtyProcess, error) {
		close(entered)
		<-gate
		return p, nil
	}, realClock{})
	sub, _, _ := svc.open(context.Background(), &frameRecorder{}, loginTagOf("login"), seam.TerminalTarget{Kind: "host"}, seam.TerminalHostDeps{}, nil)
	<-entered
	svc.Kill(sub.s.id)
	close(gate)
	waitFor(t, func() bool { return p.killCountValue() == 1 }, "late process leaked")
}

func TestSpawnFailureReleasesSlot(t *testing.T) {
	r := &frameRecorder{}
	svc := newFixtureService(func(context.Context, seam.ShellSessionSpec, seam.TerminalIdentity) (seam.PtyProcess, error) {
		return nil, errors.New("private spawn detail")
	}, realClock{})
	svc.open(context.Background(), r, loginTagOf("login"), seam.TerminalTarget{Kind: "host"}, seam.TerminalHostDeps{}, nil)
	waitFor(t, func() bool { return svc.count() == 0 }, "failed spawn held slot")
	closes := r.closesSnapshot()
	if len(closes) != 1 || closes[0].reason != "终端进程启动失败" {
		t.Fatalf("private error leaked: %+v", closes)
	}
}

type pendingPty struct {
	*fakePty
	entered chan struct{}
	ready   chan error
}

func (p *pendingPty) WaitReady(ctx context.Context) error {
	close(p.entered)
	select {
	case err := <-p.ready:
		return err
	case <-ctx.Done():
		return ctx.Err()
	}
}

func TestReadyWaitsForActualProcessHandshake(t *testing.T) {
	p := &pendingPty{newFakePty(), make(chan struct{}), make(chan error, 1)}
	r := &frameRecorder{}
	svc := newFixtureService(func(context.Context, seam.ShellSessionSpec, seam.TerminalIdentity) (seam.PtyProcess, error) {
		return p, nil
	}, realClock{})
	sub, _, _ := svc.open(context.Background(), r, loginTagOf("login"), seam.TerminalTarget{Kind: "host"}, seam.TerminalHostDeps{}, nil)
	sess := sub.s
	t.Cleanup(func() { sess.end(4004, TERMINAL_ENDED_REASON) })
	<-p.entered
	if len(r.framesSnapshot()) != 0 {
		t.Fatal("ready before actual process handshake")
	}
	p.ready <- errors.New("private setup details")
	waitFor(t, func() bool { return svc.count() == 0 }, "failed handshake leaked process")
	if len(r.framesSnapshot()) != 0 || len(r.closesSnapshot()) != 1 || r.closesSnapshot()[0].code != 1011 {
		t.Fatalf("bad handshake projected as ready: %+v %+v", r.framesSnapshot(), r.closesSnapshot())
	}
	waitFor(t, func() bool { return p.killCountValue() == 1 }, "failed handshake was not cleaned")
	_ = sess
}

func TestIdleTimeoutRetired(t *testing.T) {
	f := fixture(t)
	for i := 0; i < 4; i++ {
		f.clk.advance(12 * time.Hour)
	}
	f.opener.handleFrame(clientFrame{typ: clientFramePing})
	time.Sleep(15 * time.Millisecond)
	if closes := f.rec.closesSnapshot(); len(closes) != 0 {
		t.Fatalf("空闲不再关闭连接：%+v", closes)
	}
	if f.pty.killCountValue() != 0 || !f.sess.alive() {
		t.Fatal("空闲不再结束会话")
	}
}

// ---------- 泵与重放 ----------

func TestPumpReadsWithoutSubscribers(t *testing.T) {
	f := fixture(t)
	s, p := f.sess, f.pty
	// 打开者离开而会话保留（11.3 的常规路径，这里直接走内部注销）。
	s.unsubscribe(f.opener)
	stream := ringStream(3*TERMINAL_REPLAY_BYTES/2+123, 5) // 远超旧的 256 KiB 窗口
	total := len(stream)
	p.pushStream(stream)
	waitFor(t, func() bool { _, end := s.ringOffsets(); return end == int64(total) }, "泵没有读完全部输出")
	base, end := s.ringOffsets()
	retained := end - base
	if retained > TERMINAL_REPLAY_BYTES || retained <= TERMINAL_REPLAY_BYTES-TERMINAL_REPLAY_BLOCK_BYTES {
		t.Fatalf("缓冲保留量 %d 不在 (%d, %d] 内", retained, TERMINAL_REPLAY_BYTES-TERMINAL_REPLAY_BLOCK_BYTES, TERMINAL_REPLAY_BYTES)
	}
	if !s.alive() || p.killCountValue() != 0 {
		t.Fatal("无人接管时会话被结束")
	}
	// 新连接从 base 接管，收到的正是原流的最后一段。
	_, rec, frame := attachFast(t, s, 0, f.tag)
	if frame.From != base || !frame.Truncated {
		t.Fatalf("接管起点 %+v", frame)
	}
	waitFor(t, func() bool { return rec.size() >= frame.PrefixBytes+int(end-base) }, "接管者没有收满保留段")
	got := rec.dataSnapshot()
	if !bytes.Equal(got[frame.PrefixBytes:], stream[base:]) {
		t.Fatal("接管者收到的字节与原流不符")
	}
}

func TestNoPrefixMessageWhenPrefixBytesIsZero(t *testing.T) {
	t.Run("续传：请求的偏移仍在保留范围内，不发前缀", func(t *testing.T) {
		f := fixture(t)
		s := f.sess
		stream := append([]byte("\x1b[?1049h\x1b[31m"), plainStream(600*1024)...)
		pushBurst(t, f, stream)
		waitFor(t, func() bool { _, end := s.ringOffsets(); return end == int64(len(stream)) }, "泵没有读完")
		base, end := s.ringOffsets()
		if base == 0 {
			t.Fatal("样本应已淘汰")
		}
		offset := base + 1000
		rec := &frameRecorder{}
		sub, frame := attachSub(t, s, rec, offset, f.tag)
		if frame.PrefixBytes != 0 || frame.From != offset || frame.End != end || !frame.Truncated {
			t.Fatalf("续传的接管帧不符： %+v", frame)
		}
		got := drain(t, s, sub, rec, int(end-offset))
		if !bytes.Equal(got, stream[offset:]) {
			t.Fatal("续传字节与原流不符")
		}
		chunks := rec.chunksSnapshot()
		if len(chunks) == 0 || chunks[0] != min(TERMINAL_DATA_MAX_BYTES, int(end-offset)) {
			t.Fatalf("续传时第一个二进制消息不是流数据：%v", chunks)
		}
	})
	t.Run("全量重放：被淘汰的字节里没有可恢复序列时不发前缀", func(t *testing.T) {
		f := fixture(t)
		s := f.sess
		stream := plainStream(600 * 1024)
		pushBurst(t, f, stream)
		waitFor(t, func() bool { _, end := s.ringOffsets(); return end == int64(len(stream)) }, "泵没有读完")
		base, end := s.ringOffsets()
		if base == 0 {
			t.Fatal("样本应已淘汰")
		}
		rec := &frameRecorder{}
		sub, frame := attachSub(t, s, rec, 0, f.tag)
		if frame.PrefixBytes != 0 || frame.From != base || frame.End != end || !frame.Truncated {
			t.Fatalf("全量重放的接管帧不符：%+v", frame)
		}
		got := drain(t, s, sub, rec, int(end-base))
		if !bytes.Equal(got, stream[base:]) {
			t.Fatal("重放字节与原流不符")
		}
		chunks := rec.chunksSnapshot()
		if len(chunks) == 0 || chunks[0] != min(TERMINAL_DATA_MAX_BYTES, int(end-base)) {
			t.Fatalf("prefixBytes 为 0 时第一个二进制消息应是流数据：%v", chunks)
		}
	})
	t.Run("对照：有可恢复模式时前缀消息的长度等于 prefixBytes", func(t *testing.T) {
		f := fixture(t)
		s := f.sess
		stream := append([]byte("\x1b[?1049h\x1b[31m"), plainStream(600*1024)...)
		pushBurst(t, f, stream)
		waitFor(t, func() bool { _, end := s.ringOffsets(); return end == int64(len(stream)) }, "泵没有读完")
		base, end := s.ringOffsets()
		rec := &frameRecorder{}
		sub, frame := attachSub(t, s, rec, 0, f.tag)
		if frame.PrefixBytes <= 0 || frame.From != base {
			t.Fatalf("应带前缀的全量重放：%+v", frame)
		}
		got := drain(t, s, sub, rec, frame.PrefixBytes+int(end-base))
		chunks := rec.chunksSnapshot()
		if chunks[0] != frame.PrefixBytes {
			t.Fatalf("前缀消息长度 %d 不等于 prefixBytes %d", chunks[0], frame.PrefixBytes)
		}
		if prefix := got[:frame.PrefixBytes]; !trackerWhitelist.MatchString(string(prefix)) {
			t.Fatalf("前缀不合白名单：%q", prefix)
		}
		if !bytes.Equal(got[frame.PrefixBytes:], stream[base:]) {
			t.Fatal("前缀之后的流字节与原流不符")
		}
		// 全部确认之后没有残留的未确认量：前缀字节全部冲抵完毕，流字节确认到末端。
		ackRest(t, sub)
		if sent, acked, pending := sub.accounting(); sent != acked || pending != 0 || sent != int64(len(stream)) {
			t.Fatalf("确认记账不符：sent=%d acked=%d 前缀待确认=%d", sent, acked, pending)
		}
	})
	t.Run("前缀字节计入未确认量，确认先冲抵前缀再冲抵流字节", func(t *testing.T) {
		f := fixture(t)
		s := f.sess
		stream := append([]byte("\x1b[?1049h\x1b[31m"), plainStream(600*1024)...)
		pushBurst(t, f, stream)
		waitFor(t, func() bool { _, end := s.ringOffsets(); return end == int64(len(stream)) }, "泵没有读完")
		rec := &frameRecorder{}
		sub, frame := attachSub(t, s, rec, 0, f.tag)
		waitFor(t, func() bool { return rec.size() > frame.PrefixBytes }, "前缀之后没有流数据")
		if _, _, pending := sub.accounting(); pending != int64(frame.PrefixBytes) {
			t.Fatalf("前缀待确认量 %d，应为 %d", pending, frame.PrefixBytes)
		}
		_, ackedBefore, _ := sub.accounting()
		sub.handleFrame(clientFrame{typ: clientFrameAck, bytes: frame.PrefixBytes})
		if sent, acked, pending := sub.accounting(); pending != 0 || acked != ackedBefore || sent <= acked {
			t.Fatalf("确认前缀后记账：sent=%d acked=%d 前缀待确认=%d", sent, acked, pending)
		}
	})
}

func TestReplayBytesAreIdentical(t *testing.T) {
	t.Run("未淘汰：接管者收到的流与原输出逐字节相同", func(t *testing.T) {
		f := fixture(t)
		s, p := f.sess, f.pty
		stream := ringStream(200*1024+7, 11)
		p.pushStream(stream)
		waitFor(t, func() bool { _, end := s.ringOffsets(); return end == int64(len(stream)) }, "泵没有读完")
		rec := &frameRecorder{}
		sub, frame := attachSub(t, s, rec, 0, f.tag)
		if frame.From != 0 || frame.Truncated || frame.PrefixBytes != 0 {
			t.Fatalf("接管帧：%+v", frame)
		}
		got := drain(t, s, sub, rec, len(stream))
		if !bytes.Equal(got, stream) {
			t.Fatal("重放字节与原始输出不一致")
		}
		for _, n := range rec.chunksSnapshot() {
			if n > TERMINAL_DATA_MAX_BYTES || n == 0 {
				t.Fatalf("重放消息长度 %d", n)
			}
		}
	})
	t.Run("已淘汰：前缀之外的流字节与原流从 base 起逐字节相同", func(t *testing.T) {
		f := fixture(t)
		s := f.sess
		// 被淘汰的开头是可恢复的模式，其后是不含 ESC 的文本：前缀确定非空。
		stream := append([]byte("\x1b[?2004h\x1b[?1h\x1b[1m"), plainStream(700*1024+9)...)
		pushBurst(t, f, stream)
		waitFor(t, func() bool { _, end := s.ringOffsets(); return end == int64(len(stream)) }, "泵没有读完")
		base, end := s.ringOffsets()
		rec := &frameRecorder{}
		sub, frame := attachSub(t, s, rec, 0, f.tag)
		if frame.PrefixBytes <= 0 || frame.From != base {
			t.Fatalf("接管帧：%+v", frame)
		}
		got := drain(t, s, sub, rec, frame.PrefixBytes+int(end-base))
		if !bytes.Equal(got[frame.PrefixBytes:], stream[base:]) {
			t.Fatal("重放字节与原始输出不一致")
		}
	})
}

func TestReplayDeltaFromOffset(t *testing.T) {
	f := fixture(t)
	s, p := f.sess, f.pty
	stream := plainStream(300 * 1024)
	p.pushStream(stream)
	waitFor(t, func() bool { _, end := s.ringOffsets(); return end == int64(len(stream)) }, "泵没有读完")
	// 第一条连接从不确认：恰好停在确认窗口上限，这就是它本地的已提交末端。
	first := &frameRecorder{}
	subA, _ := attachSub(t, s, first, 0, f.tag)
	waitFor(t, func() bool { return first.size() == TERMINAL_CREDIT_BYTES }, "第一条连接没有到达窗口上限")
	s.mu.Lock()
	offset := subA.sent
	s.mu.Unlock()
	if offset != TERMINAL_CREDIT_BYTES {
		t.Fatalf("续传偏移 %d", offset)
	}
	s.unsubscribe(subA)
	_, second, frame := attachFast(t, s, offset, f.tag)
	if frame.From != offset || frame.End != int64(len(stream)) || frame.Truncated || frame.PrefixBytes != 0 {
		t.Fatalf("续传的接管帧：%+v", frame)
	}
	waitFor(t, func() bool { return second.size() == len(stream)-int(offset) }, "续传没有补齐差量")
	if got := second.dataSnapshot(); !bytes.Equal(got, stream[offset:]) {
		t.Fatal("续传补发的不是差量")
	}
	if chunks := second.chunksSnapshot(); chunks[0] != min(TERMINAL_DATA_MAX_BYTES, len(stream)-int(offset)) {
		t.Fatalf("续传的第一个消息不是从请求的偏移起的流数据：%v", chunks)
	}
}

// ---------- 确认窗口与慢订阅者 ----------

func TestSlowSubscriberDroppedWithoutStallingPump(t *testing.T) {
	t.Run("未确认量停在上限满 30 秒即断开，泵不停", func(t *testing.T) {
		f := fixture(t)
		s, p, clk := f.sess, f.pty, f.clk
		slow := &frameRecorder{}
		subSlow, _ := attachSub(t, s, slow, 0, f.tag)
		_, fast, _ := attachFast(t, s, 0, f.tag)
		stream := plainStream(300 * 1024) // 小于环形缓冲容量：不淘汰，只考验确认窗口
		p.pushStream(stream)
		// 泵全部读走，不等任何确认。
		waitFor(t, func() bool { _, end := s.ringOffsets(); return end == int64(len(stream)) }, "泵被慢订阅者拖住")
		// 慢订阅者恰好停在确认窗口上限，此后收不到更多。
		waitFor(t, func() bool { return slow.size() == TERMINAL_CREDIT_BYTES }, "慢订阅者没有到达窗口上限")
		time.Sleep(15 * time.Millisecond)
		if slow.size() != TERMINAL_CREDIT_BYTES {
			t.Fatalf("慢订阅者越过了确认窗口：%d", slow.size())
		}
		// 快订阅者照常收满。
		waitFor(t, func() bool { return fast.size() == len(stream) }, "快订阅者没有收满")
		if got := fast.dataSnapshot(); !bytes.Equal(got, stream) {
			t.Fatal("快订阅者收到的字节不完整")
		}
		clk.advance(TERMINAL_STALL_TIMEOUT - time.Second)
		time.Sleep(15 * time.Millisecond)
		if closes := slow.closesSnapshot(); len(closes) != 0 {
			t.Fatalf("未满 30 秒就断开：%+v", closes)
		}
		clk.advance(time.Second)
		waitFor(t, func() bool {
			closes := slow.closesSnapshot()
			return len(closes) == 1 && closes[0] == (closeRecord{4001, "终端输出未能及时送达，连接已断开"})
		}, "停滞 30 秒后没有被 4001 断开")
		waitDone(t, subSlow)
		if s.has(subSlow) || !s.alive() || p.killCountValue() != 0 || len(fast.closesSnapshot()) != 0 {
			t.Fatal("断开慢订阅者影响了会话或其他连接")
		}
		// 之后只有快订阅者继续收到输出。
		more := plainStream(4096)
		p.pushStream(more)
		waitFor(t, func() bool { return fast.size() == len(stream)+len(more) }, "断开慢订阅者之后快订阅者没有继续收到输出")
		if slow.size() != TERMINAL_CREDIT_BYTES {
			t.Fatal("被断开的连接仍收到数据")
		}
	})
	t.Run("确认让未确认量低于上限即撤销停滞计时，再次停满时重新计 30 秒", func(t *testing.T) {
		f := fixture(t)
		s, p, clk := f.sess, f.pty, f.clk
		late := &frameRecorder{}
		subLate, _ := attachSub(t, s, late, 0, f.tag)
		first := plainStream(300 * 1024)
		p.pushStream(first)
		waitFor(t, func() bool { return late.size() == TERMINAL_CREDIT_BYTES }, "订阅者没有停在窗口上限")
		clk.advance(10 * time.Second)
		// 一笔确认让它低于上限：停滞计时撤销；随后再有输出把它重新推到上限，重新计 30 秒。
		subLate.handleFrame(clientFrame{typ: clientFrameAck, bytes: 100 * 1024})
		waitFor(t, func() bool { return late.size() == len(first) }, "确认后没有继续收到输出")
		if sent, acked, _ := subLate.accounting(); sent-acked >= TERMINAL_CREDIT_BYTES {
			t.Fatalf("确认后未确认量仍在上限：%d", sent-acked)
		}
		p.pushText(string(plainStream(200 * 1024)))
		waitFor(t, func() bool {
			sent, acked, _ := subLate.accounting()
			return sent-acked == TERMINAL_CREDIT_BYTES
		}, "订阅者没有再次停到窗口上限")
		if closes := late.closesSnapshot(); len(closes) != 0 {
			t.Fatalf("停滞未满 30 秒就被断开：%+v", closes)
		}
		clk.advance(TERMINAL_STALL_TIMEOUT - time.Second)
		time.Sleep(15 * time.Millisecond)
		if closes := late.closesSnapshot(); len(closes) != 0 {
			t.Fatalf("重新停满未满 30 秒就被断开：%+v", closes)
		}
		clk.advance(time.Second)
		waitFor(t, func() bool {
			closes := late.closesSnapshot()
			return len(closes) == 1 && closes[0].code == 4001
		}, "重新停满 30 秒后没有被 4001 断开")
		waitDone(t, subLate)
	})
	t.Run("计时到点与确认同时到达：以到点之后的未确认量为准", func(t *testing.T) {
		f := fixture(t)
		s, p, clk := f.sess, f.pty, f.clk
		rec := &frameRecorder{}
		sub, _ := attachSub(t, s, rec, 0, f.tag)
		p.pushStream(plainStream(300 * 1024))
		waitFor(t, func() bool { return rec.size() == TERMINAL_CREDIT_BYTES }, "订阅者没有停在窗口上限")
		// 让到点的回调排在会话锁上，确认先于它被处理：这里在持锁状态下按 ack 路径的记账推进
		// acked 并撤销计时，再放行回调。
		s.mu.Lock()
		clk.advance(TERMINAL_STALL_TIMEOUT)
		sub.acked += 100 * 1024
		s.disarmStallLocked(sub)
		s.mu.Unlock()
		time.Sleep(20 * time.Millisecond)
		if closes := rec.closesSnapshot(); len(closes) != 0 {
			t.Fatalf("确认已经到达仍被断开：%+v", closes)
		}
		if !s.has(sub) {
			t.Fatal("订阅者被注销")
		}
	})
}

func TestEvictedSubscriberDropped(t *testing.T) {
	f := fixture(t)
	s, p := f.sess, f.pty
	slow := &frameRecorder{}
	subSlow, _ := attachSub(t, s, slow, 0, f.tag)
	fastSub, fast, _ := attachFast(t, s, 0, f.tag)
	stream := plainStream(1024 * 1024)
	pushPaced(t, s, p, stream, fastSub)
	// 慢订阅者的游标被淘汰后立即断开，不等停滞计时。
	waitFor(t, func() bool {
		closes := slow.closesSnapshot()
		return len(closes) == 1 && closes[0].code == 4001
	}, "被淘汰的订阅者没有被断开")
	if closes := slow.closesSnapshot(); closes[0].reason != "终端输出未能及时送达，连接已断开" {
		t.Fatalf("关闭原因：%+v", closes)
	}
	waitFor(t, func() bool { return fast.size() == len(stream) }, "快订阅者没有收满")
	if got := fast.dataSnapshot(); !bytes.Equal(got, stream) {
		t.Fatal("快订阅者收到的字节不完整")
	}
	if s.has(subSlow) || !s.alive() || len(fast.closesSnapshot()) != 0 {
		t.Fatal("断开被淘汰的订阅者影响了会话或其他连接")
	}
}

func TestInvalidAckClosesOnlyThatSubscriber(t *testing.T) {
	f := fixture(t)
	s, p := f.sess, f.pty
	bad := &frameRecorder{}
	subBad, _ := attachSub(t, s, bad, 0, f.tag)
	good := &frameRecorder{}
	subGood, _ := attachSub(t, s, good, 0, f.tag)
	subBad.handleFrame(clientFrame{typ: clientFrameAck, bytes: 1}) // 没有未确认量
	waitFor(t, func() bool {
		closes := bad.closesSnapshot()
		return len(closes) == 1 && closes[0] == (closeRecord{1008, "终端输出确认无效"})
	}, "无效确认没有以 1008 关闭本连接")
	waitDone(t, subBad)
	if s.has(subBad) || !s.alive() || p.killCountValue() != 0 || len(good.closesSnapshot()) != 0 || !s.has(subGood) {
		t.Fatal("无效确认影响了会话或其他连接")
	}
	// 关闭之前已经排给它的帧（如另一条连接接入的 peers）可以写完；关闭之后不再有任何帧或数据。
	framesAtClose := len(bad.framesSnapshot())
	p.pushText("hello")
	waitFor(t, func() bool { return good.size() == 5 }, "其他连接的输出受影响")
	// 确认量恰好等于未确认量是合法的。
	subGood.handleFrame(clientFrame{typ: clientFrameAck, bytes: 5})
	if _, acked, _ := subGood.accounting(); acked != 5 {
		t.Fatalf("合法确认没有推进 acked：%d", acked)
	}
	time.Sleep(10 * time.Millisecond)
	if closes := good.closesSnapshot(); len(closes) != 0 {
		t.Fatalf("合法确认被拒：%+v", closes)
	}
	if bad.size() != 0 || len(bad.framesSnapshot()) != framesAtClose {
		t.Fatal("被关闭的连接仍收到数据或帧")
	}
	// 其他协议违规同样只关违规连接。
	rogue := &frameRecorder{}
	subRogue, _ := attachSub(t, s, rogue, 0, f.tag)
	subRogue.handleFrame(clientFrame{typ: "bogus"})
	waitFor(t, func() bool {
		closes := rogue.closesSnapshot()
		return len(closes) == 1 && closes[0] == (closeRecord{1008, "终端消息类型不允许"})
	}, "未知帧类型没有只关违规连接")
	// 已关闭连接之后到达的帧一律忽略，不再产生关闭。
	subRogue.handleFrame(clientFrame{typ: clientFrameAck, bytes: 1})
	subRogue.handleInput([]byte("late"))
	time.Sleep(10 * time.Millisecond)
	if closes := rogue.closesSnapshot(); len(closes) != 1 {
		t.Fatalf("已关闭的连接又被关闭：%+v", closes)
	}
	subGood.handleInput(make([]byte, TERMINAL_INPUT_MAX_BYTES+1))
	waitFor(t, func() bool {
		closes := good.closesSnapshot()
		return len(closes) == 1 && closes[0] == (closeRecord{1008, "终端输入过大"})
	}, "过大的输入没有只关违规连接")
	if !s.alive() || p.killCountValue() != 0 || len(f.rec.closesSnapshot()) != 0 {
		t.Fatal("协议违规结束了会话或波及打开者")
	}
}

func TestSubscriberAttachLimit(t *testing.T) {
	f := fixture(t)
	s := f.sess
	if s.subscriberCount() != 1 || TERMINAL_MAX_ATTACHED != 8 {
		t.Fatalf("初始订阅者 %d，上限 %d", s.subscriberCount(), TERMINAL_MAX_ATTACHED)
	}
	var subs []*subscriber
	for len(subs) < TERMINAL_MAX_ATTACHED-1 {
		sub, _ := attachSub(t, s, &frameRecorder{}, 0, f.tag)
		subs = append(subs, sub)
	}
	extra := &frameRecorder{}
	sub, _, code, reason := s.attach(extra, attachOptions{tag: f.tag})
	if sub != nil || code != 1008 || reason != "同时接管的连接数已达上限（8）" {
		t.Fatalf("超额接管未被拒：%v %d %q", sub, code, reason)
	}
	if s.subscriberCount() != TERMINAL_MAX_ATTACHED || len(extra.framesSnapshot()) != 0 {
		t.Fatal("超额接管留下了登记")
	}
	if closes := extra.closesSnapshot(); len(closes) != 1 || closes[0] != (closeRecord{1008, "同时接管的连接数已达上限（8）"}) {
		t.Fatalf("超额接管的关闭：%+v", closes)
	}
	// 不做「挤掉最旧连接」：既有连接都不受影响。
	for _, sub := range subs {
		if _, _, closed, _ := sub.state(); closed {
			t.Fatal("超额接管挤掉了既有连接")
		}
	}
	// 有连接离开后名额可复用。
	s.unsubscribe(subs[0])
	attachSub(t, s, &frameRecorder{}, 0, f.tag)
}

func TestSubscriberWriterExitsOnDetach(t *testing.T) {
	f := fixture(t)
	s := f.sess
	rec := &frameRecorder{}
	sub, _ := attachSub(t, s, rec, 0, f.tag)
	time.Sleep(10 * time.Millisecond) // 安静会话：写出循环阻塞在条件变量上
	s.unsubscribe(sub)
	waitDone(t, sub)
	// 会话结束：全部写出循环退出。
	rec2 := &frameRecorder{}
	sub2, _ := attachSub(t, s, rec2, 0, f.tag)
	s.end(4004, "终端会话已结束")
	waitDone(t, sub2)
	waitDone(t, f.opener)
	// 进程自然退出同理。
	g := fixture(t)
	rec3 := &frameRecorder{}
	sub3, _ := attachSub(t, g.sess, rec3, 0, g.tag)
	g.pty.pushText("x")
	g.pty.emulateExit(0)
	waitDone(t, sub3)
	waitDone(t, g.opener)
	// 停滞计时已武装的订阅者离开：计时随之撤销，不留定时器协程。
	h := fixture(t)
	rec4 := &frameRecorder{}
	sub4, _ := attachSub(t, h.sess, rec4, 0, h.tag)
	h.pty.pushStream(plainStream(300 * 1024))
	waitFor(t, func() bool { return rec4.size() == TERMINAL_CREDIT_BYTES }, "订阅者没有停在窗口上限")
	if !stallArmed(sub4) {
		t.Fatal("未确认量停在上限时没有武装停滞计时")
	}
	h.sess.unsubscribe(sub4)
	if stallArmed(sub4) {
		t.Fatal("订阅者离开后停滞计时没有撤销")
	}
	waitDone(t, sub4)
}

// stallArmed 读订阅者的停滞计时是否在武装中。
func stallArmed(sub *subscriber) bool {
	sub.s.mu.Lock()
	defer sub.s.mu.Unlock()
	return sub.stall != nil
}

func TestAttachedFramePrecedesReplayData(t *testing.T) {
	t.Run("attached 先于重放数据，前缀紧跟 attached", func(t *testing.T) {
		f := fixture(t)
		s := f.sess
		stream := append([]byte("\x1b[?1049h\x1b[31m"), plainStream(600*1024)...)
		pushBurst(t, f, stream)
		waitFor(t, func() bool { _, end := s.ringOffsets(); return end == int64(len(stream)) }, "泵没有读完")
		base, end := s.ringOffsets()
		rec := &frameRecorder{}
		sub, frame := attachSub(t, s, rec, 0, f.tag)
		drain(t, s, sub, rec, frame.PrefixBytes+int(end-base))
		if order := rec.orderSnapshot(); order[0] != "T" || order[1] != "B" || len(order) < 3 {
			t.Fatalf("帧序：%v", order)
		}
		if first, ok := rec.framesSnapshot()[0].(frameAttached); !ok || first != *frame {
			t.Fatalf("第一个服务端帧不是 attached：%+v", first)
		}
	})
	t.Run("attached 写出期间进程退出：先 attached，再尾部与 exit", func(t *testing.T) {
		f := fixture(t)
		s, p := f.sess, f.pty
		s.unsubscribe(f.opener) // 只留这一个接管者：打开者自己收齐尾部退出时会产生输入权移交帧
		replayed, tail := "before attach", "tail after attach\x1b[0m"
		p.pushText(replayed)
		waitFor(t, func() bool { _, end := s.ringOffsets(); return end == int64(len(replayed)) }, "重放内容未进入缓冲")
		rec := &frameRecorder{}
		entered, release := rec.blockedText()
		attached := make(chan *subscriber, 1)
		go func() {
			sub, _, _, _ := s.attach(rec, attachOptions{tag: f.tag})
			attached <- sub
		}()
		<-entered // attached 已开始写出但尚未送达
		p.pushText(tail)
		p.emulateExit(3)
		time.Sleep(15 * time.Millisecond)
		if rec.size() != 0 {
			t.Fatal("attached 送达之前写出了二进制")
		}
		release()
		sub := <-attached
		if sub == nil {
			t.Fatal("接管失败")
		}
		got := drain(t, s, sub, rec, len(replayed)+len(tail))
		waitFor(t, func() bool {
			frames := rec.framesSnapshot()
			_, ok := frames[len(frames)-1].(frameExit)
			return ok
		}, "exit 帧没有到达")
		frames := rec.framesSnapshot()
		if _, isAttached := frames[0].(frameAttached); !isAttached {
			t.Fatalf("第一个服务端帧不是 attached：%+v", frames[0])
		}
		if exit, ok := frames[len(frames)-1].(frameExit); !ok || exit.ExitCode != 3 {
			t.Fatalf("exit 帧：%+v", frames)
		}
		if order := rec.orderSnapshot(); strings.Join(order, "") != "TBBT" || string(got) != replayed+tail {
			t.Fatalf("帧序 %v 尾部 %q 帧 %+v", order, got, frames)
		}
		waitFor(t, func() bool {
			closes := rec.closesSnapshot()
			return len(closes) == 1 && closes[0] == (closeRecord{1000, ""})
		}, "exit 之后没有以 1000 关闭")
		waitDone(t, sub)
	})
}

// ---------- 写出失败与控制帧 ----------

func TestAnyWriteFailureDetachesOnlyThatSubscriber(t *testing.T) {
	// evicted 准备一条已淘汰且带可恢复模式的会话：从 0 接管需要写前缀。
	evicted := func(t *testing.T) *sessionFixture {
		f := fixture(t)
		stream := append([]byte("\x1b[?1049h\x1b[31m"), plainStream(600*1024)...)
		pushBurst(t, f, stream)
		waitFor(t, func() bool { _, end := f.sess.ringOffsets(); return end == int64(len(stream)) }, "泵没有读完")
		return f
	}
	cases := []struct {
		name       string
		prepare    func(t *testing.T) (*sessionFixture, *frameRecorder, *subscriber)
		trigger    func(f *sessionFixture, bad *frameRecorder)
		registered bool // 失败发生在已登记订阅者的写出循环里；否则失败在前导，不登记
	}{
		{"二进制数据", func(t *testing.T) (*sessionFixture, *frameRecorder, *subscriber) {
			f := fixture(t)
			bad := &frameRecorder{}
			subBad, _ := attachSub(t, f.sess, bad, 0, f.tag)
			bad.failData.Store(true)
			return f, bad, subBad
		}, func(f *sessionFixture, bad *frameRecorder) { f.pty.pushText("hello") }, true},
		{"重放前缀", func(t *testing.T) (*sessionFixture, *frameRecorder, *subscriber) {
			f := evicted(t)
			bad := &frameRecorder{}
			bad.failData.Store(true)
			return f, bad, nil
		}, func(f *sessionFixture, bad *frameRecorder) {
			if sub, _, code, reason := f.sess.attach(bad, attachOptions{tag: f.tag}); sub != nil || code != 1011 || reason != "终端连接中断" {
				t.Errorf("前缀写失败的接管：%v %d %q", sub, code, reason)
			}
		}, false},
		{"attached 帧", func(t *testing.T) (*sessionFixture, *frameRecorder, *subscriber) {
			f := evicted(t)
			bad := &frameRecorder{}
			bad.failText.Store(true)
			return f, bad, nil
		}, func(f *sessionFixture, bad *frameRecorder) {
			if sub, _, code, reason := f.sess.attach(bad, attachOptions{tag: f.tag}); sub != nil || code != 1011 || reason != "终端连接中断" {
				t.Errorf("attached 写失败的接管：%v %d %q", sub, code, reason)
			}
		}, false},
	}
	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			f, bad, subBad := tc.prepare(t)
			before := f.sess.subscriberCount()
			tc.trigger(f, bad)
			waitFor(t, func() bool {
				closes := bad.closesSnapshot()
				return len(closes) == 1 && closes[0] == (closeRecord{1011, "终端连接中断"})
			}, "写出失败没有以 1011 关闭本连接")
			want := before
			if tc.registered {
				waitDone(t, subBad)
				want--
			}
			if f.sess.subscriberCount() != want || !f.sess.alive() || f.pty.killCountValue() != 0 {
				t.Fatalf("写出失败结束了会话或波及其他连接：订阅者 %d（应为 %d）存活 %v kill=%d", f.sess.subscriberCount(), want, f.sess.alive(), f.pty.killCountValue())
			}
			if closes := f.rec.closesSnapshot(); len(closes) != 0 {
				t.Fatalf("打开者的连接被关闭：%+v", closes)
			}
			// 打开者照常收到之后的输出（把缓冲里的内容一并收齐）；失败的连接不再收到任何数据。
			after := plainStream(100)
			_, ringBefore := f.sess.ringOffsets()
			f.pty.pushText(string(after))
			waitFor(t, func() bool { _, end := f.sess.ringOffsets(); return end == ringBefore+int64(len(after)) }, "泵没有读到后续输出")
			_, end := f.sess.ringOffsets()
			if got := drain(t, f.sess, f.opener, f.rec, int(end)); !bytes.HasSuffix(got, after) {
				t.Fatal("其他连接没有继续收到输出")
			}
			if bad.size() != 0 {
				t.Fatal("失败的连接仍收到数据")
			}
		})
	}
}

func TestControlFrameWriteFailureDetachesOnlyThatSubscriber(t *testing.T) {
	// arm 让这条连接此后的文本写出失败。
	cases := []struct {
		name      string
		trigger   func(t *testing.T, f *sessionFixture, subBad *subscriber, arm func())
		remaining int // 失败之后剩余的订阅者数相对失败前的变化
	}{
		{"pong", func(t *testing.T, f *sessionFixture, subBad *subscriber, arm func()) {
			arm()
			subBad.handleFrame(clientFrame{typ: clientFramePing})
		}, -1},
		{"peers", func(t *testing.T, f *sessionFixture, subBad *subscriber, arm func()) {
			arm()
			attachSub(t, f.sess, &frameRecorder{}, 0, f.tag)
		}, 0},
		{"resized", func(t *testing.T, f *sessionFixture, subBad *subscriber, arm func()) {
			arm()
			f.opener.handleFrame(resizeFrame(120, 40))
		}, -1},
		{"control", func(t *testing.T, f *sessionFixture, subBad *subscriber, arm func()) {
			subBad.handleFrame(clientFrame{typ: clientFrameClaim}) // bad 先成为输入连接
			if !f.sess.holderIs(subBad) {
				t.Fatal("claim 没有取得输入权")
			}
			waitFor(t, func() bool { return len(recorderOf(subBad).typedFrames[frameControl]()) >= 1 }, "claim 的控制帧没有写出")
			arm()
			f.opener.handleFrame(clientFrame{typ: clientFrameClaim}) // 打开者取回：bad 收到 control input:false
		}, -1},
	}
	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			f := fixture(t)
			bad := &frameRecorder{}
			subBad, _ := attachSub(t, f.sess, bad, 0, f.tag)
			before := f.sess.subscriberCount()
			tc.trigger(t, f, subBad, func() { bad.failText.Store(true) })
			waitFor(t, func() bool {
				closes := bad.closesSnapshot()
				return len(closes) == 1 && closes[0] == (closeRecord{1011, "终端连接中断"})
			}, "控制帧写失败没有以 1011 关闭本连接")
			waitDone(t, subBad)
			if f.sess.subscriberCount() != before+tc.remaining || f.sess.has(subBad) {
				t.Fatalf("订阅者数目 %d，应为 %d", f.sess.subscriberCount(), before+tc.remaining)
			}
			if !f.sess.alive() || f.pty.killCountValue() != 0 || len(f.rec.closesSnapshot()) != 0 {
				t.Fatal("控制帧写失败结束了会话或波及打开者")
			}
			// 打开者照常收输出。
			after := plainStream(100)
			_, ringBefore := f.sess.ringOffsets()
			f.pty.pushText(string(after))
			waitFor(t, func() bool { _, end := f.sess.ringOffsets(); return end == ringBefore+int64(len(after)) }, "泵没有读到后续输出")
			_, end := f.sess.ringOffsets()
			if got := drain(t, f.sess, f.opener, f.rec, int(end)); !bytes.HasSuffix(got, after) {
				t.Fatal("打开者没有继续收到输出")
			}
		})
	}
}

func TestControlFrameBroadcastNeverBlocksCallerOrSessionLock(t *testing.T) {
	f := fixture(t)
	s := f.sess
	slow := &frameRecorder{}
	subSlow, _ := attachSub(t, s, slow, 0, f.tag)
	good := &frameRecorder{}
	subGood, _ := attachSub(t, s, good, 0, f.tag)
	waitFor(t, func() bool { return len(slow.typedFrames[framePeers]()) == 1 }, "慢连接没有收到 peers")
	subSlow.handleFrame(clientFrame{typ: clientFrameClaim}) // 慢连接成为输入连接
	waitFor(t, func() bool { return len(slow.typedFrames[frameControl]()) == 1 }, "慢连接没有取得输入权")
	entered, release := slow.blockedText()
	// 慢连接的写出循环卡在一次写出里（对端不读）：good 申请输入权，慢连接作为原持有者
	// 要收到 control input:false。
	subGood.handleFrame(clientFrame{typ: clientFrameClaim})
	select {
	case <-entered:
	case <-time.After(3 * time.Second):
		t.Fatal("慢连接没有进入写出")
	}
	// 发起方的处理立即返回，会话锁也没有被压住。
	done := make(chan struct{})
	go func() { subGood.handleFrame(resizeFrame(120, 40)); close(done) }()
	select {
	case <-done:
	case <-time.After(2 * time.Second):
		t.Fatal("发起方在等慢对端")
	}
	if !lockFreeWithin(s, time.Second) {
		t.Fatal("会话锁被慢对端压住")
	}
	// 再扇出一帧（新连接接入的 peers）同样不阻塞。
	attached := make(chan struct{})
	go func() { attachSub(t, s, &frameRecorder{}, 0, f.tag); close(attached) }()
	select {
	case <-attached:
	case <-time.After(2 * time.Second):
		t.Fatal("接入在等慢对端")
	}
	if len(slow.closesSnapshot()) != 0 || !s.has(subSlow) {
		t.Fatal("慢连接不应被断开")
	}
	// 放行后慢连接按序收到排队的控制帧：卡住的 control，其后是 resized 与新连接接入的 peers。
	release()
	waitFor(t, func() bool {
		return len(slow.typedFrames[frameResized]()) == 1 && len(slow.typedFrames[framePeers]()) == 2 && len(slow.typedFrames[frameControl]()) == 2
	}, "慢连接没有收到排队的控制帧")
	var kinds []string
	for _, fr := range slow.framesSnapshot() {
		switch fr.(type) {
		case frameControl:
			kinds = append(kinds, "control")
		case frameResized:
			kinds = append(kinds, "resized")
		case framePeers:
			kinds = append(kinds, "peers")
		}
	}
	if strings.Join(kinds, ",") != "peers,control,control,resized,peers" {
		t.Fatalf("控制帧次序：%v", kinds)
	}
}

func TestControlQueueFullDisconnectsSlowSubscriber(t *testing.T) {
	f := fixture(t)
	s := f.sess
	slow := &frameRecorder{}
	subSlow, _ := attachSub(t, s, slow, 0, f.tag)
	entered, release := slow.blockedText()
	// 第一条 pong 被写出循环取走并卡在写出里。
	subSlow.handleFrame(clientFrame{typ: clientFramePing})
	select {
	case <-entered:
	case <-time.After(3 * time.Second):
		t.Fatal("慢连接没有进入写出")
	}
	for i := 0; i < TERMINAL_CONTROL_QUEUE; i++ {
		subSlow.handleFrame(clientFrame{typ: clientFramePing})
	}
	if s.subscriberCount() != 2 || len(slow.closesSnapshot()) != 0 {
		t.Fatalf("队列恰好填满时不应断开：订阅者 %d 关闭 %+v", s.subscriberCount(), slow.closesSnapshot())
	}
	// 再来一条：队满，按 4001 断开这条连接；入队方立即返回。
	done := make(chan struct{})
	go func() { subSlow.handleFrame(clientFrame{typ: clientFramePing}); close(done) }()
	select {
	case <-done:
	case <-time.After(2 * time.Second):
		t.Fatal("队满时入队方被阻塞")
	}
	waitFor(t, func() bool {
		closes := slow.closesSnapshot()
		return len(closes) == 1 && closes[0] == (closeRecord{4001, "终端输出未能及时送达，连接已断开"})
	}, "队满的连接没有被 4001 断开")
	if s.has(subSlow) || !s.alive() || f.pty.killCountValue() != 0 || len(f.rec.closesSnapshot()) != 0 {
		t.Fatal("队满断开影响了会话或其他连接")
	}
	release()
	waitDone(t, subSlow)
}

func TestSessionEndClosesConnectionsOutsideSessionLock(t *testing.T) {
	f := fixture(t)
	s := f.sess
	var mu sync.Mutex
	lockFree := map[string]bool{}
	hook := func(name string) func() {
		return func() {
			free := lockFreeWithin(s, 500*time.Millisecond)
			mu.Lock()
			lockFree[name] = free
			mu.Unlock()
		}
	}
	f.rec.closeHook = hook("opener")
	first := &frameRecorder{}
	subA, _ := attachSub(t, s, first, 0, f.tag)
	second := &frameRecorder{}
	subB, _ := attachSub(t, s, second, 0, f.tag)
	second.closeHook = hook("second")
	gate := make(chan struct{})
	f.rec.closeGate = gate // 第一条连接的关闭停在半路
	ended := make(chan struct{})
	go func() { s.end(4004, TERMINAL_ENDED_REASON); close(ended) }()
	waitFor(t, func() bool { return len(f.rec.closesSnapshot()) == 1 }, "第一条连接没有被关闭")
	// 关闭连接期间，订阅者已全部标记关闭，回收仍占用名额。
	if s.subscriberCount() != 0 || s.alive() || f.reg.count() != 1 {
		t.Fatalf("结束次序不对：订阅者 %d 存活 %v 活跃 %d", s.subscriberCount(), s.alive(), f.reg.count())
	}
	if _, _, closedA, _ := subA.state(); !closedA {
		t.Fatal("订阅者没有被标记为关闭")
	}
	if !lockFreeWithin(s, time.Second) {
		t.Fatal("关闭连接时会话锁被持有")
	}
	close(gate)
	select {
	case <-ended:
	case <-time.After(3 * time.Second):
		t.Fatal("会话结束没有完成")
	}
	for _, rec := range []*frameRecorder{f.rec, first, second} {
		if closes := rec.closesSnapshot(); len(closes) != 1 || closes[0] != (closeRecord{4004, "终端会话已结束"}) {
			t.Fatalf("关闭：%+v", closes)
		}
	}
	if _, _, closedB, _ := subB.state(); !closedB {
		t.Fatal("订阅者没有被标记为关闭")
	}
	waitFor(t, func() bool { return f.pty.killCountValue() == 1 }, "进程没有被回收")
	waitDone(t, subA)
	waitDone(t, subB)
	waitDone(t, f.opener)
	mu.Lock()
	defer mu.Unlock()
	if !lockFree["opener"] || !lockFree["second"] {
		t.Fatalf("关闭发生在会话锁内：%v", lockFree)
	}
}

// ---------- 尺寸 ----------

func TestLastResizeWinsAndPeersNotified(t *testing.T) {
	f := fixture(t)
	s, p := f.sess, f.pty
	a := &frameRecorder{}
	subA, _ := attachSub(t, s, a, 0, f.tag)
	b := &frameRecorder{}
	subB, _ := attachSub(t, s, b, 0, f.tag)
	subA.handleFrame(clientFrame{typ: clientFrameClaim})
	subA.handleFrame(resizeFrame(120, 40))
	waitFor(t, func() bool { return lastSize(p) == [2]int{120, 40} }, "A 的尺寸没有应用")
	waitFor(t, func() bool { return len(b.typedFrames[frameResized]()) == 1 }, "B 没有收到 resized")
	if resized := b.typedFrames[frameResized]()[0]; resized.Cols != 120 || resized.Rows != 40 {
		t.Fatalf("resized：%+v", resized)
	}
	if len(a.typedFrames[frameResized]()) != 0 {
		t.Fatal("申请者自己也收到了 resized")
	}
	subB.handleFrame(resizeFrame(150, 60))
	if got := lastSize(p); got != [2]int{120, 40} {
		t.Fatalf("只读连接改变了尺寸：%v", got)
	}
	subB.handleFrame(clientFrame{typ: clientFrameClaim})
	subB.handleFrame(resizeFrame(130, 50))
	waitFor(t, func() bool { return lastSize(p) == [2]int{130, 50} && len(a.typedFrames[frameResized]()) == 1 }, "B 的尺寸没有应用")
	if resized := a.typedFrames[frameResized]()[0]; resized.Cols != 130 || resized.Rows != 50 {
		t.Fatalf("resized：%+v", resized)
	}
	// 尺寸所有者离开不改尺寸。
	calls := len(p.sizesSnapshot())
	s.unsubscribe(subB)
	time.Sleep(15 * time.Millisecond)
	target, actual, sized := s.sizes()
	if len(p.sizesSnapshot()) != calls || target != [2]int{130, 50} || !sized || actual != [2]int{130, 50} {
		t.Fatalf("所有者离开改变了尺寸：sizes=%+v target=%v actual=%v", p.sizesSnapshot(), target, actual)
	}
	// 没有任何接管连接时 PTY 也保持原尺寸。
	s.unsubscribe(subA)
	time.Sleep(15 * time.Millisecond)
	if len(p.sizesSnapshot()) != calls {
		t.Fatal("无人接管时尺寸被改变")
	}
}

func TestResizeDuringStartingIsAppliedOnceReady(t *testing.T) {
	t.Run("进程尚未建立时记下目标尺寸，建立时经同一路径应用一次", func(t *testing.T) {
		p := newFakePty()
		f, release := startingFixture(t, p)
		f.opener.handleFrame(resizeFrame(111, 41))
		if target, _, sized := f.sess.sizes(); target != [2]int{111, 41} || sized || len(p.sizesSnapshot()) != 0 {
			t.Fatalf("starting 期间的 resize 没有被记下：target=%v sized=%v sizes=%+v", target, sized, p.sizesSnapshot())
		}
		release()
		waitReady(t, f.sess)
		sizes := p.sizesSnapshot()
		if len(sizes) != 1 || sizes[0] != [2]int{111, 41} {
			t.Fatalf("进程建立时没有按目标尺寸应用一次：%+v", sizes)
		}
		if _, actual, sized := f.sess.sizes(); !sized || actual != [2]int{111, 41} {
			t.Fatalf("PTY 实际尺寸：%v %v", actual, sized)
		}
	})
	t.Run("进程已建立但尚未就绪时立即应用，就绪时不再重复", func(t *testing.T) {
		p := &pendingPty{newFakePty(), make(chan struct{}), make(chan error, 1)}
		clk := newFakeClock()
		svc := newFixtureService(func(context.Context, seam.ShellSessionSpec, seam.TerminalIdentity) (seam.PtyProcess, error) {
			return p, nil
		}, clk)
		rec := &frameRecorder{}
		sess, opener := openSession(t, svc, rec, loginTagOf("login-owner"))
		t.Cleanup(func() { sess.end(4004, "终端会话已结束") })
		<-p.entered
		opener.handleFrame(resizeFrame(111, 41))
		waitFor(t, func() bool {
			sizes := p.sizesSnapshot()
			return len(sizes) == 2 && sizes[1] == [2]int{111, 41}
		}, "就绪前的 resize 没有立即应用")
		p.ready <- nil
		waitReady(t, sess)
		if sizes := p.sizesSnapshot(); len(sizes) != 2 {
			t.Fatalf("就绪时重复应用了尺寸：%+v", sizes)
		}
	})
}

func TestAttachedReportsDesiredSizeWhileStarting(t *testing.T) {
	p := newFakePty()
	f, release := startingFixture(t, p)
	f.opener.handleFrame(resizeFrame(111, 41))
	rec := &frameRecorder{}
	_, frame := attachSub(t, f.sess, rec, 0, f.tag)
	if frame.Cols != 111 || frame.Rows != 41 {
		t.Fatalf("starting 时 attached 报告的尺寸：%+v", frame)
	}
	release()
	waitReady(t, f.sess)
	// 就绪后报告的就是 PTY 的实际尺寸。
	_, frame2 := attachSub(t, f.sess, &frameRecorder{}, 0, f.tag)
	if frame2.Cols != 111 || frame2.Rows != 41 {
		t.Fatalf("就绪后 attached 报告的尺寸：%+v", frame2)
	}
}

func TestStartAppliesTargetSizeSerializedWithResize(t *testing.T) {
	p := newFakePty()
	gate := make(chan struct{})
	p.resizeGate, p.resizeEntered = gate, make(chan struct{})
	spawn := make(chan struct{})
	var once sync.Once
	releaseSpawn := func() { once.Do(func() { close(spawn) }) }
	clk := newFakeClock()
	svc := newFixtureService(func(context.Context, seam.ShellSessionSpec, seam.TerminalIdentity) (seam.PtyProcess, error) {
		<-spawn
		return p, nil
	}, clk)
	rec := &frameRecorder{}
	sess, opener := openSession(t, svc, rec, loginTagOf("login-owner"))
	t.Cleanup(func() { releaseSpawn(); sess.end(4004, "终端会话已结束") })
	releaseSpawn()
	<-p.resizeEntered // start() 正在应用初始目标尺寸，持有尺寸锁
	applied := make(chan struct{})
	go func() { opener.handleFrame(resizeFrame(120, 40)); close(applied) }()
	select {
	case <-applied:
		t.Fatal("resize 抢在 start() 的应用之前完成")
	case <-time.After(40 * time.Millisecond):
	}
	close(gate)
	select {
	case <-applied:
	case <-time.After(3 * time.Second):
		t.Fatal("resize 没有完成")
	}
	waitReady(t, sess)
	sizes := p.sizesSnapshot()
	if len(sizes) != 2 || sizes[0] != [2]int{100, 30} || sizes[1] != [2]int{120, 40} {
		t.Fatalf("尺寸应用的次序或结果不对：%+v", sizes)
	}
	if target, actual, sized := sess.sizes(); target != [2]int{120, 40} || !sized || actual != [2]int{120, 40} {
		t.Fatalf("最终尺寸：target=%v actual=%v", target, actual)
	}
}

func TestFailedResizeRecoveryKeepsLaterRequest(t *testing.T) {
	f := fixture(t)
	s, p := f.sess, f.pty
	a := &frameRecorder{}
	subA, _ := attachSub(t, s, a, 0, f.tag)
	b := &frameRecorder{}
	subB, _ := attachSub(t, s, b, 0, f.tag)
	subA.handleFrame(clientFrame{typ: clientFrameClaim})
	gate := make(chan struct{})
	p.resizeGate, p.resizeEntered = gate, make(chan struct{})
	p.queueResize(errors.New("resize failed"))
	doneA, doneB := make(chan struct{}), make(chan struct{})
	go func() { subA.handleFrame(resizeFrame(130, 50)); close(doneA) }()
	<-p.resizeEntered
	subB.handleFrame(clientFrame{typ: clientFrameClaim})
	go func() { subB.handleFrame(resizeFrame(140, 60)); close(doneB) }()
	select {
	case <-doneB:
		t.Fatal("排在后面的请求越过了正在应用的请求")
	case <-time.After(40 * time.Millisecond):
	}
	close(gate)
	<-doneA
	<-doneB
	waitFor(t, func() bool {
		closes := a.closesSnapshot()
		return len(closes) == 1 && closes[0] == (closeRecord{1011, "终端窗口调整失败"})
	}, "失败的 resize 没有只关申请者")
	waitDone(t, subA)
	if target, actual, sized := s.sizes(); target != [2]int{140, 60} || !sized || actual != [2]int{140, 60} {
		t.Fatalf("失败请求的恢复覆盖了排在后面的请求：target=%v actual=%v", target, actual)
	}
	if sizes := p.sizesSnapshot(); len(sizes) != 3 || sizes[1] != [2]int{130, 50} || sizes[2] != [2]int{140, 60} {
		t.Fatalf("Resize 调用序列：%+v", sizes)
	}
	if len(b.closesSnapshot()) != 0 || !s.alive() || !s.has(subB) {
		t.Fatal("失败的 resize 波及了其他连接或会话")
	}
}

func TestIdenticalResizeReappliesAfterFailure(t *testing.T) {
	f := fixture(t)
	s, p := f.sess, f.pty
	p.queueResize(errors.New("resize failed"))
	f.opener.handleFrame(resizeFrame(120, 40))
	waitFor(t, func() bool {
		closes := f.rec.closesSnapshot()
		return len(closes) == 1 && closes[0] == (closeRecord{1011, "终端窗口调整失败"})
	}, "失败的 resize 没有关闭申请者")
	if target, actual, sized := s.sizes(); target != [2]int{100, 30} || actual != [2]int{100, 30} || !sized {
		t.Fatalf("失败后目标尺寸没有恢复：target=%v actual=%v", target, actual)
	}
	// 再请求同一个尺寸：比较的是 PTY 实际尺寸，仍会真正调用 Resize。
	rec := &frameRecorder{}
	sub, _ := attachSub(t, s, rec, 0, f.tag)
	sub.handleFrame(resizeFrame(120, 40))
	waitFor(t, func() bool { return lastSize(p) == [2]int{120, 40} }, "同一个尺寸没有重新应用")
	if sizes := p.sizesSnapshot(); len(sizes) != 3 || sizes[1] != [2]int{120, 40} || sizes[2] != [2]int{120, 40} {
		t.Fatalf("Resize 调用序列：%+v", sizes)
	}
	if len(rec.closesSnapshot()) != 0 {
		t.Fatal("重新申请被拒")
	}
}

func TestStartTargetSizeFailureEndsSessionAsStartupFailure(t *testing.T) {
	p := newFakePty()
	f, release := startingFixture(t, p)
	f.opener.handleFrame(resizeFrame(111, 41))
	p.queueResize(errors.New("resize failed"))
	release()
	waitFor(t, func() bool { return f.reg.count() == 0 }, "启动失败没有释放名额")
	closes := f.rec.closesSnapshot()
	if len(closes) != 1 || closes[0] != (closeRecord{1011, "终端进程启动失败"}) || f.pty.killCountValue() != 1 {
		t.Fatalf("启动期尺寸失败应按启动失败结束会话：关闭 %+v kill=%d", closes, f.pty.killCountValue())
	}
	if len(f.rec.framesSnapshot()) != 0 {
		t.Fatalf("启动失败却发出了帧：%+v", f.rec.framesSnapshot())
	}
}

// ---------- 输入权 ----------

func TestInputRoleGrantedToOpenerAndFirstAttacher(t *testing.T) {
	f := fixture(t)
	s := f.sess
	if !s.holderIs(f.opener) {
		t.Fatal("打开者没有直接持有输入权")
	}
	if _, _, _, owns := f.opener.state(); !owns {
		t.Fatal("打开者不是输入连接")
	}
	// 已有持有者时接管者为只读。
	b := &frameRecorder{}
	subB, frameB := attachSub(t, s, b, 0, f.tag)
	if frameB.Input || s.holderIs(subB) {
		t.Fatalf("已有持有者时接管者应是只读：%+v", frameB)
	}
	if _, _, _, owns := subB.state(); owns {
		t.Fatal("只读的接管者被记为输入连接")
	}
	// 持有者离开：移交给最近接入的、本次登录创建的其余连接。
	s.unsubscribe(f.opener)
	waitFor(t, func() bool { return len(b.typedFrames[frameControl]()) == 1 }, "没有移交输入权")
	if control := b.typedFrames[frameControl]()[0]; !control.Input || !s.holderIs(subB) {
		t.Fatalf("输入权移交：%+v", control)
	}
	// 输入权空置时，本次登录创建的接管者直接持有。
	s.unsubscribe(subB)
	c := &frameRecorder{}
	subC, frameC := attachSub(t, s, c, 0, f.tag)
	if !frameC.Input || !s.holderIs(subC) {
		t.Fatalf("输入权空置时本次登录创建的接管者应直接持有：%+v", frameC)
	}
	s.unsubscribe(s.inputHolderSnapshot())
	// 输入权空置时，跨登录的接管者同样直接持有输入权（单管理员无跨登录隔离阻断）。
	d := &frameRecorder{}
	subD, frameD := attachSub(t, s, d, 0, loginTagOf("login-other"))
	if !frameD.Input || !s.holderIs(subD) {
		t.Fatalf("输入权空置时跨登录接管者应直接持有：%+v", frameD)
	}
}

func (s *session) inputHolderSnapshot() *subscriber {
	s.mu.Lock()
	defer s.mu.Unlock()
	return s.inputHolder
}

func TestInputRoleTransfersOnClaim(t *testing.T) {
	f := fixture(t)
	s := f.sess
	b := &frameRecorder{}
	subB, frameB := attachSub(t, s, b, 0, f.tag)
	if frameB.Input {
		t.Fatal("接管者不应直接持有输入权")
	}
	subB.handleFrame(clientFrame{typ: clientFrameClaim})
	// 原持有者收到 control input:false，申请者收到 control input:true。
	waitFor(t, func() bool {
		return len(f.rec.typedFrames[frameControl]()) == 1 && len(b.typedFrames[frameControl]()) == 1
	}, "claim 没有产生控制帧")
	if control := f.rec.typedFrames[frameControl]()[0]; control.Input {
		t.Fatalf("原持有者的控制帧：%+v", control)
	}
	if control := b.typedFrames[frameControl]()[0]; !control.Input {
		t.Fatalf("申请者的控制帧：%+v", control)
	}
	if !s.holderIs(subB) {
		t.Fatal("申请者没有成为输入连接")
	}
	if _, _, _, owns := f.opener.state(); owns {
		t.Fatal("原持有者仍持有输入权")
	}
	// 输入权回转：原持有者申请即取回。
	f.opener.handleFrame(clientFrame{typ: clientFrameClaim})
	waitFor(t, func() bool {
		return len(f.rec.typedFrames[frameControl]()) == 2 && len(b.typedFrames[frameControl]()) == 2
	}, "再次 claim 没有产生控制帧")
	if control := f.rec.typedFrames[frameControl]()[1]; !control.Input {
		t.Fatalf("取回输入权的控制帧：%+v", control)
	}
	if control := b.typedFrames[frameControl]()[1]; control.Input {
		t.Fatalf("被申请者抢走输入权的控制帧：%+v", control)
	}
	// 已是持有者时重复 claim 不产生帧。
	f.opener.handleFrame(clientFrame{typ: clientFrameClaim})
	time.Sleep(15 * time.Millisecond)
	if len(f.rec.typedFrames[frameControl]()) != 2 || len(b.typedFrames[frameControl]()) != 2 {
		t.Fatal("重复 claim 产生了控制帧")
	}
}

func TestInputRolePassesWhenHolderDetaches(t *testing.T) {
	f := fixture(t)
	s := f.sess
	b := &frameRecorder{}
	subB, _ := attachSub(t, s, b, 0, f.tag)
	c := &frameRecorder{}
	subC, _ := attachSub(t, s, c, 0, f.tag)
	s.unsubscribe(f.opener)
	// 移交给最近接入的连接（C），而不是更早接入的 B。
	waitFor(t, func() bool { return len(c.typedFrames[frameControl]()) == 1 }, "输入权没有移交")
	if control := c.typedFrames[frameControl]()[0]; !control.Input || !s.holderIs(subC) {
		t.Fatalf("输入权移交：%+v", control)
	}
	if len(b.typedFrames[frameControl]()) != 0 {
		t.Fatal("更早接入的连接收到了输入权")
	}
	s.unsubscribe(subC)
	waitFor(t, func() bool { return len(b.typedFrames[frameControl]()) == 1 && s.holderIs(subB) }, "再次离开时没有移交给剩余连接")
}

func TestControlTransferDropsQueuedAndLateInput(t *testing.T) {
	f := fixture(t)
	s := f.sess
	b := &frameRecorder{}
	subB, _ := attachSub(t, s, b, 0, f.tag)
	gate := make(chan struct{})
	f.pty.setWriteGate(gate)
	subB.handleFrame(clientFrame{typ: clientFrameClaim})
	subB.handleInput([]byte("first"))
	waitFor(t, func() bool { return len(f.pty.writesSnapshot()) == 1 }, "first write did not start")
	subB.handleInput([]byte("queued"))
	f.opener.handleFrame(clientFrame{typ: clientFrameClaim}) // 打开者取回，B 被降级
	waitFor(t, func() bool { return len(b.typedFrames[frameControl]()) == 2 }, "B 没有被降级")
	if _, _, _, owns := subB.state(); owns {
		t.Fatal("B 仍持有输入权")
	}
	subB.handleInput([]byte("late"))
	f.opener.handleInput([]byte("current"))
	close(gate)
	waitFor(t, func() bool { return len(f.pty.writesSnapshot()) >= 2 }, "输入未送达")
	if got := f.pty.writesSnapshot(); !slices.Equal(got, []string{"first", "current"}) {
		t.Fatalf("移交后写入了旧连接的排队输入：%q", got)
	}
}

func TestCrossLoginAttachGrantsInputWhenIdle(t *testing.T) {
	f := fixture(t)
	s := f.sess
	otherLogin := loginTagOf("login-other")
	// 仍有连接持有输入权时，新连接接管为只读（避免多连接同时响应终端查询），own 仍反映来源。
	x := &frameRecorder{}
	subX, frameX := attachSub(t, s, x, 0, otherLogin)
	if frameX.Input || frameX.Own {
		t.Fatalf("已有输入持有者时接管应只读：%+v", frameX)
	}
	if _, _, _, owns := subX.state(); owns {
		t.Fatal("已有输入持有者时新接管者不应被记为输入连接")
	}
	// 原持有者离开后，输入权自动移交给现存有效连接（不因跨登录阻断管理员继续操作）。
	s.unsubscribe(f.opener)
	waitFor(t, func() bool { return len(x.typedFrames[frameControl]()) == 1 }, "输入权未移交给跨登录连接")
	if control := x.typedFrames[frameControl]()[0]; !control.Input || !s.holderIs(subX) {
		t.Fatalf("移交后控制帧与持有者不符：%+v", control)
	}
	// 全部连接断开、输入权空置后，任意登录的新接管者直接取得输入权。
	s.unsubscribe(subX)
	x2 := &frameRecorder{}
	_, frameX2 := attachSub(t, s, x2, 0, otherLogin)
	if !frameX2.Input || frameX2.Own {
		t.Fatalf("输入权空置时跨登录接管应直接获得输入权：%+v", frameX2)
	}
}

func TestCrossLoginPromotesLatestSubscriberOnHolderDetach(t *testing.T) {
	f := fixture(t)
	s := f.sess
	otherLogin := loginTagOf("login-other")
	x := &frameRecorder{}
	subX, frameX := attachSub(t, s, x, 0, otherLogin)
	o := &frameRecorder{}
	subO, _ := attachSub(t, s, o, 0, f.tag)
	// 最近接入的 o 先接手，o 离开后继续移交给现存的 x。
	s.unsubscribe(f.opener)
	waitFor(t, func() bool { return len(o.typedFrames[frameControl]()) == 1 }, "输入权没有移交给最近接入的连接")
	if _, _, _, owns := subX.state(); owns || len(x.typedFrames[frameControl]()) != 0 {
		t.Fatal("不应同时向两个连接授予输入权")
	}
	s.unsubscribe(subO)
	waitFor(t, func() bool { return len(x.typedFrames[frameControl]()) == 1 }, "输入权没有继续移交给剩余的跨登录连接")
	if control := x.typedFrames[frameControl]()[0]; !control.Input || !s.holderIs(subX) || frameX.Input {
		t.Fatalf("跨登录接手后状态不符：%+v", control)
	}
}

func TestClaimOnForeignSessionGrantsInput(t *testing.T) {
	f := fixture(t)
	s := f.sess
	x := &frameRecorder{}
	subX, frameX := attachSub(t, s, x, 0, loginTagOf("login-other"))
	if frameX.Input {
		t.Fatal("其他登录的接管者不应直接持有输入权")
	}
	subX.handleFrame(clientFrame{typ: clientFrameClaim})
	waitFor(t, func() bool {
		return len(x.typedFrames[frameControl]()) == 1 && len(f.rec.typedFrames[frameControl]()) == 1
	}, "claim 没有产生控制帧")
	if control := x.typedFrames[frameControl]()[0]; !control.Input || !s.holderIs(subX) {
		t.Fatalf("claim 后的输入权：%+v", control)
	}
	if control := f.rec.typedFrames[frameControl]()[0]; control.Input {
		t.Fatalf("原持有者的控制帧：%+v", control)
	}
	subX.handleInput([]byte("echo hi\r"))
	waitFor(t, func() bool { return len(f.pty.writesSnapshot()) == 1 && f.pty.writesSnapshot()[0] == "echo hi\r" }, "取得输入权后的输入没有送达")
}

// ---------- 输入队列与进程退出 ----------

// containsBefore 判断 kinds 里下标 before 之前是否存在 kind。
func containsBefore(kinds []string, kind string, before int) bool {
	return slices.Index(kinds[:before], kind) >= 0
}

func TestNaturalExitDrainsTailForAllSubscribers(t *testing.T) {
	type peer struct {
		name string
		sub  *subscriber
		rec  *frameRecorder
	}
	// drainAndExit 等这条连接收齐 want 字节的尾部，再核对 exit 帧与随后的 1000。
	drainAndExit := func(t *testing.T, s *session, p peer, want, code int) {
		t.Helper()
		if want > 0 {
			if got := drain(t, s, p.sub, p.rec, want); len(got) != want {
				t.Errorf("%s 收到的尾部：%d 字节，应为 %d", p.name, len(got), want)
			}
		}
		waitFor(t, func() bool {
			frames := p.rec.framesSnapshot()
			_, ok := frames[len(frames)-1].(frameExit)
			return ok
		}, p.name+" 的 exit 帧没有到达")
		frames := p.rec.framesSnapshot()
		if exit, ok := frames[len(frames)-1].(frameExit); !ok || exit.ExitCode != code {
			t.Errorf("%s 的 exit 帧：%+v", p.name, frames)
		}
		waitFor(t, func() bool {
			closes := p.rec.closesSnapshot()
			return len(closes) == 1 && closes[0] == (closeRecord{1000, ""})
		}, p.name+" 没有在 exit 帧之后以 1000 关闭")
		// 尾部数据在 exit 帧之前，exit 帧是最后一个帧（其他连接离开产生的 peers／control 是独立的
		// 文本帧，与数据没有次序要求）。
		order := p.rec.orderSnapshot()
		if last := len(order) - 1; last < 1 || order[last] != "T" || (want > 0 && !containsBefore(order, "B", last)) {
			t.Errorf("%s 的帧序：%v", p.name, order)
		}
		waitDone(t, p.sub)
	}
	peersOf := func(f *sessionFixture) []peer {
		a := &frameRecorder{}
		subA, _ := attachSub(t, f.sess, a, 0, f.tag)
		b := &frameRecorder{}
		subB, _ := attachSub(t, f.sess, b, 0, loginTagOf("login-other"))
		return []peer{{"opener", f.opener, f.rec}, {"a", subA, a}, {"b", subB, b}}
	}
	t.Run("尾部输出与 exit 帧送达全部订阅者后再关闭", func(t *testing.T) {
		f := fixture(t)
		peers := peersOf(f)
		const tail = "tail for everyone\x1b[0m"
		f.pty.pushText(tail)
		f.pty.emulateExit(7)
		waitFor(t, func() bool { return f.reg.count() == 0 }, "自然退出没有释放名额")
		for _, p := range peers {
			drainAndExit(t, f.sess, p, len(tail), 7)
		}
	})
	t.Run("没有尾部输出时也要送达 exit 帧", func(t *testing.T) {
		// 订阅者已收齐全部输出、没有确认流量：进程退出本身必须唤醒写出循环。
		f := fixture(t)
		peers := peersOf(f)
		time.Sleep(20 * time.Millisecond) // 让各写出循环把接入帧发完、停在条件变量上
		f.pty.emulateExit(0)
		waitFor(t, func() bool { return f.reg.count() == 0 }, "自然退出没有释放名额")
		for _, p := range peers {
			drainAndExit(t, f.sess, p, 0, 0)
		}
		// v2 语义下连接关闭会再走一次结束路径：已自然退出的会话不重复回收。
		f.sess.end(4004, TERMINAL_ENDED_REASON)
		if f.pty.killCountValue() != 1 {
			t.Fatalf("自然退出后又被回收：kill=%d", f.pty.killCountValue())
		}
	})
	t.Run("退出后其他连接离开，不打断仍在收尾的订阅者", func(t *testing.T) {
		// 进程退出的同时被接管：接管先到——订阅者照常收齐尾部输出、exit 帧后 1000，哪怕这期间
		// 别的连接关闭触发了结束路径。
		f := fixture(t)
		s := f.sess
		late := &frameRecorder{}
		subLate, _ := attachSub(t, s, late, 0, loginTagOf("login-other"))
		tail := plainStream(300 * 1024) // 超过确认窗口：退出后它要靠确认才能收齐
		s.unsubscribe(f.opener)
		f.pty.pushText(string(tail))
		f.pty.emulateExit(5)
		waitFor(t, func() bool { return f.reg.count() == 0 }, "自然退出没有释放名额")
		waitFor(t, func() bool { return late.size() == TERMINAL_CREDIT_BYTES }, "订阅者没有停在窗口上限")
		s.end(4004, TERMINAL_ENDED_REASON)
		if got := drain(t, s, subLate, late, len(tail)); !bytes.Equal(got, tail) {
			t.Fatal("收尾中的订阅者没有收齐尾部输出")
		}
		waitFor(t, func() bool {
			frames := late.framesSnapshot()
			exit, ok := frames[len(frames)-1].(frameExit)
			return ok && exit.ExitCode == 5
		}, "收尾中的订阅者没有收到 exit 帧")
		waitFor(t, func() bool {
			closes := late.closesSnapshot()
			return len(closes) == 1 && closes[0] == (closeRecord{1000, ""})
		}, "收尾中的订阅者没有以 1000 关闭")
		waitDone(t, subLate)
	})
}

func TestOnlyControllerCanWrite(t *testing.T) {
	f := fixture(t)
	b := &frameRecorder{}
	subB, _ := attachSub(t, f.sess, b, 0, f.tag)
	subB.handleInput([]byte("same login, read only"))
	x := &frameRecorder{}
	subX, _ := attachSub(t, f.sess, x, 0, loginTagOf("login-other"))
	subX.handleInput([]byte("foreign login, read only"))
	f.opener.handleInput([]byte("owner"))
	waitFor(t, func() bool { return len(f.pty.writesSnapshot()) >= 1 }, "输入权持有者的输入未送达")
	if got := f.pty.writesSnapshot(); !slices.Equal(got, []string{"owner"}) {
		t.Fatalf("只读连接输入进入了 PTY：%q", got)
	}
}

func TestInputOverflowClosesOnlyOffender(t *testing.T) {
	f := fixture(t)
	s, p := f.sess, f.pty
	gate := make(chan struct{})
	p.setWriteGate(gate) // PTY 写入停在第一块，输入队列只进不出
	a := &frameRecorder{}
	subA, _ := attachSub(t, s, a, 0, f.tag)
	b := &frameRecorder{}
	subB, _ := attachSub(t, s, b, 0, f.tag)
	subA.handleFrame(clientFrame{typ: clientFrameClaim})
	chunk := bytes.Repeat([]byte("a"), TERMINAL_INPUT_MAX_BYTES)
	for i := 0; i < TERMINAL_CREDIT_BYTES/TERMINAL_INPUT_MAX_BYTES; i++ {
		subA.handleInput(chunk) // 恰好到单条连接的 256 KiB 上限
	}
	waitFor(t, func() bool { return len(p.writesSnapshot()) == 1 }, "在途的那一块没有进入 PTY 写入")
	if closes := a.closesSnapshot(); len(closes) != 0 {
		t.Fatalf("未超限就被关闭：%+v", closes)
	}
	subA.handleInput(chunk) // 再一块：超过单连接上限
	waitFor(t, func() bool {
		closes := a.closesSnapshot()
		return len(closes) == 1 && closes[0] == (closeRecord{1008, "终端输入缓冲超限"})
	}, "超限的连接没有被关闭")
	if s.has(subA) || !s.alive() || p.killCountValue() != 0 || len(b.closesSnapshot()) != 0 || !s.has(subB) {
		t.Fatal("输入超限影响了会话或其他连接")
	}
	// 它仍在队列里的块被跳过，排队量立即从总量中扣除（只剩在途的一块）。
	s.mu.Lock()
	queued := s.inputBytes
	s.mu.Unlock()
	if queued != TERMINAL_INPUT_MAX_BYTES {
		t.Fatalf("超限连接的排队量没有扣除：%d", queued)
	}
	bInput := []byte("ls\r")
	subB.handleFrame(clientFrame{typ: clientFrameClaim})
	subB.handleInput(bInput)
	close(gate)
	waitFor(t, func() bool { return len(p.writesSnapshot()) == 2 }, "其他连接的输入没有送达")
	if writes := p.writesSnapshot(); writes[0] != string(chunk) || writes[1] != string(bInput) {
		t.Fatalf("被关闭连接仍在队列里的块写进了 PTY：长度 %d,%d", len(writes[0]), len(writes[1]))
	}
}

func TestInputQueueBlockLimitKeepsReadOnlyPeer(t *testing.T) {
	f := fixture(t)
	gate := make(chan struct{})
	f.pty.setWriteGate(gate)
	defer close(gate)
	viewer := &frameRecorder{}
	sub, _ := attachSub(t, f.sess, viewer, 0, f.tag)
	f.opener.handleInput([]byte("first"))
	waitFor(t, func() bool { return len(f.pty.writesSnapshot()) == 1 }, "first write did not start")
	for range TERMINAL_INPUT_QUEUE_BLOCKS {
		f.opener.handleInput([]byte("next"))
	}
	sub.handleInput([]byte("ignored"))
	if !f.sess.has(f.opener) || !f.sess.has(sub) {
		t.Fatal("queue limit or read-only sender closed an authorized connection early")
	}
	f.opener.handleInput([]byte("overflow"))
	if f.sess.has(f.opener) || !f.sess.has(sub) || !f.sess.alive() {
		t.Fatal("only the input sender should be disconnected after overflow")
	}
}

func TestPtyWriteFailureEndsSession(t *testing.T) {
	f := fixture(t)
	s := f.sess
	a := &frameRecorder{}
	subA, _ := attachSub(t, s, a, 0, f.tag)
	b := &frameRecorder{}
	subB, _ := attachSub(t, s, b, 0, loginTagOf("login-other"))
	f.pty.setWriteErr(errors.New("private pty failure"))
	subA.handleFrame(clientFrame{typ: clientFrameClaim})
	subA.handleInput([]byte("ls\r"))
	waitFor(t, func() bool { return f.reg.count() == 0 }, "PTY 写失败没有结束会话")
	for _, tc := range []struct {
		name string
		rec  *frameRecorder
	}{{"opener", f.rec}, {"a", a}, {"b", b}} {
		if closes := tc.rec.closesSnapshot(); len(closes) != 1 || closes[0] != (closeRecord{1011, "终端输入写入失败"}) {
			t.Errorf("%s 的关闭：%+v", tc.name, closes)
		}
	}
	if s.alive() || f.pty.killCountValue() != 1 {
		t.Fatalf("会话状态：存活 %v kill=%d", s.alive(), f.pty.killCountValue())
	}
	waitDone(t, subA)
	waitDone(t, subB)
	waitDone(t, f.opener)
}

// TestDetachKeepsSession 任一接管连接的离开（含打开者）只注销订阅者，会话保留、进程
// 不死，重新接管仍可达。
func TestDetachKeepsSession(t *testing.T) {
	f := fixture(t)
	s := f.sess
	extra := &frameRecorder{}
	sub, _ := attachSub(t, s, extra, 0, f.tag)
	s.unsubscribe(f.opener)
	waitFor(t, func() bool { return !s.has(f.opener) }, "打开者没有被注销")
	if !s.alive() || f.pty.killCountValue() != 0 || f.svcCount() != 1 {
		t.Fatalf("离开结束了会话：存活 %v kill=%d 登记=%d", s.alive(), f.pty.killCountValue(), f.svcCount())
	}
	s.unsubscribe(sub)
	waitFor(t, func() bool { return !s.has(sub) }, "第二次离开异常")
	if !s.alive() {
		t.Fatal("全部离开后会话应保留")
	}
	if f.svcCount() != 1 {
		t.Fatalf("全部离开后会话应保留：%d", f.svcCount())
	}
	// 会话保留：重新接管可达并补差量。
	rec := &frameRecorder{}
	attachSub(t, s, rec, 0, f.tag)
	f.pty.pushText("still here")
	waitFor(t, func() bool { return rec.size() == len("still here") }, "重新接管后没有继续收输出")
}

// TestAttachNeverPreemptsInputRole attach 从不抢占输入权：已有持有者时接管者只读，
// 原持有者不受影响。
func TestAttachNeverPreemptsInputRole(t *testing.T) {
	f := fixture(t)
	s := f.sess
	b := &frameRecorder{}
	subB, frameB := attachSub(t, s, b, 0, f.tag)
	if frameB.Input || s.holderIs(subB) {
		t.Fatalf("attach 抢占了输入权：%+v", frameB)
	}
	if _, _, _, owns := f.opener.state(); !owns {
		t.Fatal("原持有者失去了输入权")
	}
}

// TestReplayFromBaseCarriesPrefix 全量重放：请求偏移已被淘汰时从 base 重放，前缀消息
// 的长度等于 attached.prefixBytes，前缀之后的流字节与原流从 base 起逐字节相同。
func TestReplayFromBaseCarriesPrefix(t *testing.T) {
	f := fixture(t)
	s := f.sess
	stream := append([]byte("\x1b[?1049h\x1b[31m"), plainStream(600*1024)...)
	pushBurst(t, f, stream)
	waitFor(t, func() bool { _, end := s.ringOffsets(); return end == int64(len(stream)) }, "泵没有读完")
	base, end := s.ringOffsets()
	rec := &frameRecorder{}
	sub, frame := attachSub(t, s, rec, 0, f.tag)
	if frame.From != base || !frame.Truncated || frame.PrefixBytes <= 0 {
		t.Fatalf("接管帧：%+v", frame)
	}
	got := drain(t, s, sub, rec, frame.PrefixBytes+int(end-base))
	chunks := rec.chunksSnapshot()
	if chunks[0] != frame.PrefixBytes {
		t.Fatalf("前缀消息长度 %d 不等于 prefixBytes %d", chunks[0], frame.PrefixBytes)
	}
	if prefix := got[:frame.PrefixBytes]; !trackerWhitelist.MatchString(string(prefix)) {
		t.Fatalf("前缀不含白名单：%q", prefix)
	}
	if !bytes.Equal(got[frame.PrefixBytes:], stream[base:]) {
		t.Fatal("前缀之后的流字节与原流不符")
	}
}
