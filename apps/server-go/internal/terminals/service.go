package terminals

import (
	"bytes"
	"context"
	"io"
	"sync"
	"time"

	"elysian/server/internal/applog"
	"elysian/server/internal/seam"
)

// loginTag 与 loginTagOf 即 seam 的登录会话摘要：登记簿只保存与比较摘要，不保存登录
// 会话 ID 本身（它是 bearer 凭据，不进响应与日志）。
type loginTag = seam.TerminalLoginTag

func loginTagOf(loginSessionID string) loginTag { return seam.TerminalLoginTagOf(loginSessionID) }

// sessionEvents 一条接管连接的写出出口。sendFrame／sendData 返回 false 表示这次写出失败，
// 会话机据此只注销这一个订阅者；close 一律在会话锁之外调用。
type sessionEvents interface {
	sendFrame(terminalFrame) bool
	sendData([]byte) bool
	close(int, string)
}

// subscriber 一条接管连接在会话上的从属对象：断开只是离开，不改变会话状态。
type subscriber struct {
	s      *session
	events sessionEvents
	ctx    context.Context
	tag    loginTag
	done   chan struct{} // 写出循环退出时关闭

	// 以下字段由会话锁保护。
	streaming     bool // 首帧（与前缀）是否已写出：在此之前不发数据、控制帧与 exit 帧
	closed        bool
	sent          int64           // 已推送到的流偏移
	acked         int64           // 已被确认的流偏移
	replayEnd     int64           // 重放截止位置，实时数据另发一帧
	prefixPending int             // 前缀待确认量
	control       []terminalFrame // 有界控制队列：peers、resized、control、pong
	stall         termTimer       // 未确认量停在上限时的停滞计时
	stallWake     chan struct{}
	ownsInput     bool // 是否持有输入权
	queued        int  // 已排队（含在途）尚未写进 PTY 的输入字节数
}

// outstandingLocked 未确认量 = (sent − acked) + 前缀待确认量；调用方持会话锁。
func (sub *subscriber) outstandingLocked() int64 {
	return sub.sent - sub.acked + int64(sub.prefixPending)
}

type inputChunk struct {
	data []byte
	sub  *subscriber
}

// session 一条终端会话：进程、输出环形缓冲与若干订阅者。会话归属面板唯一管理员身份，
// 在创建时记下创建连接的登录会话摘要与凭据代次；会话的生死由结束路径决定，订阅者的
// 增减只影响它们自己。
type session struct {
	id             string
	host           seam.TerminalHostDeps
	identity       seam.TerminalIdentity
	clk            clock
	ctx            context.Context
	cancel         context.CancelFunc
	onEnded        func()
	creator        loginTag // 创建它的登录会话摘要
	kind           string   // "host" | "container"
	containerID    string   // 仅容器会话：打开时路径里的容器标识
	epoch          string   // 创建时的凭据代次；attach 复核与登记簿轮询各比对一次
	createdAt      int64    // epoch 毫秒
	lastActivityAt int64    // 最后一次输入或输出，epoch 毫秒
	now            func() time.Time

	sizeMu sync.Mutex // 尺寸锁：串行化目标尺寸的应用，与会话锁分开
	mu     sync.Mutex
	cond   *sync.Cond // 唤醒订阅者写出循环与输入写入协程

	opener  *subscriber
	subs    []*subscriber // 按接入次序
	ring    *replayRing
	tracker *lagTracker

	proc      seam.PtyProcess
	spawnDone chan struct{}
	ready     bool
	ending    bool // 已判定结束（PTY 故障、显式结束、面板关闭），正在回收
	exited    bool // 输出流结束并取得退出码：订阅者收齐尾部后以 1000 关闭
	exitCode  int
	endOffset int64 // 结束时刻的流末端

	target   [2]int // 目标尺寸：任何连接的 resize 随时更新，starting 期间也一样记下
	ptySize  [2]int // PTY 实际尺寸：最近一次成功 Resize 的值
	ptySized bool

	inputHolder *subscriber // 输入连接，至多一条
	inputQ      []inputChunk
	inputBytes  int

	closingSubs []*subscriber
	closeCode   int
	closeReason string
	reapMu      sync.Mutex
	reaped      bool
}

// newSession 创建会话：环形缓冲与滞后跟踪器在会话创建时一次分配、结束时释放；身份在
// 打开时解析一次，starting 期间的列表与 attached 都用同一份。
func newSession(id string, host seam.TerminalHostDeps, identity seam.TerminalIdentity, clk clock,
	creator loginTag, kind, containerID, epoch string, now func() time.Time) *session {
	ctx, cancel := context.WithCancel(context.Background())
	ts := now().UnixMilli()
	sess := &session{
		id: id, host: host, identity: identity, clk: clk, creator: creator,
		kind: kind, containerID: containerID, epoch: epoch,
		createdAt: ts, lastActivityAt: ts, now: now,
		ctx: ctx, cancel: cancel, spawnDone: make(chan struct{}),
		ring: newReplayRing(nil), target: [2]int{TERMINAL_COLS, TERMINAL_ROWS},
	}
	tracker := newLagTracker()
	sess.ring.onEvict = tracker.feed
	sess.tracker = tracker
	sess.cond = sync.NewCond(&sess.mu)
	return sess
}

// has 该订阅者是否仍在这条会话的订阅者表上。
func (s *session) has(sub *subscriber) bool {
	s.mu.Lock()
	defer s.mu.Unlock()
	for _, cand := range s.subs {
		if cand == sub {
			return true
		}
	}
	return false
}

// canControlLocked checks whether this connection may change the PTY.
func (sub *subscriber) canControlLocked() bool {
	s := sub.s
	return !sub.closed && sub.ctx.Err() == nil && !s.ending && !s.exited && s.inputHolder == sub
}

func (s *session) registerLocked(ctx context.Context, events sessionEvents, tag loginTag) *subscriber {
	sub := &subscriber{s: s, events: events, ctx: ctx, tag: tag, done: make(chan struct{})}
	s.subs = append(s.subs, sub)
	return sub
}

func (s *session) spawn() (seam.PtyProcess, error) {
	defer close(s.spawnDone)
	if err := s.ctx.Err(); err != nil {
		return nil, err
	}
	proc, err := s.host.SpawnPty(s.ctx, seam.ShellSessionSpec{Env: buildPtyEnv(s.identity.HomeDir, nil)}, s.identity)
	s.mu.Lock()
	s.proc = proc
	s.mu.Unlock()
	return proc, err
}

// start 建立进程、应用目标尺寸、发送 ready，随后运行输出泵。
func (s *session) start() {
	defer func() {
		if recovered := recover(); recovered != nil {
			applog.Default().RecoveredPanic("终端启动进程", recovered)
			s.fail(1011, "终端进程异常")
		}
	}()
	proc, err := s.spawn()
	if s.ctx.Err() != nil {
		return
	}
	if err != nil {
		s.fail(1011, "终端进程启动失败")
		return
	}
	// 应用目标尺寸（含 starting 期间记下的 resize），取代固定的 100×30；这一次失败属于
	// 进程建立失败。
	s.sizeMu.Lock()
	err = s.applyTargetSize()
	s.sizeMu.Unlock()
	if err != nil {
		s.fail(1011, "终端进程启动失败")
		return
	}
	if pending, ok := proc.(seam.TerminalReadyProcess); ok {
		if err := pending.WaitReady(s.ctx); err != nil {
			if s.ctx.Err() == nil {
				s.fail(1011, "终端进程启动失败")
			}
			return
		}
	}
	s.announceReady()
	s.mu.Lock()
	if s.ending {
		s.mu.Unlock()
		return
	}
	s.ready = true
	s.cond.Broadcast()
	go s.writeInput(proc)
	s.mu.Unlock()
	s.pump(proc)
}

// announceReady 进程就绪：把 ready 写给打开者，写出成功后才把打开者置为 streaming，
// 输出泵随后才启动，所以数据永远排在 ready 之后。ready 写失败只注销打开者这条连接，
// 会话按「打开者已离开」保留。
func (s *session) announceReady() {
	s.mu.Lock()
	opener := s.opener
	if s.ending || opener.closed {
		s.mu.Unlock()
		return
	}
	ready := frameReady{
		Type: "ready", Protocol: terminalProtocol,
		Session: frameSession{ID: s.id, Kind: s.kind, User: s.identity.User, HostLabel: s.identity.HostLabel, ContainerID: s.containerID},
		Cols:    s.target[0], Rows: s.target[1], Attached: len(s.subs),
		Input: true, Own: true,
	}
	s.mu.Unlock()
	if !opener.events.sendFrame(ready) {
		s.detach(opener, 1011, TERMINAL_INTERRUPTED_REASON)
		return
	}
	s.mu.Lock()
	defer s.mu.Unlock()
	if !s.ending && !opener.closed {
		opener.streaming = true
		s.cond.Broadcast()
	}
}

// pump 只做一件事：从 PTY 读到多少就写进环形缓冲多少，永不等待任何接管连接的确认。
// 没有接管连接时照常运行，长任务不会因为浏览器离开而被内核 PTY 缓冲堵住。缓冲里存的
// 始终是原始字节，不丢弃、不改写转义序列或被切开的 UTF-8 字节。
func (s *session) pump(proc seam.PtyProcess) {
	reader := proc.Stdout()
	buf := make([]byte, TERMINAL_DATA_MAX_BYTES)
	for {
		n, err := reader.Read(buf)
		if n > 0 {
			s.mu.Lock()
			if s.ending {
				s.mu.Unlock()
				return
			}
			s.ring.write(buf[:n])
			s.lastActivityAt = s.now().UnixMilli()
			s.cond.Broadcast()
			s.mu.Unlock()
		}
		if err != nil {
			break
		}
	}
	var code int
	select {
	case code = <-proc.Exited():
	case <-s.ctx.Done():
		return
	}
	s.mu.Lock()
	if s.ending {
		s.mu.Unlock()
		return
	}
	s.exited, s.exitCode, s.endOffset = true, code, s.ring.end
	s.dropInputLocked()
	s.cond.Broadcast()
	s.mu.Unlock()
	s.reapMu.Lock()
	defer s.reapMu.Unlock()
	_ = s.reap()
}

// writeInput 唯一的输入写入协程：进程就绪后把会话 FIFO 队列里的块按序写进 PTY。
// 原始按键经有界写入，阻塞的进程拖不住 WebSocket 读循环接受确认与取消。
func (s *session) writeInput(proc seam.PtyProcess) {
	defer func() {
		if recovered := recover(); recovered != nil {
			applog.Default().RecoveredPanic("终端写入进程", recovered)
			s.fail(1011, "终端输入写入失败")
		}
	}()
	for {
		s.mu.Lock()
		for len(s.inputQ) == 0 && !s.ending && !s.exited {
			s.cond.Wait()
		}
		if s.ending || s.exited {
			s.mu.Unlock()
			return
		}
		chunk := s.inputQ[0]
		s.inputQ[0] = inputChunk{}
		s.inputQ = s.inputQ[1:]
		if !chunk.sub.canControlLocked() {
			s.inputBytes -= len(chunk.data)
			chunk.sub.queued -= len(chunk.data)
			s.mu.Unlock()
			continue
		}
		s.mu.Unlock()
		if _, err := io.Copy(proc, bytes.NewReader(chunk.data)); err != nil {
			s.fail(1011, "终端输入写入失败")
			return
		}
		s.mu.Lock()
		s.inputBytes -= len(chunk.data)
		chunk.sub.queued -= len(chunk.data)
		s.mu.Unlock()
	}
}

// writeLoop 这个订阅者自己的写出循环：写给这条连接的一切帧（接管路径的前导之外）都
// 由它发出，且在会话锁之外写出。每轮先发一条控制帧再处理数据，控制帧不会被确认窗口
// 挡住。任何退出路径都关闭 done。
func (sub *subscriber) writeLoop() {
	defer close(sub.done)
	defer func() {
		// 写出循环里的异常让会话状态不再可信：按内部异常结束会话。
		if recovered := recover(); recovered != nil {
			applog.Default().RecoveredPanic("终端订阅者写出", recovered)
			sub.s.fail(1011, "终端会话建立失败")
		}
	}()
	s := sub.s
	for {
		s.mu.Lock()
		if sub.closed {
			s.mu.Unlock()
			return
		}
		if !sub.streaming {
			s.cond.Wait()
			s.mu.Unlock()
			continue
		}
		if len(sub.control) > 0 {
			frame := sub.control[0]
			sub.control = sub.control[1:]
			s.mu.Unlock()
			if !sub.events.sendFrame(frame) {
				s.detach(sub, 1011, TERMINAL_INTERRUPTED_REASON)
				return
			}
			continue
		}
		if s.ring.base > sub.sent {
			s.mu.Unlock()
			s.detach(sub, 4001, TERMINAL_STALL_REASON)
			return
		}
		limit := s.ring.end
		if s.exited {
			limit = s.endOffset
		}
		if sub.sent == limit {
			if s.exited {
				code := s.exitCode
				s.mu.Unlock()
				if !sub.events.sendFrame(frameExit{Type: "exit", ExitCode: code}) {
					s.detach(sub, 1011, TERMINAL_INTERRUPTED_REASON)
					return
				}
				sub.events.close(1000, "")
				s.unsubscribe(sub)
				return
			}
			s.cond.Wait()
			s.mu.Unlock()
			continue
		}
		if sub.outstandingLocked() >= TERMINAL_CREDIT_BYTES {
			s.cond.Wait()
			s.mu.Unlock()
			continue
		}
		n := min(int64(TERMINAL_DATA_MAX_BYTES), limit-sub.sent, TERMINAL_CREDIT_BYTES-sub.outstandingLocked())
		if sub.sent < sub.replayEnd {
			n = min(n, sub.replayEnd-sub.sent)
		}
		data, _ := s.ring.snapshot(sub.sent, int(n))
		sub.sent += int64(len(data))
		if sub.outstandingLocked() >= TERMINAL_CREDIT_BYTES {
			s.armStallLocked(sub)
		}
		s.mu.Unlock()
		if !sub.events.sendData(data) {
			s.detach(sub, 1011, TERMINAL_INTERRUPTED_REASON)
			return
		}
	}
}

// unsubscribe 注销一个订阅者——连接断开、被服务端关闭、写出失败都只走这里：会话锁内置
// closed、撤销停滞计时、把它移出订阅者表、丢弃它仍在输入队列里的块并 Broadcast 唤醒
// 写出循环，随后处理输入权移交与 peers 通知。不关闭连接，永不结束会话。
func (s *session) unsubscribe(sub *subscriber) {
	s.mu.Lock()
	s.removeLocked(sub)
	overflow := s.afterRemoveLocked(sub)
	s.mu.Unlock()
	s.dropOverflow(overflow)
}

// detach 注销订阅者并以 code／reason 关闭它的连接；关闭在会话锁之外。
func (s *session) detach(sub *subscriber, code int, reason string) {
	s.unsubscribe(sub)
	sub.events.close(code, reason)
}

// removeLocked 标记订阅者关闭并移出订阅者表。调用方持会话锁。
func (s *session) removeLocked(sub *subscriber) {
	if sub.closed {
		return
	}
	sub.closed = true
	s.disarmStallLocked(sub)
	// 它仍在队列里的块由写入协程跳过，排队量立即从总量中扣除；在途的一块等写入结束再扣。
	kept := s.inputQ[:0]
	for _, chunk := range s.inputQ {
		if chunk.sub == sub {
			s.inputBytes -= len(chunk.data)
			sub.queued -= len(chunk.data)
			continue
		}
		kept = append(kept, chunk)
	}
	s.inputQ = kept
	for i, cand := range s.subs {
		if cand == sub {
			s.subs = append(s.subs[:i], s.subs[i+1:]...)
			break
		}
	}
	s.cond.Broadcast()
}

// afterRemoveLocked 订阅者离开后的收尾：它若持有输入权，移交给最近接入的、本次登录创建
// 的其余连接（没有则空置；非本次登录创建的连接不接手），并向其余连接扇出 peers。
// 返回因控制队列已满而须断开的连接。调用方持会话锁。
func (s *session) afterRemoveLocked(sub *subscriber) []*subscriber {
	var overflow []*subscriber
	if s.inputHolder == sub {
		s.inputHolder = nil
		sub.ownsInput = false
		for i := len(s.subs) - 1; i >= 0; i-- {
			if cand := s.subs[i]; cand.tag == s.creator && cand.ctx.Err() == nil {
				s.inputHolder = cand
				cand.ownsInput = true
				if s.enqueueControlLocked(cand, claimGrantedFrame) {
					overflow = append(overflow, cand)
				}
				break
			}
		}
	}
	if len(s.subs) > 0 && !s.ending {
		overflow = append(overflow, s.notifyPeersLocked(nil)...)
	}
	return overflow
}

// enqueueControlLocked 把一帧控制帧放进订阅者的有界队列：入队不阻塞，队满返回 true，
// 由调用方在锁外以 4001 断开这条连接（队满说明它的写出已卡在传输层的写出时限里）。
func (s *session) enqueueControlLocked(sub *subscriber, frame terminalFrame) bool {
	if sub.closed {
		return false
	}
	if len(sub.control) >= TERMINAL_CONTROL_QUEUE {
		return true
	}
	sub.control = append(sub.control, frame)
	s.cond.Broadcast()
	return false
}

// notifyPeersLocked 向除 except 之外的订阅者扇出 peers；返回因队满须断开的连接。
func (s *session) notifyPeersLocked(except *subscriber) []*subscriber {
	var overflow []*subscriber
	for _, cand := range s.subs {
		if cand != except && s.enqueueControlLocked(cand, framePeers{Type: "peers", Attached: len(s.subs)}) {
			overflow = append(overflow, cand)
		}
	}
	return overflow
}

// dropOverflow 断开控制队列已满的连接。
func (s *session) dropOverflow(overflow []*subscriber) {
	for _, sub := range overflow {
		s.mu.Lock()
		closed := sub.closed
		s.mu.Unlock()
		if !closed {
			s.detach(sub, 4001, TERMINAL_STALL_REASON)
		}
	}
}

// armStallLocked 未确认量到达上限：武装停滞计时，停在上限满 30 秒就以 4001 断开这条连接。
// 调用方持会话锁。
func (s *session) armStallLocked(sub *subscriber) {
	if sub.stall != nil {
		return
	}
	timer := s.clk.NewTimer(TERMINAL_STALL_TIMEOUT)
	wake := make(chan struct{})
	sub.stall, sub.stallWake = timer, wake
	go func() {
		select {
		case <-timer.C():
		case <-wake:
			return
		}
		s.mu.Lock()
		current := !sub.closed && sub.stall == timer && sub.outstandingLocked() >= TERMINAL_CREDIT_BYTES
		s.mu.Unlock()
		if current {
			s.detach(sub, 4001, TERMINAL_STALL_REASON)
		}
	}()
}

// disarmStallLocked 撤销停滞计时；调用方持会话锁。
func (s *session) disarmStallLocked(sub *subscriber) {
	if sub.stall == nil {
		return
	}
	sub.stall.Stop()
	close(sub.stallWake)
	sub.stall = nil
}

// dropInputLocked 丢弃全部排队输入（会话结束）；调用方持会话锁。
func (s *session) dropInputLocked() {
	for _, chunk := range s.inputQ {
		s.inputBytes -= len(chunk.data)
		chunk.sub.queued -= len(chunk.data)
	}
	s.inputQ = nil
}

// attach 登记一条接管连接。会话锁内登记（streaming=false）并算出重放起点、前缀与尺寸，
// 解锁后依次写出 attached 与前缀，二者都成功才在锁内置 streaming=true——数据与 exit 帧
// 不会抢在 attached 之前。attach 从不抢占输入权。被拒时不留登记：连接以返回的关闭码
// 与原因关闭（会话在首帧写出期间被结束的除外，那时它已由结束路径关闭）。
func (s *session) attach(events sessionEvents, opts attachOptions) (*subscriber, *frameAttached, int, string) {
	if opts.ctx == nil {
		opts.ctx = context.Background()
	}
	s.mu.Lock()
	code, reason := 0, ""
	switch {
	case opts.ctx.Err() != nil:
		code, reason = seam.SessionRevokedCloseCode, seam.SessionRevokedCloseReason
	case s.ending || s.exited:
		code, reason = 4004, TERMINAL_ENDED_REASON
	case len(s.subs) >= TERMINAL_MAX_ATTACHED:
		code, reason = 1008, TERMINAL_ATTACH_LIMIT_REASON
	case opts.offset < 0 || opts.offset > s.ring.end:
		code, reason = 1008, attachInvalidReason
	}
	if reason != "" {
		s.mu.Unlock()
		events.close(code, reason)
		return nil, nil, code, reason
	}
	from := max(opts.offset, s.ring.base)
	frame := &frameAttached{
		Type: "attached", Protocol: terminalProtocol,
		Session: frameSession{ID: s.id, Kind: s.kind, User: s.identity.User, HostLabel: s.identity.HostLabel, ContainerID: s.containerID},
		From:    from, End: s.ring.end, Truncated: s.ring.base > 0,
		Cols: s.target[0], Rows: s.target[1], Attached: len(s.subs) + 1,
		Own: opts.tag == s.creator,
	}
	var prefix []byte
	if from > opts.offset { // 请求的偏移已被淘汰：全量重放，带上可恢复的模式前缀
		prefix = s.tracker.prefix()
	}
	frame.PrefixBytes = len(prefix)
	sub := s.registerLocked(opts.ctx, events, opts.tag)
	sub.sent, sub.acked = from, from // 游标从重放起点开始，由写出循环推到 end 再继续实时输出
	sub.replayEnd = frame.End
	if frame.Own && s.inputHolder == nil {
		s.inputHolder = sub
		sub.ownsInput = true
		frame.Input = true
	}
	s.cond.Broadcast()
	s.mu.Unlock()
	go sub.writeLoop()

	ok := events.sendFrame(*frame)
	if ok && len(prefix) > 0 {
		ok = events.sendData(prefix)
	}
	s.mu.Lock()
	if sub.closed || s.ending {
		// 首帧写出期间会话被结束：连接已由结束路径关闭，这里不再重复。
		s.mu.Unlock()
		return nil, nil, 4004, TERMINAL_ENDED_REASON
	}
	if !ok {
		s.removeLocked(sub)
		overflow := s.afterRemoveLocked(sub)
		s.cond.Broadcast()
		s.mu.Unlock()
		s.dropOverflow(overflow)
		events.close(1011, TERMINAL_INTERRUPTED_REASON)
		return nil, nil, 1011, TERMINAL_INTERRUPTED_REASON
	}
	sub.prefixPending = len(prefix)
	sub.streaming = true
	overflow := s.notifyPeersLocked(sub)
	s.cond.Broadcast()
	s.mu.Unlock()
	s.dropOverflow(overflow)
	return sub, frame, 0, ""
}

// handleFrame 处理这条连接发来的一帧控制消息。协议违规只关这条连接，不影响会话。
func (sub *subscriber) handleFrame(frame clientFrame) {
	s := sub.s
	switch frame.typ {
	case clientFrameAck:
		s.mu.Lock()
		if sub.closed {
			s.mu.Unlock()
			return
		}
		if int64(frame.bytes) > sub.outstandingLocked() {
			s.mu.Unlock()
			s.detach(sub, 1008, "终端输出确认无效")
			return
		}
		// 先冲抵前缀待确认量，再推进 acked；未确认量低于上限时撤销停滞计时。
		if n := min(frame.bytes, sub.prefixPending); n > 0 {
			sub.prefixPending -= n
			frame.bytes -= n
		}
		sub.acked += int64(frame.bytes)
		if sub.stall != nil && sub.outstandingLocked() < TERMINAL_CREDIT_BYTES {
			s.disarmStallLocked(sub)
		}
		s.cond.Broadcast()
		s.mu.Unlock()
	case clientFrameResize:
		if err := sub.requestResize(frame.cols, frame.rows); err != nil {
			s.detach(sub, 1011, "终端窗口调整失败")
		}
	case clientFramePing:
		s.mu.Lock()
		overflow := s.enqueueControlLocked(sub, pongFrame)
		s.mu.Unlock()
		if overflow {
			s.detach(sub, 4001, TERMINAL_STALL_REASON)
		}
	case clientFrameClaim:
		s.claim(sub)
	default:
		s.detach(sub, 1008, "终端消息类型不允许")
	}
}

// claim 让任何一条接管连接取得输入权：原持有者收到 control input:false，申请者收到
// control input:true。已是持有者时不产生帧。
func (s *session) claim(sub *subscriber) {
	s.mu.Lock()
	if sub.closed || sub.ctx.Err() != nil || s.ending || s.exited || s.inputHolder == sub {
		s.mu.Unlock()
		return
	}
	prev := s.inputHolder
	s.dropInputLocked()
	s.inputHolder = sub
	sub.ownsInput = true
	var overflow []*subscriber
	if prev != nil {
		prev.ownsInput = false
		if s.enqueueControlLocked(prev, claimRevokedFrame) {
			overflow = append(overflow, prev)
		}
	}
	if s.enqueueControlLocked(sub, claimGrantedFrame) {
		overflow = append(overflow, sub)
	}
	s.mu.Unlock()
	s.dropOverflow(overflow)
}

// handleInput queues bytes from the current controller. Late input after a
// transfer is ignored so the previous controller can continue watching.
func (sub *subscriber) handleInput(data []byte) {
	s := sub.s
	if len(data) == 0 {
		return
	}
	if len(data) > TERMINAL_INPUT_MAX_BYTES {
		s.detach(sub, 1008, "终端输入过大")
		return
	}
	s.mu.Lock()
	if !sub.canControlLocked() {
		s.mu.Unlock()
		return
	}
	if len(s.inputQ) >= TERMINAL_INPUT_QUEUE_BLOCKS || s.inputBytes+len(data) > TERMINAL_CREDIT_BYTES {
		s.mu.Unlock()
		s.detach(sub, 1008, "终端输入缓冲超限")
		return
	}
	s.inputQ = append(s.inputQ, inputChunk{data: append([]byte(nil), data...), sub: sub})
	s.inputBytes += len(data)
	sub.queued += len(data)
	s.lastActivityAt = s.now().UnixMilli()
	s.cond.Broadcast()
	s.mu.Unlock()
}

// requestResize checks authorization after waiting for the size lock and
// publishes resize notifications in the same order as the PTY changes.
func (sub *subscriber) requestResize(cols, rows int) error {
	s := sub.s
	var overflow []*subscriber
	defer func() { s.dropOverflow(overflow) }()
	s.sizeMu.Lock()
	defer s.sizeMu.Unlock()
	s.mu.Lock()
	if !sub.canControlLocked() {
		s.mu.Unlock()
		return nil
	}
	prev := s.target
	s.target = [2]int{cols, rows}
	s.mu.Unlock()
	err := s.applyTargetSize()
	s.mu.Lock()
	switch {
	case err != nil:
		s.target = prev
	case !s.ending:
		for _, cand := range s.subs {
			if cand != sub && s.enqueueControlLocked(cand, frameResized{Type: "resized", Cols: cols, Rows: rows}) {
				overflow = append(overflow, cand)
			}
		}
	}
	s.mu.Unlock()
	return err
}

// applyTargetSize 把会话当前的目标尺寸应用到 PTY；调用方持有尺寸锁。目标尺寸等于 PTY
// 实际尺寸时跳过（比较的是实际尺寸，所以上次失败后再请求同一个尺寸仍会真正调用
// Resize）；进程尚未建立时只记不应用，由随后的 start() 经这条路径应用；Resize 在会话锁
// 之外调用，成功后把 PTY 实际尺寸记为本次实际应用的值。
func (s *session) applyTargetSize() error {
	s.mu.Lock()
	target, actual, sized, proc := s.target, s.ptySize, s.ptySized, s.proc
	s.mu.Unlock()
	if proc == nil || (sized && actual == target) {
		return nil
	}
	if err := proc.Resize(target[0], target[1]); err != nil {
		return err
	}
	s.mu.Lock()
	s.ptySize, s.ptySized = target, true
	s.mu.Unlock()
	return nil
}

// end 结束会话：PTY 故障、启动失败、服务端内部异常、显式结束、凭据代次轮换、面板关闭。
// 幂等。先在会话锁内置结束、把全部订阅者标记为关闭并移出订阅者表，再在锁外逐个关闭
// 它们的连接，最后回收进程。进程已自然退出的会话不再重复回收。
func (s *session) markEnding(code int, reason string) bool {
	s.mu.Lock()
	defer s.mu.Unlock()
	if s.ending {
		return false
	}
	s.ending = true
	s.closeCode, s.closeReason = code, reason
	s.cancel()
	s.closingSubs = append([]*subscriber(nil), s.subs...)
	for _, sub := range s.closingSubs {
		s.removeLocked(sub)
	}
	s.dropInputLocked()
	s.cond.Broadcast()
	return true
}

func (s *session) end(code int, reason string) error {
	s.reapMu.Lock()
	defer s.reapMu.Unlock()
	if !s.reaped {
		s.markEnding(code, reason)
	}
	return s.finishEnd()
}

// finishEnd runs after the session has been isolated. The caller holds reapMu.
func (s *session) finishEnd() error {
	s.mu.Lock()
	subs := s.closingSubs
	s.closingSubs = nil
	code, reason := s.closeCode, s.closeReason
	s.mu.Unlock()
	var closing sync.WaitGroup
	for _, sub := range subs {
		closing.Go(func() { sub.events.close(code, reason) })
	}
	closing.Wait()
	return s.reap()
}

// reap releases the registration only after the original process is gone.
// The caller holds reapMu, including on a retry.
func (s *session) reap() error {
	if s.reaped {
		return nil
	}
	<-s.spawnDone
	s.mu.Lock()
	proc := s.proc
	s.mu.Unlock()
	if proc != nil {
		if err := proc.Kill(); err != nil {
			return err
		}
	}
	s.reaped = true
	s.onEnded()
	return nil
}

func (s *session) fail(code int, reason string) { s.end(code, reason) }

// attachOptions 接管的请求参数（offset 与请求方的登录会话摘要）。
type attachOptions struct {
	ctx    context.Context
	offset int64
	tag    loginTag
}
