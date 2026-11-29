package terminals

import (
	"context"
	"net/http"
	"sync"

	"elysian/server/internal/applog"
	"elysian/server/internal/seam"
	"elysian/server/internal/shared"
)

// connEvents 一条 WS 升级的连接事件处理器：升级后等首帧（open 或 attach），首帧分流到
// 登记簿的 open／attachFor；之后的文本帧是该订阅者的控制帧，二进制帧是原始输入。
// 撤销只关闭这条连接（订阅者经注销函数移除，会话保留）；连接关闭永不结束会话。
type connEvents struct {
	ctx         context.Context
	cancel      context.CancelFunc
	reg         *Registry
	target      seam.TerminalTarget
	spawn       seam.TerminalHostDeps
	identity    func() seam.TerminalIdentity
	revocation  seam.SessionConnections
	sessionID   string
	allowAttach bool // host 端点接受 attach；容器端点只接受 open
	clk         clock

	mu            sync.Mutex
	conn          seam.WsConn
	sub           *subscriber
	handshake     termTimer
	handshakeWake chan struct{}
	closed        bool
	unregister    func()
}

func newConnEvents(ctx context.Context, reg *Registry, target seam.TerminalTarget, spawn seam.TerminalHostDeps,
	identity func() seam.TerminalIdentity, revocation seam.SessionConnections, sessionID string) *connEvents {
	ctx, cancel := context.WithCancel(ctx)
	e := &connEvents{
		ctx: ctx, cancel: cancel,
		reg: reg, target: target, spawn: spawn, identity: identity,
		revocation: revocation, sessionID: sessionID, clk: reg.clk,
	}
	if target.Kind == "container" {
		e.allowAttach = false
	} else {
		e.allowAttach = true
		if spawn.SpawnPty == nil {
			e.spawn = reg.deps.Host
		}
		if identity == nil {
			e.identity = reg.deps.HostIdentity
		}
	}
	return e
}

func (e *connEvents) OnOpen(conn seam.WsConn) {
	e.mu.Lock()
	e.conn = conn
	e.mu.Unlock()
	context.AfterFunc(e.ctx, func() {
		e.close(seam.SessionRevokedCloseCode, seam.SessionRevokedCloseReason)
	})
	defer func() {
		if recovered := recover(); recovered != nil {
			applog.Default().RecoveredPanic("终端建立连接", recovered)
			e.close(1011, "终端会话建立失败")
		}
	}()
	if e.revocation != nil {
		unregister := e.revocation.Register(e.sessionID, func() { e.close(seam.SessionRevokedCloseCode, seam.SessionRevokedCloseReason) })
		e.mu.Lock()
		closed := e.closed
		if !closed {
			e.unregister = unregister
		}
		e.mu.Unlock()
		if closed {
			unregister()
		}
	}
	// 首帧规则：升级后 10 秒内不到 open／attach 文本帧即 1008「终端握手超时」。
	timer := e.clk.NewTimer(TERMINAL_HANDSHAKE_TIMEOUT)
	wake := make(chan struct{})
	e.mu.Lock()
	if e.closed {
		e.mu.Unlock()
		timer.Stop()
		return
	}
	e.handshake, e.handshakeWake = timer, wake
	e.mu.Unlock()
	go func() {
		select {
		case <-timer.C():
		case <-wake:
			return
		}
		e.mu.Lock()
		// 首帧已受理（handleFirstFrame 会先把 handshake 置 nil）或连接已关闭：
		// 计时到点不再触发。e.mu 的排队次序保证「先收帧后到点」时帧处理先行。
		pending := !e.closed && e.handshake != nil && e.sub == nil
		e.mu.Unlock()
		if pending {
			e.close(1008, "终端握手超时")
		}
	}()
}

// current 该连接当前生效的订阅者；连接已关闭时返回 nil（其后到达的帧一律丢弃）。
func (e *connEvents) current() *subscriber {
	e.mu.Lock()
	defer e.mu.Unlock()
	if e.closed || e.ctx.Err() != nil {
		return nil
	}
	return e.sub
}

func (e *connEvents) OnMessage(_ seam.WsConn, text []byte) {
	sub := e.current()
	if sub == nil {
		e.handleFirstFrame(text)
		return
	}
	defer func() {
		if recovered := recover(); recovered != nil {
			applog.Default().RecoveredPanic("终端控制消息", recovered)
			e.failDuringFrame(sub)
		}
	}()
	frame, ok, reason := parseClientFrame(text)
	if !ok {
		e.close(1008, reason)
		return
	}
	sub.handleFrame(frame)
}

func (e *connEvents) OnBinaryMessage(_ seam.WsConn, data []byte) {
	sub := e.current()
	if sub == nil {
		// 首帧之前出现二进制帧：协议违规，只关这一条连接。
		e.close(1008, "终端消息类型不允许")
		return
	}
	defer func() {
		if recovered := recover(); recovered != nil {
			applog.Default().RecoveredPanic("终端二进制消息", recovered)
			e.failDuringFrame(sub)
		}
	}()
	if len(data) > TERMINAL_INPUT_MAX_BYTES {
		e.close(1008, "终端输入过大")
		return
	}
	sub.handleInput(data)
}

// handleFirstFrame 首帧分流：open 新建会话（本机端点建本机会话，容器端点建该容器的
// 会话）；attach 接管既有会话（容器端点不接受 attach）。首帧校验失败只关这条连接。
func (e *connEvents) handleFirstFrame(text []byte) {
	defer func() {
		if recovered := recover(); recovered != nil {
			applog.Default().RecoveredPanic("终端首帧", recovered)
			e.close(1011, "终端消息处理失败")
		}
	}()
	e.mu.Lock()
	if e.closed || e.ctx.Err() != nil || e.sub != nil {
		e.mu.Unlock()
		return
	}
	// 首帧已到：撤销握手计时。
	if e.handshake != nil {
		e.handshake.Stop()
		close(e.handshakeWake)
		e.handshake = nil
	}
	conn := e.conn
	e.mu.Unlock()

	frame, ok, reason := parseFirstFrame(text)
	if !ok {
		e.close(1008, reason)
		return
	}
	events := connSessionEvents{glue: e, conn: conn}
	tag := seam.TerminalLoginTagOf(e.sessionID)
	switch frame.typ {
	case firstFrameAttach:
		if !e.allowAttach {
			// 容器端点只接受 open。
			e.close(1008, attachInvalidReason)
			return
		}
		sub, _, _, _ := e.reg.attachFor(e.ctx, events, frame.session, frame.offset, tag)
		e.setSubscriber(sub)
	case firstFrameOpen:
		sub, _, _ := e.reg.open(e.ctx, events, tag, e.target, e.spawn, e.identity)
		e.setSubscriber(sub)
		if logs := e.reg.deps.Logs; e.allowAttach && logs != nil {
			result := "failure"
			if sub != nil {
				result = "success"
			}
			logs.RecordOperation(seam.OperationRecord{
				Category: "terminals",
				Action:   "打开本机终端会话",
				Result:   result,
				Method:   http.MethodGet,
				Path:     shared.TerminalMount + "/ws",
			})
		}
	}
}

// setSubscriber 记下首帧建立的订阅者；被拒（nil）时连接已由拒绝路径关闭。
func (e *connEvents) setSubscriber(sub *subscriber) {
	e.mu.Lock()
	if e.closed {
		e.mu.Unlock()
		if sub != nil {
			sub.s.unsubscribe(sub)
		}
		return
	}
	e.sub = sub
	e.mu.Unlock()
}

// failDuringFrame 处理帧的代码 panic：会话状态不再可信，结束会话（1011「终端消息处理
// 失败」）；订阅者已不在会话上时只关这条连接。
func (e *connEvents) failDuringFrame(sub *subscriber) {
	// 会话状态不再可信：先结束会话——end 在锁外关闭全部订阅者的连接（含本连接），
	// 随后再注销订阅者是死代码。订阅者已不在会话上时只关这一条连接。
	if sub.s.has(sub) {
		sub.s.end(1011, "终端消息处理失败")
		return
	}
	e.close(1011, "终端消息处理失败")
}

func (e *connEvents) OnClose()                      { e.finish(false, 0, "") }
func (e *connEvents) close(code int, reason string) { e.finish(true, code, reason) }

// finish 关闭这条连接：撤销表自摘、撤销握手计时、注销订阅者（会话保留）。
func (e *connEvents) finish(sendClose bool, code int, reason string) {
	e.mu.Lock()
	if e.closed {
		e.mu.Unlock()
		return
	}
	e.closed = true
	e.cancel()
	sub := e.sub
	e.sub = nil
	unregister := e.unregister
	e.unregister = nil
	conn := e.conn
	if e.handshake != nil {
		e.handshake.Stop()
		close(e.handshakeWake)
		e.handshake = nil
	}
	e.mu.Unlock()
	// 关闭只注销订阅者，不结束会话。
	if sub != nil {
		sub.s.unsubscribe(sub)
	}
	if unregister != nil {
		unregister()
	}
	if sendClose && conn != nil {
		conn.Close(code, reason)
	}
}

// connSessionEvents 一条接管连接的写出出口：写出失败交由会话机处理（只注销这一个订阅者
// 并经 close 关闭这条连接）。
type connSessionEvents struct {
	glue *connEvents
	conn seam.WsConn
}

func (e connSessionEvents) sendFrame(frame terminalFrame) bool {
	if e.glue.ctx.Err() != nil {
		return false
	}
	data, err := shared.MarshalJSON(frame)
	return err == nil && e.conn.SendText(string(data))
}

func (e connSessionEvents) sendData(data []byte) bool {
	conn, ok := e.conn.(seam.BinaryWsConn)
	return ok && e.glue.ctx.Err() == nil && conn.SendBinary(data)
}

func (e connSessionEvents) close(code int, reason string) { e.glue.close(code, reason) }
