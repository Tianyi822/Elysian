package firewall

import (
	"context"
	"elysian/server/internal/seam"
	"errors"
	"fmt"
	"net/netip"
	"strconv"
	"strings"
	"sync"

	"github.com/go-chi/chi/v5"
)

type AgentFacade struct {
	service   Service
	authorize func(context.Context) error
	ports     []int
	mu        sync.Mutex
	closeOnce sync.Once
}

func ruleSnapshot(service Service) (rootBody, error) {
	toggles, err := service.Toggles()
	if err != nil {
		return rootBody{}, err
	}
	rules, err := service.List()
	return rootBody{Toggles: toggles, Rules: rules}, err
}
func (f *AgentFacade) PanelSnapshot(ctx context.Context, ip bool) (any, error) {
	if err := f.check(ctx); err != nil {
		return nil, err
	}
	if ip {
		return f.service.ListIpRules()
	}
	return ruleSnapshot(f.service)
}
func (f *AgentFacade) CreateRule(ctx context.Context, input RuleInput) (FirewallRule, error) {
	if err := f.check(ctx); err != nil {
		return FirewallRule{}, err
	}
	f.mu.Lock()
	defer f.mu.Unlock()
	return f.service.Create(input)
}

// AssembleAgent 为 HTTP 与狭窄的 Agent 视图构造同一服务。
func AssembleAgent(deps Deps) (chi.Router, *AgentFacade, error) {
	f := &AgentFacade{authorize: deps.AgentAuthorize}
	if deps.Available {
		f.service = deps.service
		if f.service == nil {
			if deps.host != nil {
				f.service = newServiceForMode(deps.host, resolvePorts(deps.Ports), deps.Mode)
			} else {
				var err error
				f.service, err = assembleRealService(deps.DBPath, deps.Now, resolvePorts(deps.Ports), deps.Mode)
				if err != nil {
					return nil, nil, err
				}
			}
		}
	}
	p := resolvePorts(deps.Ports)
	f.ports = []int{22, p.FrontendPort, p.BackendPort}
	deps.service = f.service
	r, err := NewRouterChecked(deps)
	return r, f, err
}

func (f *AgentFacade) Available() bool { return f != nil && f.service != nil }
func (f *AgentFacade) Close(context.Context) error {
	if f != nil {
		f.closeOnce.Do(func() {
			if s, ok := f.service.(*service); ok {
				if t := s.deps.RuleTimes(); t != nil {
					t.Close()
				}
			}
		})
	}
	return nil
}
func (f *AgentFacade) check(ctx context.Context) error {
	if err := ctx.Err(); err != nil {
		return err
	}
	if !f.Available() || f.authorize == nil {
		return errors.New("防火墙能力未就绪")
	}
	return f.authorize(ctx)
}
func (f *AgentFacade) Snapshot(ctx context.Context) (any, error) {
	if err := f.check(ctx); err != nil {
		return nil, err
	}
	rules, err := f.service.List()
	if err != nil {
		return nil, errors.New("读取防火墙规则失败")
	}
	for i := range rules {
		rules[i].Note = nil
	}
	ips, err := f.service.ListIpRules()
	if err != nil {
		return nil, errors.New("读取 IP 规则失败")
	}
	for i := range ips {
		ips[i].Note = nil
	}
	toggles, err := f.service.Toggles()
	if err != nil {
		return nil, errors.New("读取防火墙状态失败")
	}
	return map[string]any{"rules": rules, "ipRules": ips, "toggles": toggles}, ctx.Err()
}

// agentAnySource 是允许任意来源地址的规则 ID 标识。
const agentAnySource = "any"

// EnsureRule 只为单个非特权业务端口添加一条入站放行规则，
// 来源可以是单个 IP 或任意地址。其完整身份就是授权目标，
// 例如 tcp:8080:10.1.2.3 或 tcp:8080:any。
func (f *AgentFacade) EnsureRule(ctx context.Context, id string) (any, error) {
	if err := f.check(ctx); err != nil {
		return nil, err
	}
	parts := strings.SplitN(id, ":", 3)
	if len(parts) != 3 || (parts[0] != "tcp" && parts[0] != "udp") {
		return nil, errors.New("业务规则标识无效")
	}
	port, err := strconv.Atoi(parts[1])
	if err != nil || port < 1024 || port > 65535 || strconv.Itoa(port) != parts[1] {
		return nil, errors.New("仅允许明确的非特权业务端口")
	}
	for _, reserved := range f.ports {
		if port == reserved {
			return nil, errors.New("不能变更系统入口规则")
		}
	}
	// 任意来源复用规则行的来源标签；单个 IP 保持授权目标的规范形式。
	source, family := SourceAllIPs, ""
	if parts[2] != agentAnySource {
		ip, err := netip.ParseAddr(parts[2])
		if err != nil || !ip.IsGlobalUnicast() || ip.IsLoopback() || ip.String() != parts[2] {
			return nil, errors.New("规则来源必须是一个规范业务 IP 或 any（所有 IP）")
		}
		source, family = parts[2], "ipv4"
		if ip.Is6() {
			family = "ipv6"
		}
	}
	f.mu.Lock()
	defer f.mu.Unlock()
	rows, err := f.service.List()
	if err != nil {
		return nil, errors.New("读取防火墙规则失败")
	}
	for _, row := range rows {
		if row.Protocol == parts[0] && row.Port == port && row.PortTo == nil && row.Policy == "allow" && row.Source == source && row.Direction == "inbound" {
			return map[string]any{"id": id, "changed": false}, nil
		}
	}
	// 每个协议和端口只允许一条入站规则：若已有范围不同，
	// 在写入前拒绝，绝不叠加或重写。
	for _, row := range rows {
		if row.Protocol == parts[0] && row.Port == port && row.Direction == "inbound" {
			return nil, errors.New(existingRuleReason(row))
		}
	}
	_, err = f.service.Create(RuleInput{Protocol: parts[0], Port: float64(port), Family: family, Policy: "allow", Direction: "inbound", Source: source})
	if err != nil {
		return nil, errors.New("添加业务放行规则失败，请回读确认实际状态")
	}
	return map[string]any{"id": id, "changed": true}, nil
}

// existingRuleReason 给出已经占用该端口的入站规则原因。
func existingRuleReason(row FirewallRule) string {
	ports := strconv.Itoa(row.Port)
	if row.PortTo != nil {
		ports = fmt.Sprintf("%s–%d", ports, *row.PortTo)
	}
	policy := "放行"
	if row.Policy == "deny" {
		policy = "拒绝"
	} else if row.Policy == "limit" {
		policy = "限连"
	}
	return fmt.Sprintf("端口 %s/%s 已有规则（入站%s，来源 %s）；同一协议的同一端口只能有一条规则，放行工具不改动已有规则，请到安全页调整", ports, row.Protocol, policy, row.Source)
}

func (f *AgentFacade) UnblockIP(ctx context.Context, id string) (any, error) {
	if err := f.check(ctx); err != nil {
		return nil, err
	}
	ip, err := netip.ParseAddr(id)
	if seam.PanelScope(ctx) == "" && (err != nil || ip.String() != id || !ip.IsGlobalUnicast()) {
		return nil, errors.New("解封目标必须是单个规范 IP")
	}
	f.mu.Lock()
	defer f.mu.Unlock()
	scan, err := f.service.UnblockIp(id)
	if seam.PanelScope(ctx) != "" {
		return scan, err
	}
	if err != nil {
		return nil, errors.New("解封 IP 失败，请回读确认实际状态")
	}
	return map[string]any{"id": id, "unblocked": true}, nil
}
