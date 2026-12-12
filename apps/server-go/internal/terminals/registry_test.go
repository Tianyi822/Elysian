package terminals

import (
	"context"
	"encoding/json"
	"regexp"
	"runtime"
	"strings"
	"sync"
	"sync/atomic"
	"testing"
	"time"

	"elysian/server/internal/seam"
)

// (r *Registry) count 登记簿里的会话数（测试用）。
func (r *Registry) count() int {
	r.mu.Lock()
	defer r.mu.Unlock()
	return len(r.sessions)
}

var registryUUIDShape = regexp.MustCompile(`^[0-9a-f]{8}-[0-9a-f]{4}-4[0-9a-f]{3}-[89ab][0-9a-f]{3}-[0-9a-f]{12}$`)

// registryFixture 带可控节拍与代次的登记簿夹具。
type registryFixture struct {
	reg   *Registry
	ticks *fakeTicks
	pty   *fakePty // 兼容字段：最近一次开的会话的假 PTY
	ptys  []*fakePty
	ptyMu sync.Mutex
	clk   *fakeClock
	tag   seam.TerminalLoginTag
}

// spawnFor 每次开一条会话都给独立的假 PTY：会话间的进程回收互不干扰，
// killCount 才能逐会话断言。
func (f *registryFixture) spawnFor(kind string) seam.TerminalHostDeps {
	_ = kind
	f.ptyMu.Lock()
	pty := newFakePty()
	f.ptys = append(f.ptys, pty)
	f.pty = pty
	f.ptyMu.Unlock()
	return seam.TerminalHostDeps{SpawnPty: func(context.Context, seam.ShellSessionSpec, seam.TerminalIdentity) (seam.PtyProcess, error) {
		return pty, nil
	}}
}

// totalKills 全部假 PTY 的 Kill 计数总和（每条会话应恰回收一次）。
func (f *registryFixture) totalKills() int {
	f.ptyMu.Lock()
	defer f.ptyMu.Unlock()
	total := 0
	for _, p := range f.ptys {
		total += p.killCountValue()
	}
	return total
}

func newRegistryFixture(t *testing.T, containerSpawn bool) *registryFixture {
	t.Helper()
	p := newFakePty()
	clk := newFakeClock()
	ticks := newFakeTicks("epoch-1")
	reg, _ := NewRegistry(RegistryDeps{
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
	})
	_ = containerSpawn
	f := &registryFixture{reg: reg, ticks: ticks, pty: p, clk: clk, tag: seam.TerminalLoginTagOf("login-owner")}
	t.Cleanup(func() { _ = reg.Close(shutdownReason, 3*time.Second) })
	return f
}

func fixtureContainerIdentity() seam.TerminalIdentity {
	return seam.TerminalIdentity{User: "root", HostLabel: "container", HomeDir: "/root"}
}

// open 注册簿直开一条会话（绕过连接胶水的首帧分流；连接层行为归 connection_test）。
func (f *registryFixture) open(t *testing.T, rec *frameRecorder, kind string, tag seam.TerminalLoginTag) (*session, *subscriber) {
	t.Helper()
	target := seam.TerminalTarget{Kind: kind}
	var identity func() seam.TerminalIdentity
	if kind == "container" {
		target.ContainerID = strings.Repeat("c", 64)
		identity = fixtureContainerIdentity
	}
	// 会话种类的启动依赖由夹具给出（本机共享 p，容器各用私有假 PTY）。
	sub, code, reason := f.reg.open(context.Background(), rec, tag, target, f.spawnFor(kind), identity)
	if sub == nil {
		t.Fatalf("open 被拒：%d %s", code, reason)
	}
	waitReady(t, sub.s)
	return sub.s, sub
}

func TestRegistryLimitsHostAndContainer(t *testing.T) {
	f := newRegistryFixture(t, true)
	var hostSessions []*session
	for i := 0; i < TERMINAL_MAX_SESSIONS; i++ {
		sess, _ := f.open(t, &frameRecorder{}, "host", f.tag)
		hostSessions = append(hostSessions, sess)
	}
	var containerSessions []*session
	for i := 0; i < TERMINAL_MAX_SESSIONS; i++ {
		sess, _ := f.open(t, &frameRecorder{}, "container", f.tag)
		containerSessions = append(containerSessions, sess)
	}
	if f.reg.count() != 2*TERMINAL_MAX_SESSIONS {
		t.Fatalf("5+5 条会话应并存：%d", f.reg.count())
	}
	// 第 6 条本机会话与第 6 条容器会话都在登记簿锁内拒绝，不留残留。
	for _, kind := range []string{"host", "container"} {
		rec := &frameRecorder{}
		target := seam.TerminalTarget{Kind: kind}
		var spawn seam.TerminalHostDeps
		var identity func() seam.TerminalIdentity
		if kind == "container" {
			target.ContainerID = strings.Repeat("c", 64)
			spawn = f.spawnFor(kind)
			identity = fixtureContainerIdentity
		}
		sub, code, reason := f.reg.open(context.Background(), rec, f.tag, target, spawn, identity)
		if sub != nil || code != 1008 || reason != TERMINAL_LIMIT_REASON {
			t.Fatalf("%s 第 6 条未被拒：%v %d %q", kind, sub, code, reason)
		}
		if closes := rec.closesSnapshot(); len(closes) != 1 || closes[0] != (closeRecord{1008, TERMINAL_LIMIT_REASON}) {
			t.Fatalf("%s 超额关闭：%+v", kind, closes)
		}
	}
	if f.reg.count() != 2*TERMINAL_MAX_SESSIONS {
		t.Fatalf("失败的 open 留下了残留：%d", f.reg.count())
	}
	// 结束一条本机会话：只腾出本机名额，容器名额不变。
	hostSessions[0].end(4004, TERMINAL_ENDED_REASON)
	waitFor(t, func() bool { return f.reg.count() == 2*TERMINAL_MAX_SESSIONS-1 }, "本机名额未释放")
	rec := &frameRecorder{}
	if sub, _, _ := f.reg.open(context.Background(), rec, f.tag, seam.TerminalTarget{Kind: "host"}, seam.TerminalHostDeps{}, nil); sub == nil {
		t.Fatal("释放的本机名额不可复用")
	}
	rec = &frameRecorder{}
	if _, code, reason := f.reg.open(context.Background(), rec, f.tag, seam.TerminalTarget{Kind: "container", ContainerID: strings.Repeat("c", 64)}, f.spawnFor("container"), fixtureContainerIdentity); code != 1008 || reason != TERMINAL_LIMIT_REASON {
		t.Fatal("容器名额不应被本机释放影响")
	}
}

func TestRegistryRejectsInvalidTargetsBeforeRegistration(t *testing.T) {
	f := newRegistryFixture(t, false)
	container := seam.TerminalTarget{Kind: "container", ContainerID: strings.Repeat("c", 64)}
	identity := func() seam.TerminalIdentity {
		t.Error("拒绝打开时不应解析身份")
		return seam.TerminalIdentity{}
	}
	spawn := seam.TerminalHostDeps{SpawnPty: func(context.Context, seam.ShellSessionSpec, seam.TerminalIdentity) (seam.PtyProcess, error) {
		t.Error("拒绝打开时不应启动进程")
		return nil, context.Canceled
	}}
	for _, test := range []struct {
		name     string
		target   seam.TerminalTarget
		spawn    seam.TerminalHostDeps
		identity func() seam.TerminalIdentity
		code     int
		reason   string
	}{
		{"未知类型", seam.TerminalTarget{Kind: "unknown"}, spawn, identity, 1008, invalidTargetReason},
		{"容器 ID 缺失", seam.TerminalTarget{Kind: "container"}, spawn, identity, 1008, invalidTargetReason},
		{"容器启动依赖缺失", container, seam.TerminalHostDeps{}, identity, 1011, containerUnavailable},
		{"容器身份依赖缺失", container, spawn, nil, 1011, containerUnavailable},
	} {
		t.Run(test.name, func(t *testing.T) {
			rec := &frameRecorder{}
			sub, code, reason := f.reg.open(context.Background(), rec, f.tag, test.target, test.spawn, test.identity)
			closes := rec.closesSnapshot()
			if sub != nil || f.reg.count() != 0 || code != test.code || reason != test.reason ||
				len(closes) != 1 || closes[0] != (closeRecord{test.code, test.reason}) {
				t.Fatalf("拒绝打开：订阅 %v，关闭 %d %q，帧 %+v，会话数 %d", sub, code, reason, closes, f.reg.count())
			}
		})
	}
}

func TestFailedOpenLeavesNoResidue(t *testing.T) {
	clk := newFakeClock()
	ticks := newFakeTicks("epoch-1")
	reg, _ := NewRegistry(RegistryDeps{
		Host: seam.TerminalHostDeps{SpawnPty: func(context.Context, seam.ShellSessionSpec, seam.TerminalIdentity) (seam.PtyProcess, error) {
			return nil, context.Canceled
		}},
		HostIdentity: func() seam.TerminalIdentity { return seam.TerminalIdentity{User: "root", HostLabel: "host"} },
		NewTimer:     clk.NewTimer,
		Ticks:        ticks.ticks,
		Now:          clockNow(clk),
		Epoch:        ticks.current,
	})
	t.Cleanup(func() { _ = reg.Close(shutdownReason, 3*time.Second) })
	rec := &frameRecorder{}
	sub, _, _ := reg.open(context.Background(), rec, seam.TerminalLoginTagOf("login"), seam.TerminalTarget{Kind: "host"}, seam.TerminalHostDeps{}, nil)
	if sub == nil {
		t.Fatal("open 应先登记再失败")
	}
	waitFor(t, func() bool { return reg.count() == 0 }, "失败后登记簿残留会话")
	closes := rec.closesSnapshot()
	if len(closes) != 1 || closes[0] != (closeRecord{1011, "终端进程启动失败"}) {
		t.Fatalf("失败关闭：%+v", closes)
	}
	// 名额已释放，可再次打开。
	if sub2, _, _ := reg.open(context.Background(), &frameRecorder{}, seam.TerminalLoginTagOf("login"), seam.TerminalTarget{Kind: "host"}, seam.TerminalHostDeps{}, nil); sub2 == nil {
		t.Fatal("名额未释放")
	}
}

func TestRegistryListShape(t *testing.T) {
	f := newRegistryFixture(t, true)
	other := seam.TerminalLoginTagOf("login-other")
	host, _ := f.open(t, &frameRecorder{}, "host", f.tag)
	containerRec := &frameRecorder{}
	sub, code, reason := f.reg.open(context.Background(), containerRec, other, seam.TerminalTarget{Kind: "container", ContainerID: strings.Repeat("c", 64)}, f.spawnFor("container"), fixtureContainerIdentity)
	if sub == nil {
		t.Fatalf("容器 open 被拒：%d %s", code, reason)
	}
	waitReady(t, sub.s)
	infos := f.reg.List(f.tag)
	if len(infos) != 2 {
		t.Fatalf("列表 %d 条", len(infos))
	}
	byKind := map[string]seam.TerminalSessionInfo{}
	for _, info := range infos {
		byKind[info.Kind] = info
		if !registryUUIDShape.MatchString(info.ID) {
			t.Fatalf("会话 ID 不是 UUIDv4 形状：%q", info.ID)
		}
		if info.CreatedAt <= 0 || info.LastActivityAt <= 0 || info.Cols != TERMINAL_COLS || info.Rows != TERMINAL_ROWS {
			t.Fatalf("会话元数据不符：%+v", info)
		}
		if info.Attached != 1 || info.Starting {
			t.Fatalf("attached/starting 不符：%+v", info)
		}
		if info.User != "root" || info.HostLabel == "" {
			t.Fatalf("身份投影不符：%+v", info)
		}
	}
	hostInfo := byKind["host"]
	if hostInfo.Kind != "host" || hostInfo.ContainerID != "" || !hostInfo.Own {
		t.Fatalf("本机会话投影：%+v", hostInfo)
	}
	containerInfo := byKind["container"]
	if containerInfo.ContainerID != strings.Repeat("c", 64) || containerInfo.Own {
		t.Fatalf("容器会话投影：%+v", containerInfo)
	}
	// Own 按请求方计算；列表 JSON 不含 PID、代次、登录会话 ID 与输出。
	otherInfos := f.reg.List(other)
	for _, info := range otherInfos {
		if info.Own != (info.Kind == "container") {
			t.Fatalf("Own 按请求方计算不符：%+v", info)
		}
	}
	encoded, err := json.Marshal(f.reg.List(f.tag))
	if err != nil {
		t.Fatal(err)
	}
	body := string(encoded)
	for _, banned := range []string{"pid", "epoch", "login-owner", "login-other", "\"output\""} {
		if strings.Contains(body, banned) {
			t.Fatalf("列表 JSON 含禁出字段 %q：%s", banned, body)
		}
	}
	// JSON 形状（HTTP 层加标签）：字段名与规格 3.1 一致，容器会话才带 containerId。
	_ = host
}

// TestRegistryLimitsAreIndependent 本机与容器上限独立取值：本机满不占容器名额。
func TestRegistryLimitsAreIndependent(t *testing.T) {
	clk := newFakeClock()
	ticks := newFakeTicks("epoch-1")
	reg, _ := NewRegistry(RegistryDeps{
		Host: seam.TerminalHostDeps{SpawnPty: func(context.Context, seam.ShellSessionSpec, seam.TerminalIdentity) (seam.PtyProcess, error) {
			return newFakePty(), nil
		}},
		HostIdentity: func() seam.TerminalIdentity { return seam.TerminalIdentity{User: "root", HostLabel: "host"} },
		NewTimer:     clk.NewTimer,
		Ticks:        ticks.ticks,
		Now:          clockNow(clk),
		Epoch:        ticks.current,
		HostMax:      2,
		ContainerMax: 1,
	})
	t.Cleanup(func() { _ = reg.Close(shutdownReason, 3*time.Second) })
	tag := seam.TerminalLoginTagOf("login-owner")
	for i := 0; i < 2; i++ {
		if sub, _, _ := reg.open(context.Background(), &frameRecorder{}, tag, seam.TerminalTarget{Kind: "host"}, seam.TerminalHostDeps{}, nil); sub == nil {
			t.Fatalf("第 %d 条本机会话被拒", i+1)
		}
	}
	if _, code, _ := reg.open(context.Background(), &frameRecorder{}, tag, seam.TerminalTarget{Kind: "host"}, seam.TerminalHostDeps{}, nil); code != 1008 {
		t.Fatal("第 3 条本机会话未被拒")
	}
	if sub, _, _ := reg.open(context.Background(), &frameRecorder{}, tag, seam.TerminalTarget{Kind: "container", ContainerID: strings.Repeat("c", 64)}, seam.TerminalHostDeps{SpawnPty: func(context.Context, seam.ShellSessionSpec, seam.TerminalIdentity) (seam.PtyProcess, error) {
		return newFakePty(), nil
	}}, fixtureContainerIdentity); sub == nil {
		t.Fatal("容器名额不应受本机满影响")
	}
	if _, code, _ := reg.open(context.Background(), &frameRecorder{}, tag, seam.TerminalTarget{Kind: "container", ContainerID: strings.Repeat("e", 64)}, seam.TerminalHostDeps{SpawnPty: func(context.Context, seam.ShellSessionSpec, seam.TerminalIdentity) (seam.PtyProcess, error) {
		return newFakePty(), nil
	}}, fixtureContainerIdentity); code != 1008 {
		t.Fatal("第 2 条容器会话未被拒（容器上限独立）")
	}
}

func TestRegistryKillIdempotent(t *testing.T) {
	f := newRegistryFixture(t, false)
	rec := &frameRecorder{}
	sess, _ := f.open(t, rec, "host", f.tag)
	extra := &frameRecorder{}
	attachSub(t, sess, extra, 0, f.tag)
	if found, err := f.reg.Kill(sess.id); !found || err != nil {
		t.Fatal("第一次 Kill 应成功")
	}
	waitFor(t, func() bool { return f.reg.count() == 0 && f.pty.killCountValue() == 1 }, "Kill 没有回收进程")
	for _, r := range []*frameRecorder{rec, extra} {
		waitFor(t, func() bool {
			closes := r.closesSnapshot()
			return len(closes) == 1 && closes[0] == (closeRecord{4004, TERMINAL_ENDED_REASON})
		}, "被结束的连接没有收到 4004")
	}
	if found, err := f.reg.Kill(sess.id); found || err != nil {
		t.Fatal("第二次 Kill 应报不存在")
	}
	if found, err := f.reg.Kill("not-a-session"); found || err != nil {
		t.Fatal("未知 ID 应报不存在")
	}
	if f.pty.killCountValue() != 1 {
		t.Fatalf("进程被杀多次：%d", f.pty.killCountValue())
	}
}

func TestAttachDuringExitRefused(t *testing.T) {
	f := newRegistryFixture(t, false)
	rec := &frameRecorder{}
	sess, _ := f.open(t, rec, "host", f.tag)
	f.pty.pushText("tail")
	f.pty.emulateExit(3)
	waitFor(t, func() bool { return f.reg.count() == 0 }, "退出后没有移出登记簿")
	late := &frameRecorder{}
	sub, _, code, reason := f.reg.attachFor(context.Background(), late, sess.id, 0, f.tag)
	if sub != nil || code != 4004 || reason != TERMINAL_ENDED_REASON {
		t.Fatalf("已结束会话的接管未被拒：%v %d %q", sub, code, reason)
	}
	if closes := late.closesSnapshot(); len(closes) != 1 || closes[0] != (closeRecord{4004, TERMINAL_ENDED_REASON}) {
		t.Fatalf("接管的连接关闭：%+v", closes)
	}
}

func TestAttachDuringKillIsSerialized(t *testing.T) {
	f := newRegistryFixture(t, false)
	for i := 0; i < 200; i++ {
		rec := &frameRecorder{}
		sess, _ := f.open(t, rec, "host", f.tag)
		racer := &frameRecorder{}
		var wg sync.WaitGroup
		type attachOutcome struct {
			sub  *subscriber
			code int
		}
		outcome := make(chan attachOutcome, 1)
		wg.Add(2)
		go func() { defer wg.Done(); f.reg.Kill(sess.id) }()
		go func() {
			defer wg.Done()
			sub, _, code, _ := f.reg.attachFor(context.Background(), racer, sess.id, 0, f.tag)
			outcome <- attachOutcome{sub, code}
		}()
		wg.Wait()
		got := <-outcome
		if got.sub != nil {
			// 接管先到：这条连接随即被 Kill 以 4004 关闭，订阅者被移除。
			waitFor(t, func() bool {
				closes := racer.closesSnapshot()
				return len(closes) == 1 && closes[0] == (closeRecord{4004, TERMINAL_ENDED_REASON})
			}, "竞态中的接管者没有被 4004 关闭")
			waitFor(t, func() bool { return !sess.has(got.sub) }, "竞态中的订阅者没有被移除")
		} else if got.code != 4004 {
			t.Fatalf("竞态中的接管出现第三种结果：%d", got.code)
		}
		// 各会话私有 PTY：Kill 与自然退出竞态时也恰回收一次。
		waitFor(t, func() bool {
			return f.reg.count() == 0 && f.totalKills() == i+1
		}, "竞态后没有回收干净")
		// 既有连接恰关一次：Kill 先到 4004；自然退出先到则由写出循环在 exit 帧后以 1000 关。
		closes := rec.closesSnapshot()
		if len(closes) != 1 || (closes[0].code != 4004 && closes[0].code != 1000) {
			t.Fatalf("第 %d 轮既有连接关闭：%+v", i, closes)
		}
	}
}

func TestRegistryEpochRotationEndsAll(t *testing.T) {
	f := newRegistryFixture(t, true)
	rec := &frameRecorder{}
	sess, _ := f.open(t, rec, "host", f.tag)
	containerRec := &frameRecorder{}
	if sess, _ := f.open(t, containerRec, "container", f.tag); sess == nil {
		t.Fatal("容器 open 被拒")
	}
	f.ticks.setEpoch("epoch-2")
	f.ticks.fire()
	waitFor(t, func() bool { return f.reg.count() == 0 && f.totalKills() == 2 }, "代次轮换没有结束全部会话")
	closes := rec.closesSnapshot()
	if len(closes) != 1 || closes[0] != (closeRecord{4004, "面板凭据已变更，终端会话已全部结束"}) {
		t.Fatalf("轮换关闭：%+v", closes)
	}
	waitFor(t, func() bool { return f.ticks.stopCount() >= 1 }, "最后一条会话结束后节拍没有停止")
	_ = sess
}

func TestRegistryEpochReadErrorEndsAll(t *testing.T) {
	f := newRegistryFixture(t, false)
	rec := &frameRecorder{}
	f.open(t, rec, "host", f.tag)
	f.ticks.failEpoch()
	f.ticks.fire()
	waitFor(t, func() bool { return f.reg.count() == 0 && f.totalKills() == 1 }, "代次读取失败没有结束会话")
	closes := rec.closesSnapshot()
	if len(closes) != 1 || closes[0] != (closeRecord{4004, "面板凭据无法核验，终端会话已全部结束"}) {
		t.Fatalf("读取失败关闭：%+v", closes)
	}
}

func TestAttachAfterEpochRotationEndsAndRefuses(t *testing.T) {
	f := newRegistryFixture(t, false)
	rec := &frameRecorder{}
	sess, _ := f.open(t, rec, "host", f.tag)
	f.ticks.setEpoch("epoch-2") // 轮询尚未到点
	late := &frameRecorder{}
	sub, _, code, reason := f.reg.attachFor(context.Background(), late, sess.id, 0, f.tag)
	if sub != nil || code != 4004 || reason != TERMINAL_ENDED_REASON {
		t.Fatalf("过期代次的接管未被拒：%v %d %q", sub, code, reason)
	}
	waitFor(t, func() bool { return f.reg.count() == 0 && f.totalKills() == 1 }, "attach 复核没有当场结束会话")
	closes := rec.closesSnapshot()
	if len(closes) != 1 || closes[0] != (closeRecord{4004, "面板凭据已变更，终端会话已全部结束"}) {
		t.Fatalf("既有连接的关闭：%+v", closes)
	}
	if closes := late.closesSnapshot(); len(closes) != 1 || closes[0] != (closeRecord{4004, TERMINAL_ENDED_REASON}) {
		t.Fatalf("接管连接的关闭：%+v", closes)
	}
}

func TestRegistryWatcherStopsWhenIdle(t *testing.T) {
	f := newRegistryFixture(t, false)
	rec := &frameRecorder{}
	sess, _ := f.open(t, rec, "host", f.tag)
	if f.ticks.stopCount() != 0 {
		t.Fatal("有会话时节拍不应停止")
	}
	readsBefore := f.ticks.readCount()
	f.ticks.fire() // 假钟：手动触发一拍，登记簿读一次代次
	waitFor(t, func() bool { return f.ticks.readCount() > readsBefore }, "节拍没有运行")
	sess.end(4004, TERMINAL_ENDED_REASON)
	waitFor(t, func() bool { return f.reg.count() == 0 && f.ticks.stopCount() == 1 }, "空闲后节拍没有停止")
	// 节拍停止后不再读代次。
	time.Sleep(30 * time.Millisecond)
	readsIdle := f.ticks.readCount()
	time.Sleep(20 * time.Millisecond)
	if f.ticks.readCount() != readsIdle {
		t.Fatal("空闲后仍在轮询代次")
	}
	// 再开一条：节拍重启。
	if sub, _, _ := f.reg.open(context.Background(), &frameRecorder{}, f.tag, seam.TerminalTarget{Kind: "host"}, f.spawnFor("host"), nil); sub == nil {
		t.Fatal("重新打开被拒")
	}
	readsReborn := f.ticks.readCount()
	f.ticks.fire()
	waitFor(t, func() bool { return f.ticks.readCount() > readsReborn }, "节拍没有重启")
}

func TestReadyWriteFailureLeavesSessionPumping(t *testing.T) {
	f := newRegistryFixture(t, false)
	rec := &frameRecorder{}
	rec.failText.Store(true)
	sess, opener := f.open(t, rec, "host", f.tag)
	waitDone(t, opener)
	if closes := rec.closesSnapshot(); len(closes) != 1 || closes[0] != (closeRecord{1011, TERMINAL_INTERRUPTED_REASON}) {
		t.Fatalf("ready 写失败后的关闭：%+v", closes)
	}
	want := "打开者离开后的输出"
	f.pty.pushText(want)
	waitFor(t, func() bool {
		_, end := sess.ringOffsets()
		return end == int64(len(want))
	}, "打开者断开后输出泵没有运行")
	next := &frameRecorder{}
	sub, _ := attachSub(t, sess, next, 0, f.tag)
	if got := string(drain(t, sess, sub, next, len(want))); got != want {
		t.Fatalf("接管者没有收到原始输出：%q", got)
	}
}

func TestRegistryCloseReleasesProcessesAndGoroutines(t *testing.T) {
	f := newRegistryFixture(t, true)
	recs := []*frameRecorder{}
	var subs []*subscriber
	for i := 0; i < 3; i++ {
		rec := &frameRecorder{}
		sess, opener := f.open(t, rec, "host", f.tag)
		recs = append(recs, rec)
		subs = append(subs, opener)
		if i == 0 {
			extra := &frameRecorder{}
			sub, _ := attachSub(t, sess, extra, 0, f.tag)
			recs = append(recs, extra)
			subs = append(subs, sub)
		}
		if i == 2 {
			containerRec := &frameRecorder{}
			sess, opener := f.open(t, containerRec, "container", f.tag)
			_ = sess
			recs = append(recs, containerRec)
			subs = append(subs, opener)
		}
	}
	if err := f.reg.Close(shutdownReason, 3*time.Second); err != nil {
		t.Fatalf("Close 返回错误：%v", err)
	}
	if f.reg.count() != 0 || f.totalKills() != 4 {
		// 四条会话（3 本机 + 1 容器）：每条结束时各自 Kill 一次。
		t.Fatalf("Close 后登记簿或进程未回收：%d %d", f.reg.count(), f.totalKills())
	}
	for i, r := range recs {
		if closes := r.closesSnapshot(); len(closes) != 1 || closes[0] != (closeRecord{4004, shutdownReason}) {
			t.Fatalf("第 %d 条连接的关闭：%+v", i, closes)
		}
	}
	for _, sub := range subs {
		select {
		case <-sub.done:
		case <-time.After(3 * time.Second):
			t.Fatal("写出循环没有退出")
		}
	}
	// 再 Close：空登记簿直接返回。
	if err := f.reg.Close(shutdownReason, time.Second); err != nil {
		t.Fatalf("空登记簿 Close：%v", err)
	}
}

// TestKillDisconnectsSubscribersAndKillsOnce 显式结束：全部接管连接以 4004 关闭、
// 进程恰杀一次。
func TestKillDisconnectsSubscribersAndKillsOnce(t *testing.T) {
	f := newRegistryFixture(t, false)
	rec := &frameRecorder{}
	sess, _ := f.open(t, rec, "host", f.tag)
	extra := &frameRecorder{}
	attachSub(t, sess, extra, 0, f.tag)
	if found, err := f.reg.Kill(sess.id); !found || err != nil {
		t.Fatal("Kill 应成功")
	}
	for _, r := range []*frameRecorder{rec, extra} {
		waitFor(t, func() bool {
			closes := r.closesSnapshot()
			return len(closes) == 1 && closes[0] == (closeRecord{4004, TERMINAL_ENDED_REASON})
		}, "订阅者没有被 4004 关闭")
	}
	waitFor(t, func() bool { return f.totalKills() == 1 }, "进程没有恰杀一次")
}

// TestOwnComputedFromLoginTag 列表的 Own 按创建连接的登录会话摘要与请求方摘要比较。
func TestOwnComputedFromLoginTag(t *testing.T) {
	f := newRegistryFixture(t, false)
	creatorTag := seam.TerminalLoginTagOf("login-owner")
	sess, _ := f.open(t, &frameRecorder{}, "host", creatorTag)
	sess.mu.Lock()
	stored := sess.creator
	sess.mu.Unlock()
	if stored != creatorTag {
		t.Fatal("登记簿保存的摘要与 TerminalLoginTagOf(登录会话 ID) 不一致")
	}
	if infos := f.reg.List(seam.TerminalLoginTagOf("login-owner")); len(infos) != 1 || !infos[0].Own {
		t.Fatalf("同一登录的请求方应 own:true：%+v", infos)
	}
	if infos := f.reg.List(seam.TerminalLoginTagOf("login-other")); len(infos) != 1 || infos[0].Own {
		t.Fatalf("其他登录的请求方应 own:false：%+v", infos)
	}
}

// TestCreatorTagNeverStoresOrLeaksLoginId 登记簿只保存摘要：列表 JSON 与会话结构里
// 找不到登录会话 ID 本身。
func TestCreatorTagNeverStoresOrLeaksLoginId(t *testing.T) {
	f := newRegistryFixture(t, false)
	sess, _ := f.open(t, &frameRecorder{}, "host", seam.TerminalLoginTagOf("login-owner"))
	encoded, err := json.Marshal(f.reg.List(seam.TerminalLoginTagOf("login-owner")))
	if err != nil {
		t.Fatal(err)
	}
	if strings.Contains(string(encoded), "login-owner") {
		t.Fatalf("列表 JSON 包含登录会话 ID：%s", encoded)
	}
	sess.mu.Lock()
	digest := append([]byte(nil), sess.creator[:]...)
	sess.mu.Unlock()
	digestOfRaw := seam.TerminalLoginTagOf("login-owner")
	if string(digest) != string(digestOfRaw[:]) {
		t.Fatal("保存的不是登录会话 ID 的 SHA-256 摘要")
	}
	// 登记簿的会话结构没有登录会话 ID 字段：creator 是 [32]byte 摘要，列表投影只有
	// Own 布尔（见上），不存在能反推出原始 ID 的存储。
}

// TestRealTicksStopClosesChannel 回归（复审 资源-2／协议-4）：生产节拍的 Stop 必须让
// watch 的 `for range ticks` 退出——通道关闭即 range 结束，goroutine 不再泄漏。
func TestRealTicksStopClosesChannel(t *testing.T) {
	ticks, stop := realTicks()
	stop()
	select {
	case _, ok := <-ticks:
		if ok {
			t.Fatal("stop 后通道仍在投递")
		}
	case <-time.After(time.Second):
		t.Fatal("stop 后通道未关闭，watch 协程永远阻塞在 range 上")
	}
}

// TestRegistryWatcherGoroutineExits 回归（复审 资源-2）：注入节拍的 stop 关闭通道后，
// watch 协程（正在 range 旧通道）退出，随后 fire 无人消费。
func TestRegistryWatcherGoroutineExits(t *testing.T) {
	f := newRegistryFixture(t, false)
	rec := &frameRecorder{}
	sess, _ := f.open(t, rec, "host", f.tag)
	sess.end(4004, TERMINAL_ENDED_REASON)
	waitFor(t, func() bool { return f.reg.count() == 0 && f.ticks.stopCount() == 1 }, "节拍未停止")
	// stop 关闭节拍通道：watch 协程的 range 必须退出（全协程栈里不再有 Registry.watch）。
	deadline := time.Now().Add(2 * time.Second)
	for time.Now().Before(deadline) {
		buf := make([]byte, 1<<20)
		n := runtime.Stack(buf, true)
		if !strings.Contains(string(buf[:n]), "(*Registry).watch(") {
			return
		}
		time.Sleep(10 * time.Millisecond)
	}
	t.Fatal("watch 协程没有退出（节拍通道未关闭或 range 未结束）")
}

// TestRegistryCloseRefusesLateOpen 回归（复审 资源-3）：Close 清空登记簿之后才拿到锁
// 的 open 不得把新会话登记进来逃脱优雅关闭——连接以 4004「面板正在关闭，终端会话已
// 结束」关闭，登记簿保持为空。
func TestRegistryCloseRefusesLateOpen(t *testing.T) {
	f := newRegistryFixture(t, false)
	rec := &frameRecorder{}
	f.open(t, rec, "host", f.tag)
	if err := f.reg.Close(shutdownReason, 3*time.Second); err != nil {
		t.Fatalf("Close 返回错误：%v", err)
	}
	late := &frameRecorder{}
	sub, code, reason := f.reg.open(context.Background(), late, f.tag, seam.TerminalTarget{Kind: "host"}, seam.TerminalHostDeps{}, nil)
	if sub != nil || code != 4004 || reason != shutdownReason {
		t.Fatalf("关闭后的 open 未被拒：%v %d %q", sub, code, reason)
	}
	if closes := late.closesSnapshot(); len(closes) != 1 || closes[0] != (closeRecord{4004, shutdownReason}) {
		t.Fatalf("关闭后的连接：%+v", closes)
	}
	if f.reg.count() != 0 {
		t.Fatalf("关闭后仍有会话登记：%d", f.reg.count())
	}
}

// TestEpochReadDoesNotHoldRegistryLock 回归（复审 资源-4）：凭据代次读取（磁盘 IO）
// 不得发生在登记簿锁内——open 与 attach 的代次读取阻塞期间，其他会话操作仍可拿到
// r.mu。每个子测试独立建登记簿：第 1 次读是夹具 open，第 2 次读是待测操作，让它阻塞。
func TestEpochReadDoesNotHoldRegistryLock(t *testing.T) {
	newProbeRegistry := func(t *testing.T, started, release chan struct{}) *Registry {
		t.Helper()
		clk := newFakeClock()
		var calls int32
		epoch := func() (string, error) {
			if atomic.AddInt32(&calls, 1) >= 2 {
				close(started)
				<-release
			}
			return "epoch-1", nil
		}
		p := newFakePty()
		reg, _ := NewRegistry(RegistryDeps{
			Host: seam.TerminalHostDeps{SpawnPty: func(context.Context, seam.ShellSessionSpec, seam.TerminalIdentity) (seam.PtyProcess, error) {
				return p, nil
			}},
			HostIdentity: func() seam.TerminalIdentity {
				return seam.TerminalIdentity{User: "root", HostLabel: "host", HomeDir: "/root"}
			},
			NewTimer: clk.NewTimer,
			Ticks:    func() (<-chan time.Time, func()) { ch := make(chan time.Time); return ch, func() { close(ch) } },
			Now:      clockNow(clk),
			Epoch:    epoch,
		})
		t.Cleanup(func() { _ = reg.Close(shutdownReason, 3*time.Second) })
		return reg
	}
	tag := seam.TerminalLoginTagOf("login-owner")
	assertLockFreeWhileEpochReadBlocked := func(t *testing.T, reg *Registry, started, release chan struct{}, op func()) {
		t.Helper()
		done := make(chan struct{})
		go func() {
			defer close(done)
			op()
		}()
		select {
		case <-started: // 待测操作的代次读取已开始
		case <-time.After(2 * time.Second):
			close(release)
			t.Fatal("待测操作未读取凭据代次")
		}
		free := false
		deadline := time.Now().Add(2 * time.Second)
		for time.Now().Before(deadline) {
			if reg.mu.TryLock() {
				reg.mu.Unlock()
				free = true
				break
			}
			time.Sleep(5 * time.Millisecond)
		}
		close(release)
		<-done
		if !free {
			t.Fatal("代次读取占住了登记簿锁")
		}
	}

	t.Run("attach", func(t *testing.T) {
		started, release := make(chan struct{}), make(chan struct{})
		reg := newProbeRegistry(t, started, release)
		if sub, _, _ := reg.open(context.Background(), &frameRecorder{}, tag, seam.TerminalTarget{Kind: "host"}, seam.TerminalHostDeps{}, nil); sub == nil {
			t.Fatal("首条 open 被拒")
		}
		assertLockFreeWhileEpochReadBlocked(t, reg, started, release, func() {
			reg.attachFor(context.Background(), &frameRecorder{}, "missing-session", 0, tag)
		})
	})

	t.Run("open", func(t *testing.T) {
		started, release := make(chan struct{}), make(chan struct{})
		reg := newProbeRegistry(t, started, release)
		if sub, _, _ := reg.open(context.Background(), &frameRecorder{}, tag, seam.TerminalTarget{Kind: "host"}, seam.TerminalHostDeps{}, nil); sub == nil {
			t.Fatal("首条 open 被拒")
		}
		assertLockFreeWhileEpochReadBlocked(t, reg, started, release, func() {
			reg.open(context.Background(), &frameRecorder{}, tag, seam.TerminalTarget{Kind: "host"}, seam.TerminalHostDeps{}, nil)
		})
	})
}
