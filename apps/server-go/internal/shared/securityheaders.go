package shared

import (
	"net"
	"net/http"
	"net/netip"
	"strings"
)

const (
	panelCSPPrefix = "default-src 'self'; script-src 'self'; style-src 'self' 'unsafe-inline'; img-src 'self' data: blob:; font-src 'self' data:; connect-src 'self' ws: wss:"
	panelCSPSuffix = "; object-src 'none'; base-uri 'self'; form-action 'self'; frame-ancestors 'none'"
)

// cspConnectSrcHost 仅接受标准 IP（不含 zone ID）或 localhost，用于同主机跨端口的
// 面板端口迁移健康探测（PanelUpdateMonitor）；其余非法或含注入字符的 Host 一律忽略。
func cspConnectSrcHost(rawHost string) string {
	host := strings.TrimSpace(rawHost)
	if host == "" {
		return ""
	}
	if h, _, err := net.SplitHostPort(host); err == nil {
		host = h
	} else if strings.HasPrefix(host, "[") && strings.HasSuffix(host, "]") {
		host = host[1 : len(host)-1]
	}
	if strings.EqualFold(host, "localhost") {
		return "localhost"
	}
	addr, err := netip.ParseAddr(host)
	if err != nil || addr.Zone() != "" {
		return ""
	}
	addr = addr.Unmap()
	if addr.Is6() {
		return "[" + addr.String() + "]"
	}
	return addr.String()
}

func contentSecurityPolicyForRequest(r *http.Request) string {
	if r != nil {
		if host := cspConnectSrcHost(r.Host); host != "" {
			return panelCSPPrefix + " http://" + host + ":* https://" + host + ":*" + panelCSPSuffix
		}
	}
	return panelCSPPrefix + panelCSPSuffix
}

// ApplySecurityHeaders 为面板 HTTP 响应补齐统一安全头，不覆盖处理器已设置的更严格取值。
func ApplySecurityHeaders(h http.Header) {
	ApplySecurityHeadersForRequest(h, nil)
}

// ApplySecurityHeadersForRequest 按当前请求的合法主机名补齐统一安全头：在严格限制外部
// 目标的前提下，放行同主机跨端口探测以支持面板在线端口迁移自动跳转。
func ApplySecurityHeadersForRequest(h http.Header, r *http.Request) {
	if h.Get("X-Content-Type-Options") == "" {
		h.Set("X-Content-Type-Options", "nosniff")
	}
	if h.Get("X-Frame-Options") == "" {
		h.Set("X-Frame-Options", "DENY")
	}
	if h.Get("Referrer-Policy") == "" {
		h.Set("Referrer-Policy", "no-referrer")
	}
	if h.Get("Permissions-Policy") == "" {
		h.Set("Permissions-Policy", "camera=(), microphone=(), geolocation=()")
	}
	if h.Get("Content-Security-Policy") == "" {
		h.Set("Content-Security-Policy", contentSecurityPolicyForRequest(r))
	}
}

// SecurityHeadersMiddleware 在进入业务路由前补齐全局安全响应头，防止同 IP 跨端口
// 托管站点通过 iframe 实施点击劫持、MIME 嗅探与未受控外链加载。
func SecurityHeadersMiddleware(next http.Handler) http.Handler {
	return http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		ApplySecurityHeadersForRequest(w.Header(), r)
		next.ServeHTTP(w, r)
	})
}
