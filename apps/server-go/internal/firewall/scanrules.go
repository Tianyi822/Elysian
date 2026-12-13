package firewall

import (
	"fmt"
	"regexp"
	"sort"
	"strconv"
	"strings"

	"elysian/server/internal/firewall/dockerpolicy"
	"elysian/server/internal/shared"
)

// 端口防扫描的规则段与内核数据解析（scanRules.ts 等价物）。机制是内核 xt_recent 的
// 双名单 jail：监控端口的 TCP 新连接按源 IP 记入跟踪名单（--set）；判定窗口内达到
// 阈值 → 记入封锁名单并丢弃；已在封锁名单且未过封禁期 → 直接丢弃。封锁名单读
// /proc/net/xt_recent/ELYSIAN_SCAN_BANNED{,6}，解封即向该文件写「-IP」；拦截计数读
// iptables/ip6tables 规则包计数。开关状态与配置都以规则段文本为准——配置就持久化
// 在规则里。

const scanMarker = dockerpolicy.ScanMarker

const (
	// ScanBannedRecentPath v4 封锁名单的内核 recent 文件。
	ScanBannedRecentPath = "/proc/net/xt_recent/ELYSIAN_SCAN_BANNED"
	// ScanBanned6RecentPath v6 封锁名单的内核 recent 文件。
	ScanBanned6RecentPath = "/proc/net/xt_recent/ELYSIAN_SCAN_BANNED6"
)

var (
	reRecentSrc = regexp.MustCompile(`^src=(\S+)`)
)

// validateScanConfig 校验防扫描配置；不合法返回中文 400。判据是纯函数、不依赖开关
// 状态，因此调用方可以先校验请求再判前置状态：面板端口这条保底判据在「防扫描
// 未启用」时同样拦得住。校验通过时返回端口升序排序后的副本（落规则用）。
func validateScanConfig(config ScanConfig, protectedPorts ...int) (ScanConfig, error) {
	invalid := len(config.Ports) == 0
	for _, port := range config.Ports {
		if !jsIsInteger(port) || port < 1 || port > 65535 {
			invalid = true
			break
		}
	}
	if invalid {
		return ScanConfig{}, shared.InvalidRequest("监控端口无效：应为 1–65535 的端口列表")
	}
	// DROP 规则挂在 ufw-before-input 链里，先于保底放行匹配：监控面板端口会把面板
	// 客户端 IP 封进黑名单，且封禁后连解封端点本身都不可达。
	for _, port := range config.Ports {
		if coversPanelPort(port, nil, protectedPorts...) {
			return ScanConfig{}, shared.InvalidRequest(fmt.Sprintf("面板端口不允许加入防扫描监控：%d 是工作台自身的访问通道", int(port)))
		}
	}
	if len(config.Ports) > 15 {
		return ScanConfig{}, shared.InvalidRequest(fmt.Sprintf("监控端口过多：%d 个（最多 15 个端口，内核 multiport 匹配上限）", len(config.Ports)))
	}
	if !jsIsInteger(config.WindowSeconds) || config.WindowSeconds < 10 || config.WindowSeconds > 3600 {
		return ScanConfig{}, shared.InvalidRequest(fmt.Sprintf("判定窗口无效：%s（应为 10–3600 秒）", jsNumberToString(config.WindowSeconds)))
	}
	if !jsIsInteger(config.HitCount) || config.HitCount < 3 || config.HitCount > 1000 {
		return ScanConfig{}, shared.InvalidRequest(fmt.Sprintf("阈值无效：%s（应为 3–1000 次）", jsNumberToString(config.HitCount)))
	}
	if !jsIsInteger(config.BanSeconds) || config.BanSeconds < 60 || config.BanSeconds > 86400 {
		return ScanConfig{}, shared.InvalidRequest(fmt.Sprintf("封禁时长无效：%s（应为 60–86400 秒）", jsNumberToString(config.BanSeconds)))
	}
	ports := make([]float64, len(config.Ports))
	copy(ports, config.Ports)
	sort.SliceStable(ports, func(i, j int) bool { return ports[i] < ports[j] })
	return ScanConfig{Ports: ports, WindowSeconds: config.WindowSeconds, HitCount: config.HitCount, BanSeconds: config.BanSeconds}, nil
}

// scanSectionLines 完整的 v4 规则段文本（含首尾标记注释）；配置非法时返回错误。
func scanSectionLines(config ...ScanConfig) ([]string, error) {
	cfg := DefaultScanConfig()
	if len(config) > 0 {
		cfg = config[0]
	}
	valid, err := validateScanConfig(cfg)
	if err != nil {
		return nil, err
	}
	return append([]string{scanMarker}, append(dockerpolicy.ScanLines(valid, "v4"), scanMarker)...), nil
}

func parseScanSection(text string) dockerpolicy.ScanSection {
	return dockerpolicy.ParseScanSection(text)
}

// setScanSection 启用/停用并落配置：插进 filter 表的 COMMIT 之前（转发段的 *nat 块
// 另有 COMMIT，不能锚错表）；family 取 "v4" 或 "v6"（链名与名单名不同）。
func setScanSection(beforeRules string, enabled bool, config ScanConfig, family string, ports ...int) (string, error) {
	withoutSection := removeMarkedSection(beforeRules, scanMarker)
	if !enabled {
		return withoutSection, nil
	}

	valid, err := validateScanConfig(config, ports...)
	if err != nil {
		return "", err
	}
	return dockerpolicy.InsertScanSection(withoutSection, valid, family)
}

// parseRecentList 解析 /proc/net/xt_recent/<banned> 的封锁名单，行形如：
// `src=203.0.113.9 ttl: 64 last_seen: 5123456 oldest_pkt: 1 newest_pkt: 5123456`。
func parseRecentList(recentText string) []string {
	ips := []string{}
	for _, line := range strings.Split(recentText, "\n") {
		m := reRecentSrc.FindStringSubmatch(strings.TrimSpace(line))
		if m != nil {
			ips = append(ips, m[1])
		}
	}
	return ips
}

// validateUnblockIp 解封参数校验：必须是合法 IP（内核 recent 名单不接受网段）。
// 非法时返回中文 500 错误（写内核接口的系统侧失败，不是请求体形态问题）。
func validateUnblockIp(ip string) (string, error) {
	trimmed := strings.TrimSpace(ip)
	if !isValidFirewallAddress(trimmed) || strings.Contains(trimmed, "/") {
		return "", fmt.Errorf("IP 无效：%s（应为合法 IP，不含网段）", ip)
	}
	return trimmed, nil
}

// parseDropCounter 从 `iptables -L <chain> -nvx` 输出解析防扫描 DROP 规则的累计拦截
// 包数（双 DROP 规则求和：封禁期丢弃 + 触发阈值那一次丢弃）。
func parseDropCounter(listOutput string) int {
	total := 0
	for _, line := range strings.Split(listOutput, "\n") {
		if !strings.Contains(line, "ELYSIAN_SCAN") || !strings.Contains(line, "DROP") {
			continue
		}
		columns := strings.Fields(strings.TrimSpace(line))
		if len(columns) == 0 {
			continue
		}
		pkts, err := strconv.Atoi(columns[0])
		if err != nil {
			continue
		}
		total += pkts
	}
	return total
}
