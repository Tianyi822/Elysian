package terminals

import (
	"context"
	"errors"
	"fmt"
	"net/http"
	"sort"
	"sync"
	"time"

	"elysian/server/internal/seam"
	"elysian/server/internal/shared"
	"elysian/server/internal/shared/randomid"
)

// 固定中文原因（规格 4.3／7）。
const (
	shutdownReason          = "面板正在关闭，终端会话已结束"
	epochChangedReason      = "面板凭据已变更，终端会话已全部结束"
	epochUnverifiableReason = "面板凭据无法核验，终端会话已全部结束"
	epochUnverifiableOpen   = "面板凭据不可用，无法建立终端会话"
	attachInvalidReason     = "终端接管请求无效"
	invalidTargetReason     = "终端打开目标无效"
	containerUnavailable    = "容器终端启动依赖未装配"
)

// RegistryDeps 登记簿装配入参；零值字段取生产缺省（测试按需注入假钟与节拍）。
type RegistryDeps struct {
	Epoch        seam.TerminalEpoch                // nil 视为恒为 "none"（测试注入）
	HostMax      int                               // 本机会话上限
	ContainerMax int                               // 全部容器合计上限
	Host         seam.TerminalHostDeps             // 生产传 newHostDeps()
	HostIdentity func() seam.TerminalIdentity      // 生产传 resolveHostIdentity
	NewTimer     func(time.Duration) termTimer     // 握手与停滞计时，测试注入假钟
	Ticks        func() (<-chan time.Time, func()) // 凭据代次轮询节拍，测试注入
	Now          func() time.Time
	Logs         seam.Logs
}

// Registry 终端会话登记簿：会话 ID → 会话，本机会话与容器会话都在其中。会话归属面板
// 唯一管理员身份；登录会话只决定「谁能连上来」，撤销表关闭的是接管连接，登记簿只在
// 结束条件（显式结束、凭据代次轮换、面板关闭、PTY 故障、进程退出）下结束会话。
type Registry struct {
	deps      RegistryDeps
	clk       clock
	epoch     func() (string, error)
	now       func() time.Time
	epochMu   sync.Mutex // 串行化凭据读取及其登记结果，磁盘读取期间不持有 mu。
	mu        sync.Mutex
	sessions  map[string]*session
	closed    bool
	ticks     <-chan time.Time
	stopTicks func()
}

// NewRegistry 创建登记簿与其连接胶水工厂。装配层把 kit 同时交给 terminals 路由（host
// 目标）与 docker 域（container 目标），把 *Registry 交给 terminals 路由（列出、结束）
// 与 Runtime.Close（优雅退出）。
func NewRegistry(deps RegistryDeps) (*Registry, seam.TerminalKit) {
	if deps.Epoch == nil {
		deps.Epoch = func() (string, error) { return "none", nil }
	}
	if deps.HostMax <= 0 {
		deps.HostMax = TERMINAL_MAX_SESSIONS
	}
	if deps.ContainerMax <= 0 {
		deps.ContainerMax = TERMINAL_MAX_SESSIONS
	}
	if deps.Host.SpawnPty == nil {
		deps.Host = newHostDeps()
	}
	if deps.HostIdentity == nil {
		deps.HostIdentity = resolveHostIdentity
	}
	if deps.NewTimer == nil {
		real := realClock{}
		deps.NewTimer = real.NewTimer
	}
	if deps.Ticks == nil {
		deps.Ticks = realTicks
	}
	if deps.Now == nil {
		deps.Now = time.Now
	}
	reg := &Registry{deps: deps, clk: clockFunc(deps.NewTimer), epoch: deps.Epoch, now: deps.Now, sessions: map[string]*session{}}
	return reg, kit{reg}
}

// realTicks 生产节拍：停止时关闭投递通道，使登记簿的轮询协程退出。
func realTicks() (<-chan time.Time, func()) {
	ticker := time.NewTicker(time.Second)
	ticks := make(chan time.Time)
	stop := make(chan struct{})
	go func() {
		defer close(ticks)
		defer ticker.Stop()
		for {
			select {
			case <-stop:
				return
			case tick := <-ticker.C:
				select {
				case ticks <- tick:
				case <-stop:
					return
				}
			}
		}
	}()
	return ticks, func() { close(stop) }
}

// clockFunc 由 NewTimer 函数拼出的 clock（会话机只需要定时器）。
type clockFunc func(time.Duration) termTimer

func (f clockFunc) NewTimer(d time.Duration) termTimer { return f(d) }

// kit seam.TerminalKit 实现：host 目标缺省用登记簿的本机启动依赖。
type kit struct{ reg *Registry }

func (k kit) NewConnEvents(ctx context.Context, target seam.TerminalTarget, spawn seam.TerminalHostDeps,
	identity func() seam.TerminalIdentity, revocation seam.SessionConnections, sessionID string) seam.TerminalConnEvents {
	return newConnEvents(ctx, k.reg, target, spawn, identity, revocation, sessionID)
}

// open 首帧 open：读取凭据代次，在登记簿锁内判定上限并登记会话。失败的 open
// 不留任何登记；打开者随即成为输入连接，ready 由会话在进程就绪时写出。
func (r *Registry) open(ctx context.Context, events sessionEvents, creator loginTag, target seam.TerminalTarget,
	spawn seam.TerminalHostDeps, identity func() seam.TerminalIdentity) (*subscriber, int, string) {
	sess, opener, code, reason := func() (*session, *subscriber, int, string) {
		kind := target.Kind
		var limit int
		switch {
		case kind == "host":
			limit = r.deps.HostMax
			if spawn.SpawnPty == nil {
				spawn = r.deps.Host
			}
			if identity == nil {
				identity = r.deps.HostIdentity
			}
		case kind == "container" && target.ContainerID != "":
			limit = r.deps.ContainerMax
			if spawn.SpawnPty == nil || identity == nil {
				return nil, nil, 1011, containerUnavailable
			}
		default:
			return nil, nil, 1008, invalidTargetReason
		}
		resolvedIdentity := identity()
		r.epochMu.Lock()
		defer r.epochMu.Unlock()
		epoch, err := r.epoch()
		authorized := err == nil && seam.TerminalAuthorized(ctx, epoch)
		r.mu.Lock()
		defer r.mu.Unlock()
		if r.closed {
			return nil, nil, 4004, shutdownReason
		}
		if err != nil {
			return nil, nil, 1011, epochUnverifiableOpen
		}
		if !authorized || ctx.Err() != nil {
			return nil, nil, seam.SessionRevokedCloseCode, seam.SessionRevokedCloseReason
		}
		count := 0
		for _, sess := range r.sessions {
			if sess.kind == kind {
				count++
			}
		}
		if count >= limit {
			return nil, nil, 1008, TERMINAL_LIMIT_REASON
		}
		sess := newSession(randomid.UUIDv4(), spawn, resolvedIdentity, r.clk, creator, kind, target.ContainerID, epoch, r.now)
		// 打开者是第一个订阅者，随即持有输入权；ready 由会话在进程就绪时写出。
		opener := sess.registerLocked(ctx, events, creator)
		sess.opener = opener
		opener.ownsInput = true
		sess.inputHolder = opener
		sess.onEnded = func() { r.remove(sess) }
		r.sessions[sess.id] = sess
		r.ensureWatcherLocked()
		return sess, opener, 0, ""
	}()
	if sess == nil {
		// 拒绝在登记簿锁之外关闭连接：失败的 open 不留任何登记。
		events.close(code, reason)
		return nil, code, reason
	}
	go opener.writeLoop()
	go sess.start()
	return opener, 0, ""
}

// attachFor 首帧 attach：接管既有会话。除轮询外每次 attach 再读一次代次——目标会话的
// 代次已过期就当场结束它并回 4004，堵住「代次已轮换、轮询尚未到点」这 1 秒内的新接管；
// 读取失败按保守口径结束全部会话。
func (r *Registry) attachFor(ctx context.Context, events sessionEvents, id string, offset int64, tag loginTag) (*subscriber, *frameAttached, int, string) {
	sess, code, reason := r.attachmentTarget(ctx, id)
	if sess == nil {
		events.close(code, reason)
		return nil, nil, code, reason
	}
	sub, frame, code, reason := sess.attach(events, attachOptions{ctx: ctx, offset: offset, tag: tag})
	if sub != nil && r.deps.Logs != nil {
		// attach 成功后显式记录：目标「本机」或「容器 {id}」，不含会话 ID（升级后没有
		// 供该操作记录的 HTTP 响应）。
		target := "本机"
		if sess.kind == "container" {
			target = "容器 " + sess.containerID
		}
		r.deps.Logs.RecordOperation(seam.OperationRecord{
			Category: "terminals",
			Action:   "接管终端会话",
			Target:   &target,
			Result:   "success",
			Method:   http.MethodGet,
			Path:     shared.TerminalMount + "/ws",
		})
	}
	return sub, frame, code, reason
}

func (r *Registry) attachmentTarget(ctx context.Context, id string) (*session, int, string) {
	r.epochMu.Lock()
	defer r.epochMu.Unlock()
	epoch, err := r.epoch()
	authorized := err == nil && seam.TerminalAuthorized(ctx, epoch)
	r.mu.Lock()
	defer r.mu.Unlock()
	if err != nil {
		for _, sess := range r.sessions {
			if sess.markEnding(4004, epochUnverifiableReason) {
				sess.reapInBackground()
			}
		}
		return nil, 4004, TERMINAL_ENDED_REASON
	}
	if !authorized || ctx.Err() != nil {
		return nil, seam.SessionRevokedCloseCode, seam.SessionRevokedCloseReason
	}
	sess := r.sessions[id]
	if sess == nil || r.closed {
		return nil, 4004, TERMINAL_ENDED_REASON
	}
	if sess.epoch != epoch {
		if sess.markEnding(4004, epochChangedReason) {
			sess.reapInBackground()
		}
		return nil, 4004, TERMINAL_ENDED_REASON
	}
	return sess, 0, ""
}

// Kill isolates the session immediately. It keeps the slot until cleanup is confirmed.
func (r *Registry) Kill(id string) (bool, error) {
	r.mu.Lock()
	sess := r.sessions[id]
	if sess != nil {
		sess.markEnding(4004, TERMINAL_ENDED_REASON)
	}
	r.mu.Unlock()
	if sess == nil {
		return false, nil
	}
	select {
	case <-sess.spawnDone:
		return true, sess.end(4004, TERMINAL_ENDED_REASON)
	default:
		sess.reapInBackground()
		return true, errors.New("终端进程仍在收尾")
	}
}

// List 列出全部会话，Own 按请求方的登录会话摘要计算；按创建时间排序保证列表稳定。
func (r *Registry) List(requester seam.TerminalLoginTag) []seam.TerminalSessionInfo {
	r.mu.Lock()
	infos := make([]seam.TerminalSessionInfo, 0, len(r.sessions))
	for _, sess := range r.sessions {
		sess.mu.Lock()
		if sess.ending || sess.exited {
			sess.mu.Unlock()
			continue
		}
		infos = append(infos, seam.TerminalSessionInfo{
			ID: sess.id, Kind: sess.kind, User: sess.identity.User, HostLabel: sess.identity.HostLabel,
			ContainerID: sess.containerID, CreatedAt: sess.createdAt, LastActivityAt: sess.lastActivityAt,
			Cols: sess.target[0], Rows: sess.target[1], Attached: len(sess.subs), Starting: !sess.ready,
			Own: sess.creator == requester,
		})
		sess.mu.Unlock()
	}
	r.mu.Unlock()
	sort.Slice(infos, func(i, j int) bool { return infos[i].CreatedAt < infos[j].CreatedAt })
	return infos
}

// Close 面板优雅退出：先在锁内把全部会话移出登记簿、把订阅者标记为关闭，再在锁外逐个
// 关闭接管连接并 Kill，最多等待 wait；超时如实返回错误，不阻塞其余关闭函数。
func (r *Registry) Close(reason string, wait time.Duration) error {
	r.mu.Lock()
	r.closed = true
	sessions := make([]*session, 0, len(r.sessions))
	for _, sess := range r.sessions {
		sess.markEnding(4004, reason)
		sessions = append(sessions, sess)
	}
	r.stopWatcherLocked()
	r.mu.Unlock()
	results := make(chan error, len(sessions))
	for _, sess := range sessions {
		go func() { results <- sess.end(4004, reason) }()
	}
	if wait <= 0 {
		return nil
	}
	timer := time.NewTimer(wait)
	defer timer.Stop()
	var failures int
	for range sessions {
		select {
		case err := <-results:
			if err != nil {
				failures++
			}
		case <-timer.C:
			return fmt.Errorf("终端会话清理超时（等待 %s），共 %d 条", wait, len(sessions))
		}
	}
	if failures > 0 {
		return fmt.Errorf("%d 条终端会话的进程回收未确认", failures)
	}
	return nil
}

// remove 会话结束路径的回调：从登记簿移除，最后一条会话结束后节拍停止。
func (r *Registry) remove(sess *session) {
	r.mu.Lock()
	delete(r.sessions, sess.id)
	if len(r.sessions) == 0 {
		r.stopWatcherLocked()
	}
	r.mu.Unlock()
}

// ensureWatcherLocked 登记簿里出现第一条会话时启动节拍；调用方持锁。
func (r *Registry) ensureWatcherLocked() {
	if r.ticks != nil {
		return
	}
	ticks, stop := r.deps.Ticks()
	r.ticks, r.stopTicks = ticks, stop
	go r.watch(ticks)
}

// stopWatcherLocked 最后一条会话结束后节拍停止，没有会话时不轮询；调用方持锁。
func (r *Registry) stopWatcherLocked() {
	if r.stopTicks == nil {
		return
	}
	r.stopTicks()
	r.stopTicks = nil
	r.ticks = nil
}

// watch 每秒读一次凭据代次：与某条会话创建时记录的代次不同即结束该会话；读取失败
// 结束全部会话（面板内的改密、改用户名因此比连接层晚至多 1 秒生效——连接本身仍由
// RevokeAll 立即断开；CLI resetpwd 与凭据文件损坏在同一节拍内被发现）。
func (r *Registry) watch(ticks <-chan time.Time) {
	for range ticks {
		r.checkEpoch(ticks)
	}
}

func (r *Registry) checkEpoch(ticks <-chan time.Time) {
	r.epochMu.Lock()
	defer r.epochMu.Unlock()
	epoch, err := r.epoch()
	r.mu.Lock()
	defer r.mu.Unlock()
	if r.ticks != ticks {
		return
	}
	for _, sess := range r.sessions {
		switch {
		case err != nil:
			sess.markEnding(4004, epochUnverifiableReason)
		case sess.epoch != epoch:
			sess.markEnding(4004, epochChangedReason)
		default:
			sess.mu.Lock()
			pending := sess.ending || sess.exited
			sess.mu.Unlock()
			if !pending {
				continue
			}
		}
		sess.reapInBackground()
	}
}

func (sess *session) reapInBackground() {
	if !sess.reapMu.TryLock() {
		return
	}
	go func() {
		defer sess.reapMu.Unlock()
		_ = sess.finishEnd()
	}()
}

var _ seam.TerminalSessions = (*Registry)(nil)
