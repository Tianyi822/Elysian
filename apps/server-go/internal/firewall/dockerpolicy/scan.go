package dockerpolicy

import (
	"fmt"
	"regexp"
	"strconv"
	"strings"
)

// ScanConfig 防扫描配置。字段用 float64 承载路由层 Number() 宽进的结果
// （字符串数字可过、垃圾变 NaN，由 ValidateScanConfig 拒）。
type ScanConfig struct {
	Ports         []float64 `json:"ports"`
	WindowSeconds float64   `json:"windowSeconds"`
	HitCount      float64   `json:"hitCount"`
	BanSeconds    float64   `json:"banSeconds"`
}

// DefaultScanConfig 防扫描默认配置：扫描高发端口、60 秒窗口 8 次阈值、1 小时封禁。
func DefaultScanConfig() ScanConfig {
	return ScanConfig{
		Ports:         []float64{22, 23, 3306, 3389, 5900, 6379},
		WindowSeconds: 60,
		HitCount:      8,
		BanSeconds:    3600,
	}
}

const ScanMarker = "### ELYSIAN 端口防扫描（自动管理，勿手工编辑）###"

// scanTables v4/v6 的链名、跟踪与封锁名单名（内核 recent 名单按名字隔离）。
type ScanTableNames struct {
	Chain  string
	Track  string
	Banned string
}

var scanTables = map[string]ScanTableNames{
	"v4": {Chain: "ufw-before-input", Track: "ELYSIAN_SCAN", Banned: "ELYSIAN_SCAN_BANNED"},
	"v6": {Chain: "ufw6-before-input", Track: "ELYSIAN_SCAN6", Banned: "ELYSIAN_SCAN_BANNED6"},
}

func ScanTable(family string) ScanTableNames { return scanTables[family] }

var (
	reScanConfig = regexp.MustCompile(`--dports ([\d,]+).*?--rcheck --seconds (\d+) --hitcount (\d+)`)
	reScanBan    = regexp.MustCompile(`--name ELYSIAN_SCAN_BANNED6? --rcheck --seconds (\d+)`)
)

func ScanLines(config ScanConfig, family string) []string {
	tables := scanTables[family]
	ports := make([]string, len(config.Ports))
	for i, p := range config.Ports {
		ports[i] = strconv.FormatInt(int64(p), 10)
	}
	portList := strings.Join(ports, ",")
	return []string{
		fmt.Sprintf(`-A %s -p tcp -m multiport --dports %s -m conntrack --ctstate NEW -m recent --name %s --rcheck --seconds %d -j DROP`,
			tables.Chain, portList, tables.Banned, int64(config.BanSeconds)),
		fmt.Sprintf(`-A %s -p tcp -m multiport --dports %s -m conntrack --ctstate NEW -m recent --name %s --rcheck --seconds %d --hitcount %d -m recent --name %s --set -j DROP`,
			tables.Chain, portList, tables.Track, int64(config.WindowSeconds), int64(config.HitCount), tables.Banned),
		fmt.Sprintf(`-A %s -p tcp -m multiport --dports %s -m conntrack --ctstate NEW -m recent --name %s --set`,
			tables.Chain, portList, tables.Track),
	}
}

// ScanSection 规则段解析结果：开关状态与配置。
type ScanSection struct {
	Enabled bool
	Config  ScanConfig
}

// ParseScanSection 防扫描是否启用：规则文件里存在规则段；配置从规则文本解析回，
// 缺省回落默认配置。
func ParseScanSection(beforeRules string) ScanSection {
	if countMarkers(beforeRules, ScanMarker) < 2 {
		return ScanSection{Enabled: false, Config: DefaultScanConfig()}
	}

	configMatch := reScanConfig.FindStringSubmatch(beforeRules)
	banMatch := reScanBan.FindStringSubmatch(beforeRules)
	var ports []float64
	if configMatch != nil {
		for _, text := range strings.Split(configMatch[1], ",") {
			port, err := strconv.ParseFloat(text, 64)
			if err == nil {
				ports = append(ports, port)
			}
		}
	}
	if len(ports) == 0 {
		ports = append([]float64{}, DefaultScanConfig().Ports...)
	}
	window := float64(DefaultScanConfig().WindowSeconds)
	hit := float64(DefaultScanConfig().HitCount)
	ban := float64(DefaultScanConfig().BanSeconds)
	if configMatch != nil {
		if v, err := strconv.ParseFloat(configMatch[2], 64); err == nil && v != 0 {
			window = v
		}
		if v, err := strconv.ParseFloat(configMatch[3], 64); err == nil && v != 0 {
			hit = v
		}
	}
	if banMatch != nil {
		if v, err := strconv.ParseFloat(banMatch[1], 64); err == nil && v != 0 {
			ban = v
		}
	}
	return ScanSection{Enabled: true, Config: ScanConfig{Ports: ports, WindowSeconds: window, HitCount: hit, BanSeconds: ban}}
}

// InsertScanSection 使用已经过校验的配置写入去除旧段后的规则。
func InsertScanSection(withoutSection string, valid ScanConfig, family string) (string, error) {
	lines := strings.Split(withoutSection, "\n")
	commitIndex := findFilterCommitIndex(lines)
	if commitIndex == -1 {
		return "", fmt.Errorf("before.rules 格式无效：找不到 filter 表的 COMMIT 行")
	}
	inserted := append([]string{ScanMarker}, ScanLines(valid, family)...)
	inserted = append(inserted, ScanMarker)
	lines = append(lines[:commitIndex], append(inserted, lines[commitIndex:]...)...)
	return strings.Join(lines, "\n"), nil
}

// findFilterCommitIndex filter 表块的结束 COMMIT：从 `*filter` 行往后找第一个 COMMIT。
func findFilterCommitIndex(lines []string) int {
	filterStart := -1
	for i, line := range lines {
		if strings.TrimSpace(line) == "*filter" {
			filterStart = i
			break
		}
	}
	if filterStart == -1 {
		return -1
	}
	for i := filterStart + 1; i < len(lines); i++ {
		if strings.TrimSpace(lines[i]) == "COMMIT" {
			return i
		}
	}
	return -1
}

func countMarkers(text string, marker string) int {
	count := 0
	for _, line := range strings.Split(text, "\n") {
		if strings.TrimSpace(line) == marker {
			count++
		}
	}
	return count
}
