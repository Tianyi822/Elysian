package auth

import (
	"bufio"
	"context"
	"net"
	"net/http"
	"sync"
	"time"

	"elysian/server/internal/applog"
	"elysian/server/internal/seam"
	"elysian/server/internal/shared"
)

// RequireSessionWebSocket 保护显式选定的原始终端路由。
// 在校验之前先登记，使撤销逻辑不会漏掉迟到的升级请求。打开
// 终端时保留正常活动续期；已建立的套接字只做 Check。
func RequireSessionWebSocket(deps Deps) func(http.Handler) http.Handler {
	return requireSessionWebSocket(deps, func() (<-chan time.Time, func()) {
		ticker := time.NewTicker(time.Second)
		return ticker.C, ticker.Stop
	})
}

func requireSessionWebSocket(deps Deps, startTicks func() (<-chan time.Time, func())) func(http.Handler) http.Handler {
	resolved := resolveDeps(deps)
	return func(next http.Handler) http.Handler {
		return http.HandlerFunc(func(w http.ResponseWriter, req *http.Request) {
			if !resolved.enabled {
				next.ServeHTTP(w, req)
				return
			}
			id, ok := seam.ParseSessionCookie(req.Header.Get("Cookie"))
			if !ok {
				shared.SendError(w, http.StatusUnauthorized, UnauthorizedMessage)
				return
			}
			if resolved.sessionConns == nil {
				shared.SendError(w, http.StatusInternalServerError, "会话连接撤销服务不可用")
				return
			}
			ctx, cancel := context.WithCancel(req.Context())
			defer cancel()
			socket := &sessionWebSocketWriter{ResponseWriter: w, ctx: ctx}
			unregister := resolved.sessionConns.Register(id, func() {
				cancel()
				socket.interrupt()
			})
			defer unregister()
			epoch, err := resolved.currentPwdEpoch()
			if err != nil {
				applog.Default().Printf("auth.RequireSessionWebSocket 读取凭据代次失败：%v", err)
				shared.SendError(w, http.StatusInternalServerError, authServiceUnavailableMessage)
				return
			}
			session, err := resolved.sessions.Validate(id, epoch)
			if err != nil {
				applog.Default().Printf("auth.RequireSessionWebSocket 校验会话失败：%v", err)
				shared.SendError(w, http.StatusInternalServerError, authServiceUnavailableMessage)
				return
			}
			if session == nil || ctx.Err() != nil {
				shared.SendError(w, http.StatusUnauthorized, UnauthorizedMessage)
				return
			}
			ticks, stopTicks := startTicks()
			done := make(chan struct{})
			go func() {
				defer close(done)
				defer socket.interrupt()
				for {
					select {
					case <-ctx.Done():
						return
					case <-ticks:
						epoch, err := resolved.currentPwdEpoch()
						if err == nil {
							session, checkErr := resolved.sessions.Check(id, epoch)
							err = checkErr
							if err == nil && session != nil {
								continue
							}
						}
						if err != nil {
							resolved.diag("终端会话复验失败：%v\n", err)
						}
						resolved.sessionConns.Revoke(id)
						cancel()
						return
					}
				}
			}()
			defer func() {
				socket.finish()
				cancel()
				<-done
				stopTicks()
			}()
			terminalCtx := seam.WithTerminalAuthorization(ctx, epoch, func() bool {
				session, err := resolved.sessions.Check(id, epoch)
				return err == nil && session != nil
			})
			next.ServeHTTP(socket, req.WithContext(terminalCtx))
		})
	}
}

// 与 SSE writer 不同，此包装器保留 Hijack。原始连接从 Hijack 起
// 由本包装器持有，直到 Upgrade 绑定其分帧连接，从而关闭两个
// 取消窗口，同时不在复用的 HTTP 连接上设置截止时间。
type sessionWebSocketWriter struct {
	http.ResponseWriter
	ctx         context.Context
	mu          sync.Mutex
	raw         net.Conn
	socket      seam.WsConn
	interrupted bool
	finished    bool
}

func (w *sessionWebSocketWriter) Unwrap() http.ResponseWriter { return w.ResponseWriter }

func (w *sessionWebSocketWriter) Hijack() (net.Conn, *bufio.ReadWriter, error) {
	if err := w.ctx.Err(); err != nil {
		return nil, nil, err
	}
	conn, rw, err := http.NewResponseController(w.ResponseWriter).Hijack()
	if err != nil {
		return nil, nil, err
	}
	w.mu.Lock()
	interrupted := w.interrupted || w.finished || w.ctx.Err() != nil
	if !interrupted {
		w.raw = conn
	}
	w.mu.Unlock()
	if interrupted {
		_ = conn.Close()
		return nil, nil, context.Canceled
	}
	return conn, rw, nil
}

// BindSessionWebSocket 由共享升级器在域启动其 PTY 之前调用。
// 已取消的握手永远不会到达终端的 OnOpen。
func (w *sessionWebSocketWriter) BindSessionWebSocket(conn seam.WsConn) bool {
	w.mu.Lock()
	interrupted := w.interrupted || w.finished || w.ctx.Err() != nil
	if !interrupted {
		w.socket = conn
		w.raw = nil
	}
	w.mu.Unlock()
	if interrupted {
		conn.Close(seam.SessionRevokedCloseCode, seam.SessionRevokedCloseReason)
	}
	return !interrupted
}

func (w *sessionWebSocketWriter) interrupt() {
	w.mu.Lock()
	if w.finished || w.interrupted {
		w.mu.Unlock()
		return
	}
	w.interrupted = true
	raw, socket := w.raw, w.socket
	w.mu.Unlock()
	if socket != nil {
		socket.Close(seam.SessionRevokedCloseCode, seam.SessionRevokedCloseReason)
	} else if raw != nil {
		_ = raw.Close()
	}
}

func (w *sessionWebSocketWriter) finish() {
	w.mu.Lock()
	w.finished = true
	raw, socket := w.raw, w.socket
	w.mu.Unlock()
	if socket != nil {
		socket.Close(1000, "")
	} else if raw != nil {
		_ = raw.Close()
	}
}
