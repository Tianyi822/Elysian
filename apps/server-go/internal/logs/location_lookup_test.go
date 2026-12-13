package logs

import (
	"context"
	"io"
	"net/http"
	"net/netip"
	"strings"
	"testing"
	"time"
)

func TestPublicLoginIP(t *testing.T) {
	for _, raw := range []string{
		"未知", "not-an-ip", "1.2.3.4:80", "127.0.0.1", "10.1.2.3", "172.16.2.3",
		"192.168.0.1", "::ffff:10.1.2.3", "100.64.2.1", "169.254.169.254", "192.0.2.1",
		"198.18.0.1", "203.0.113.1", "224.0.0.1", "255.255.255.255", "0.0.0.0", "240.1.1.1",
		"::", "::1", "fc00::1", "fe90::1", "ff02::1", "2001:db8::2", "3fff::1", "2400:3200::1%eth0",
	} {
		if _, ok := publicLoginIP(raw); ok {
			t.Errorf("不应外发 %q", raw)
		}
	}
	for _, raw := range []string{"8.8.8.8", "::ffff:8.8.8.8", "2400:3200::1"} {
		if ip, ok := publicLoginIP(raw); !ok || ip != netip.MustParseAddr(raw).Unmap() {
			t.Errorf("公网地址 %q 解析失败：%v", raw, ip)
		}
	}
}

type locationTransport func(*http.Request) (*http.Response, error)

func (f locationTransport) RoundTrip(req *http.Request) (*http.Response, error) { return f(req) }

func TestIPDataCloud(t *testing.T) {
	ip := netip.MustParseAddr("2400:3200::1")
	for _, tc := range []struct {
		name       string
		status     int
		body, want string
		pause      time.Duration
	}{
		{"省市运营商", 200, `{"code":200,"data":{"ip":"2400:3200:0:0:0:0:0:1","country":"中国","province":"江苏","city":"徐州","isp":"电信","street":"忽略"}}`, "中国 江苏 徐州 电信", 0},
		{"重复省市", 200, `{"code":200,"data":{"ip":"2400:3200::1","country":"中国","province":"上海","city":"上海","isp":"0"}}`, "中国 上海", 0},
		{"地址不符", 200, `{"code":200,"data":{"ip":"1.1.1.1","city":"上海"}}`, "", 0},
		{"无结果", 200, `{"code":200,"data":{"ip":"2400:3200::1","country":"未知"}}`, "", 0},
		{"响应错误", 200, "bad json", "", 0},
		{"业务错误", 200, `{"code":401}`, "", 0},
		{"不可用", 503, "", "", 0},
		{"拒绝跳转", 302, "", "", 0},
		{"限流", 429, "", "", 5 * time.Second},
		{"业务限流", 200, `{"code":429}`, "", 5 * time.Second},
		{"断网", 0, "", "", 0},
	} {
		t.Run(tc.name, func(t *testing.T) {
			c := newIPDataCloud(locationTransport(func(req *http.Request) (*http.Response, error) {
				if req.Method != "GET" || req.URL.String() != "https://app.ipdatacloud.com/v2/mcp_query?source=githup&ip=2400%3A3200%3A%3A1" || req.Body != nil || len(req.Header) != 0 {
					t.Fatalf("请求包含非预期数据：%v", req)
				}
				if tc.status == 0 {
					return nil, context.DeadlineExceeded
				}
				return &http.Response{StatusCode: tc.status, Header: http.Header{"Retry-After": {"5"}, "Location": {"https://example.org"}}, Body: io.NopCloser(strings.NewReader(tc.body))}, nil
			}))
			if c.client.Timeout != 3*time.Second {
				t.Fatal("查询应在三秒内超时")
			}
			got, pause := c.lookup(t.Context(), ip)
			if got != tc.want || pause != tc.pause {
				t.Errorf("返回 %q, %v", got, pause)
			}
		})
	}
}
