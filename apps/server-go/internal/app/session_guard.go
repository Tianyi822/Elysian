package app

import (
	"net/http"
	"strings"

	"elysian/server/internal/auth"
	"elysian/server/internal/shared"
)

const agentMount = "/api/agent"

// 明确的聊天输出端点使用被动流鉴权，真实终端使用保留 Hijack 的长连接鉴权。
// 选择发生在统一鉴权位置，聊天输出不能先 Validate 再 Check，以免重连续空闲期。
func panelSessionGuard(deps auth.Deps) func(http.Handler) http.Handler {
	return panelSessionGuardWithDrain(deps, nil)
}

func panelSessionGuardWithDrain(deps auth.Deps, isDraining func() bool) func(http.Handler) http.Handler {
	regular, stream := auth.RequireSession(deps), auth.RequireSessionStream(deps)
	socket := auth.RequireSessionWebSocket(deps)
	return func(next http.Handler) http.Handler {
		webAgentOnly := http.HandlerFunc(func(w http.ResponseWriter, req *http.Request) {
			path := req.URL.Path
			if auth.IsCLISession(req) && (path == agentMount || strings.HasPrefix(path, agentMount+"/")) {
				shared.SendError(w, http.StatusForbidden, "请在 Web 面板中使用 Agent")
				return
			}
			next.ServeHTTP(w, req)
		})
		regularHandler, streamHandler := regular(webAgentOnly), stream(webAgentOnly)
		socketHandler := socket(next)
		return http.HandlerFunc(func(w http.ResponseWriter, req *http.Request) {
			if req.Method == http.MethodGet && isRawTerminalPath(req.URL.Path) {
				if isDraining != nil && isDraining() {
					shared.SendError(w, http.StatusServiceUnavailable, "面板正在关闭")
					return
				}
				socketHandler.ServeHTTP(w, req)
				return
			}
			if req.Method == http.MethodGet && isPassiveStreamPath(req.URL.Path) {
				if isDraining != nil && isDraining() {
					shared.SendError(w, http.StatusServiceUnavailable, "面板正在关闭")
					return
				}
				streamHandler.ServeHTTP(w, req)
				return
			}
			regularHandler.ServeHTTP(w, req)
		})
	}
}

func isPassiveStreamPath(path string) bool {
	if path == shared.EventsStreamPath || path == shared.DockerMount+"/events" || path == shared.CronMount+"/events" {
		return true
	}
	id, found := strings.CutPrefix(path, agentMount+"/runs/")
	id, suffix := strings.CutSuffix(id, "/output")
	return found && suffix && id != "" && !strings.Contains(id, "/")
}

func isRawTerminalPath(path string) bool {
	if path == "/api/terminals/ws" {
		return true
	}
	id, found := strings.CutPrefix(path, "/api/docker/containers/")
	id, suffix := strings.CutSuffix(id, "/terminal")
	return found && suffix && id != "" && !strings.Contains(id, "/")
}
