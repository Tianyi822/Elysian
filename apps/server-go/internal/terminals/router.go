package terminals

import (
	"net/http"
	"strings"

	"github.com/go-chi/chi/v5"
	"github.com/gorilla/websocket"

	"elysian/server/internal/middleware"
	"elysian/server/internal/seam"
	"elysian/server/internal/shared"
)

// 终端路由（/api/terminals/*）：守卫链、协议门、REST 端点（列出、结束）与升级委托。
// 会话编排全部在登记簿（Registry）与连接胶水（connEvents）。
// 守卫链次序固定：503（可用性，Available=false 整片）→ 403（同源）→ 端点 → 404
//（未知终端端点：METHOD path）。app 级 requireSession（401）在挂载之前。

// Deps 终端片装配入参：Available 来自 cfg.HostOpsAvailable()；SessionConns 由
// 装配层与 auth 片穿同一实例；Registry 与 Kit 由装配层创建一份三方共享（路由、docker
// 域、Runtime.Close）。测试可以不注入 Registry，路由按缺省本机依赖自建。
type Deps struct {
	Available    bool
	SessionConns seam.SessionConnections
	Registry     *Registry
	Kit          seam.TerminalKit
}

// NewRouter 终端片路由器：不可用整片 503（任意方法、含未知路径，宿主机上绝不
// spawn PTY）；可用时挂登记簿与真实宿主依赖。
func NewRouter(deps Deps) chi.Router {
	if !deps.Available {
		return unavailableRouter()
	}
	if deps.Registry == nil || deps.Kit == nil {
		deps.Registry, deps.Kit = NewRegistry(RegistryDeps{})
	}
	return newRouterWithRegistry(deps, deps.Registry, deps.Kit)
}

// unavailableRouter 不可用整片换 503 分支：任意方法、含未知路径。
func unavailableRouter() chi.Router {
	r := chi.NewRouter()
	h := http.HandlerFunc(func(w http.ResponseWriter, _ *http.Request) {
		shared.SendError(w, http.StatusServiceUnavailable, TERMINAL_UNAVAILABLE_MESSAGE)
	})
	r.Handle("/*", h)
	r.MethodNotAllowed(h)
	r.NotFound(h)
	return r
}

// statusBody /status 响应体；键序即 JSON 输出序。
type statusBody struct {
	OK bool `json:"ok"`
}

// sessionsResponse GET /sessions 响应体；会话描述形状见 seam.TerminalSessionInfo 的
// json 标签（containerId 仅容器会话携带）。响应带 Cache-Control: no-store。
type sessionsResponse struct {
	Sessions []seam.TerminalSessionInfo `json:"sessions"`
}

// killResponse POST /sessions/kill 成功响应体。
type killResponse struct {
	OK bool `json:"ok"`
}

// newRouterWithRegistry 挂指定登记簿的路由器（NewRouter 的注入形态，测试用）。
func newRouterWithRegistry(deps Deps, reg *Registry, kit seam.TerminalKit) chi.Router {
	r := chi.NewRouter()
	r.Use(middleware.EndpointErrorHandler)
	// 同源守卫先于路由分发：跨源写请求（含未知路径的写）先 403 后 404。
	r.Use(middleware.SameOriginGuard())

	// 辅助端点：浏览器 WebSocket 拿不到升级失败的 HTTP 状态与原因，客户端连接
	// 失败时请求它取回中文原因。无副作用 GET，走既有放行语义。
	r.Get("/status", func(w http.ResponseWriter, _ *http.Request) {
		shared.SendJSON(w, http.StatusOK, statusBody{OK: true})
	})

	// 列出全部会话：每条带相对本次登录的 own（创建它的登录会话摘要与本次登录比较，
	// 登记簿只保存与比较摘要）。无副作用 GET；响应带 Cache-Control: no-store。
	r.Get("/sessions", func(w http.ResponseWriter, req *http.Request) {
		var requester seam.TerminalLoginTag
		if id, ok := seam.ParseSessionCookie(req.Header.Get("Cookie")); ok {
			requester = seam.TerminalLoginTagOf(id)
		}
		infos := reg.List(requester)
		if infos == nil {
			infos = []seam.TerminalSessionInfo{}
		}
		w.Header().Set("Cache-Control", "no-store")
		shared.SendJSON(w, http.StatusOK, sessionsResponse{Sessions: infos})
	})

	// 结束一条会话：幂等，不存在或已结束时 404 固定文案。结束是中止进程，不是配置
	// 修改或部署——面板维护写入守卫在 app 层豁免本端点；鉴权与同源守卫不变。
	r.Post("/sessions/kill", func(w http.ResponseWriter, req *http.Request) {
		parsed, err := middleware.ReadJSONBody(w, req, 0)
		if err != nil {
			middleware.WriteError(w, err)
			return
		}
		body, _ := parsed.(map[string]any)
		id, _ := body["session"].(string)
		if id == "" {
			middleware.WriteError(w, shared.InvalidRequest("终端会话请求无效"))
			return
		}
		found, err := reg.Kill(id)
		if err != nil {
			shared.SendError(w, http.StatusServiceUnavailable, "终端会话已隔离，进程回收未确认")
			return
		}
		if !found {
			shared.SendError(w, http.StatusNotFound, "终端会话不存在或已结束")
			return
		}
		shared.SendJSON(w, http.StatusOK, killResponse{OK: true})
	})

	// WS 升级端点：同源与协议校验通过后接入会话撤销，再驱动读循环直至连接结束。
	r.Get("/ws", func(w http.ResponseWriter, req *http.Request) {
		if !middleware.SameOriginUpgrade(req) {
			shared.SendError(w, http.StatusForbidden, "请求来源不允许")
			return
		}
		// 协议门（4.4）：protocol != 3 的 WS 升级照常完成、不记操作日志、不起进程，
		// 立即以 1008「终端协议已更新，请刷新面板」关闭——旧页面读不到升级失败的
		// HTTP 响应体，只有关闭原因送得到它；不是 WS 升级的普通请求仍回 400 同一文案。
		if req.URL.Query().Get("protocol") != "3" {
			if websocket.IsWebSocketUpgrade(req) {
				conn, err := middleware.Upgrade(w, req)
				if err == nil {
					conn.Close(1008, "终端协议已更新，请刷新面板")
				}
				return
			}
			shared.SendError(w, http.StatusBadRequest, "终端协议已更新，请刷新面板")
			return
		}
		// 会话撤销接线：requireSession 已在升级边界校验过该请求的会话，这里只取
		// id 不再 validate。connEvents 每请求构造（撤销归属该连接的会话）。
		// 登录会话摘要用于会话归属（own）；撤销表只决定「连接被撤销时谁关我」。
		var revocation seam.SessionConnections
		sessionID := ""
		if id, ok := seam.ParseSessionCookie(req.Header.Get("Cookie")); ok {
			sessionID = id
			revocation = deps.SessionConns
		}
		conn, err := middleware.Upgrade(w, req)
		if err != nil {
			// gorilla 已以普通 HTTP 响应回绝升级（拒绝天然发生在升级之前）。
			return
		}
		events := kit.NewConnEvents(req.Context(), seam.TerminalTarget{Kind: "host"}, seam.TerminalHostDeps{}, nil, revocation, sessionID)
		events.OnOpen(conn)
		defer events.OnClose()
		for {
			messageType, data, err := conn.ReadMessage()
			if err != nil {
				break
			}
			if messageType == websocket.BinaryMessage {
				// PTY data is carried as bytes; JSON is reserved for controls.
				if raw, ok := events.(seam.TerminalBinaryConnEvents); ok {
					raw.OnBinaryMessage(conn, data)
				} else {
					conn.Close(1008, "终端协议不受支持")
					break
				}
			} else {
				events.OnMessage(conn, data)
			}
		}
	})

	// 未知端点兜底：剥掉挂载前缀后的相对路径进文案；已有路径的方法不匹配
	//（如 POST /ws）同样落此 404，不走 chi 缺省 405。
	notFound := http.HandlerFunc(func(w http.ResponseWriter, req *http.Request) {
		path := strings.TrimPrefix(req.URL.Path, shared.TerminalMount)
		if path == "" {
			path = "/"
		}
		shared.SendError(w, http.StatusNotFound, "未知终端端点："+req.Method+" "+path)
	})
	r.Handle("/*", notFound)
	r.MethodNotAllowed(notFound)
	r.NotFound(notFound)
	return r
}
