package shared

import (
	"net/http"
	"net/http/httptest"
	"strings"
	"testing"
)

func TestSecurityHeadersMiddlewareSetsAllHeaders(t *testing.T) {
	handler := SecurityHeadersMiddleware(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		w.WriteHeader(http.StatusOK)
	}))
	rec := httptest.NewRecorder()
	req := httptest.NewRequest(http.MethodGet, "/api/health", nil)
	handler.ServeHTTP(rec, req)

	h := rec.Header()
	if got := h.Get("X-Content-Type-Options"); got != "nosniff" {
		t.Fatalf("X-Content-Type-Options=%q，期望 nosniff", got)
	}
	if got := h.Get("X-Frame-Options"); got != "DENY" {
		t.Fatalf("X-Frame-Options=%q，期望 DENY", got)
	}
	if got := h.Get("Referrer-Policy"); got != "no-referrer" {
		t.Fatalf("Referrer-Policy=%q，期望 no-referrer", got)
	}
	if got := h.Get("Permissions-Policy"); got != "camera=(), microphone=(), geolocation=()" {
		t.Fatalf("Permissions-Policy=%q", got)
	}
	csp := h.Get("Content-Security-Policy")
	for _, want := range []string{
		"default-src 'self'",
		"script-src 'self'",
		"style-src 'self' 'unsafe-inline'",
		"img-src 'self' data: blob:",
		"connect-src 'self' ws: wss:",
		"object-src 'none'",
		"base-uri 'self'",
		"frame-ancestors 'none'",
	} {
		if !strings.Contains(csp, want) {
			t.Fatalf("CSP 缺少 %q：%q", want, csp)
		}
	}
	if strings.Contains(csp, "script-src 'self' 'unsafe-inline'") || strings.Contains(csp, "'unsafe-eval'") {
		t.Fatalf("CSP 不得放开脚本 unsafe-inline/unsafe-eval：%q", csp)
	}
}

func TestApplySecurityHeadersPreservesExistingHeader(t *testing.T) {
	h := make(http.Header)
	h.Set("X-Frame-Options", "SAMEORIGIN")
	ApplySecurityHeaders(h)
	if got := h.Get("X-Frame-Options"); got != "SAMEORIGIN" {
		t.Fatalf("已有安全头不应被覆盖，实际 %q", got)
	}
	if got := h.Get("X-Content-Type-Options"); got != "nosniff" {
		t.Fatalf("缺失的安全头应补齐，实际 %q", got)
	}
}

func TestSecurityHeadersAllowsSameHostCrossPortMigrationConnectSrc(t *testing.T) {
	handler := SecurityHeadersMiddleware(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		w.WriteHeader(http.StatusOK)
	}))
	for _, tc := range []struct {
		name      string
		host      string
		wantPart  string
		forbidStr string
	}{
		{"ipv4", "192.168.1.10:48100", "connect-src 'self' ws: wss: http://192.168.1.10:* https://192.168.1.10:*", ""},
		{"ipv6", "[::1]:48100", "connect-src 'self' ws: wss: http://[::1]:* https://[::1]:*", ""},
		{"localhost", "localhost:48100", "connect-src 'self' ws: wss: http://localhost:* https://localhost:*", ""},
		{"injection", "evil.example; script-src 'unsafe-inline'", "connect-src 'self' ws: wss:;", "evil.example"},
	} {
		t.Run(tc.name, func(t *testing.T) {
			rec := httptest.NewRecorder()
			req := httptest.NewRequest(http.MethodGet, "/settings", nil)
			req.Host = tc.host
			handler.ServeHTTP(rec, req)
			csp := rec.Header().Get("Content-Security-Policy")
			if !strings.Contains(csp, tc.wantPart) {
				t.Fatalf("Host=%q 时 CSP 缺少 %q：%q", tc.host, tc.wantPart, csp)
			}
			if tc.forbidStr != "" && strings.Contains(csp, tc.forbidStr) {
				t.Fatalf("Host=%q 不得注入 CSP：%q", tc.host, csp)
			}
		})
	}
}
