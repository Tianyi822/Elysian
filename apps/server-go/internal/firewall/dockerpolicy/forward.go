package dockerpolicy

import (
	"regexp"
	"strconv"
	"strings"
)

const (
	ForwardMarker = "### ELYSIAN 端口转发（自动管理，勿手工编辑）###"
	// ForwardCommentPrefix 内核里属于本面板的 nat 规则标记（comment 前缀）。
	ForwardCommentPrefix = "ELYSIAN-FWD"
)

var reNatRuleLine = regexp.MustCompile(`^-A PREROUTING -p (tcp|udp) --dport (\d{1,5}(?::\d{1,5})?) -m comment --comment "([^"]*)" -j DNAT --to-destination ([\d.]+):(\d{1,5})$`)

// ForwardSpec 一条端口转发规范。
type ForwardSpec struct {
	Protocol   string // tcp | udp
	Port       string // 外部端口或端口段（'1000:2000'）
	TargetHost string
	TargetPort int
	Note       *string
}

// NoteFromForwardComment 从 comment 还原用户备注；非本面板标记的返回 nil。
func NoteFromForwardComment(comment string) *string {
	if !strings.HasPrefix(comment, ForwardCommentPrefix) {
		return nil
	}
	rest := strings.TrimSpace(comment[len(ForwardCommentPrefix):])
	if rest == "" {
		return nil
	}
	return &rest
}

// parseRuleLine 从 before.rules 的一行解析回规范；非本段规则返回 nil。
func parseRuleLine(line string) *ForwardSpec {
	m := reNatRuleLine.FindStringSubmatch(line)
	if m == nil {
		return nil
	}
	note := NoteFromForwardComment(m[3])
	if note == nil && m[3] != ForwardCommentPrefix {
		return nil
	}
	tport, err := strconv.Atoi(m[5])
	if err != nil {
		return nil
	}
	return &ForwardSpec{
		Protocol:   m[1],
		Port:       m[2],
		TargetHost: m[4],
		TargetPort: tport,
		Note:       note,
	}
}

// ParseForwardSection 解析整个 before.rules 里的转发段为规范列表；无段返回空。
func ParseForwardSection(beforeRules string) []ForwardSpec {
	section := extractMarkedSection(beforeRules, ForwardMarker)
	specs := []ForwardSpec{}
	for _, line := range section {
		if spec := parseRuleLine(line); spec != nil {
			specs = append(specs, *spec)
		}
	}
	return specs
}

// extractMarkedSection 取首尾标记之间的内容（不含标记行）；找不到成对标记返回 nil。
func extractMarkedSection(text string, marker string) []string {
	lines := strings.Split(text, "\n")
	start := -1
	for i, line := range lines {
		if strings.TrimSpace(line) == marker {
			start = i
			break
		}
	}
	if start == -1 {
		return nil
	}
	for i := start + 1; i < len(lines); i++ {
		if strings.TrimSpace(lines[i]) == marker {
			return lines[start+1 : i]
		}
	}
	return nil
}
