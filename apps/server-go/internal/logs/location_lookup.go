package logs

import (
	"context"
	"encoding/json"
	"io"
	"net/http"
	"net/netip"
	"net/url"
	"strconv"
	"strings"
	"time"
)

// IsGlobalUnicast 仍包含私网、运营商共享地址、文档与测试网段。
var globalIPv6 = netip.MustParsePrefix("2000::/3")
var specialLoginNetworks = []netip.Prefix{
	netip.MustParsePrefix("0.0.0.0/8"), netip.MustParsePrefix("100.64.0.0/10"),
	netip.MustParsePrefix("192.0.0.0/24"), netip.MustParsePrefix("192.0.2.0/24"),
	netip.MustParsePrefix("192.88.99.0/24"), netip.MustParsePrefix("198.18.0.0/15"),
	netip.MustParsePrefix("198.51.100.0/24"), netip.MustParsePrefix("203.0.113.0/24"),
	netip.MustParsePrefix("240.0.0.0/4"), netip.MustParsePrefix("2001::/23"),
	netip.MustParsePrefix("2001:db8::/32"), netip.MustParsePrefix("2002::/16"),
	netip.MustParsePrefix("3fff::/20"),
}

func publicLoginIP(raw string) (netip.Addr, bool) {
	ip, err := netip.ParseAddr(raw)
	if err != nil || ip.Zone() != "" {
		return netip.Addr{}, false
	}
	ip = ip.Unmap()
	if !ip.IsGlobalUnicast() || ip.IsPrivate() || (ip.Is6() && !globalIPv6.Contains(ip)) {
		return netip.Addr{}, false
	}
	for _, network := range specialLoginNetworks {
		if network.Contains(ip) {
			return netip.Addr{}, false
		}
	}
	return ip, true
}

type ipDataCloud struct {
	client http.Client
}

func newIPDataCloud(transport http.RoundTripper) *ipDataCloud {
	return &ipDataCloud{client: http.Client{
		Transport: transport,
		Timeout:   3 * time.Second,
		// 不把登录 IP 转发给重定向目标。
		CheckRedirect: func(*http.Request, []*http.Request) error { return http.ErrUseLastResponse },
	}}
}

// IP 数据云免密接口规定来源值拼作 githup。只发送待查 IP，不转发登录请求头。
func (c *ipDataCloud) lookup(ctx context.Context, ip netip.Addr) (string, time.Duration) {
	const endpoint = "https://app.ipdatacloud.com/v2/mcp_query?source=githup&ip="
	req, err := http.NewRequestWithContext(ctx, http.MethodGet, endpoint+url.QueryEscape(ip.String()), nil)
	if err != nil {
		return "", 0
	}
	res, err := c.client.Do(req)
	if err != nil {
		return "", 0
	}
	defer res.Body.Close()
	if res.StatusCode == http.StatusTooManyRequests {
		return "", locationRetryAfter(res.Header.Get("Retry-After"))
	}
	if res.StatusCode != http.StatusOK {
		return "", 0
	}
	var result struct {
		Code int
		Data struct {
			IP                           netip.Addr
			Country, Province, City, ISP string
		}
	}
	if err := json.NewDecoder(io.LimitReader(res.Body, 16<<10)).Decode(&result); err != nil {
		return "", 0
	}
	if result.Code == http.StatusTooManyRequests {
		return "", locationRetryAfter(res.Header.Get("Retry-After"))
	}
	data := result.Data
	if result.Code != 200 || data.IP.Unmap() != ip {
		return "", 0
	}
	var parts []string
	for _, field := range []string{data.Country, data.Province, data.City, data.ISP} {
		part := strings.TrimSpace(field)
		if part == "" || part == "0" || part == unknownAddress || (len(parts) > 0 && part == parts[len(parts)-1]) {
			continue
		}
		parts = append(parts, part)
	}
	return NormalizeSingleLine(strings.Join(parts, " "), logLocationMaxLength), 0
}

func locationRetryAfter(value string) time.Duration {
	if seconds, err := strconv.ParseUint(value, 10, 32); err == nil && seconds > 0 {
		return time.Duration(seconds) * time.Second
	}
	if until, err := http.ParseTime(value); err == nil && until.After(time.Now()) {
		return time.Until(until)
	}
	return time.Minute
}
