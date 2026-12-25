package firewall

import (
	"elysian/server/internal/agent/kardia"
	"elysian/server/internal/agent/tools"
	domain "elysian/server/internal/firewall"
	"elysian/server/internal/seam"
)

func (s *Service) agentDescriptors() []tools.Descriptor {
	var descriptors []tools.Descriptor
	for _, spec := range []struct {
		name, action, description string
		write                     bool
	}{
		{"firewall_snapshot", "snapshot", "读取防火墙状态与规则，不含用户备注", false},
		{"firewall_rule_ensure", "rule-ensure", "审批后为业务端口补入站放行，来源为一个业务 IP 或所有 IP；id 格式为 tcp:8080:10.0.0.2 或 tcp:8080:any（对所有来源开放），禁止 SSH 与面板入口；同端口已有规则时不改动", true},
		{"firewall_ip_unblock", "ip-unblock", "审批后解封一个规范业务 IP，不关闭防火墙或扫描保护", true},
	} {
		spec := spec
		properties := map[string]tools.Schema{}
		required := []string{}
		effect := "read"
		if spec.write {
			properties["id"] = tools.Schema{Type: tools.SchemaString}
			required = append(required, "id")
			effect = "write"
		}
		descriptors = append(descriptors, tools.Descriptor{Name: spec.name, Description: spec.description, Parameters: tools.Schema{Type: tools.SchemaObject, Required: required, Properties: properties}, Metadata: tools.Metadata{Domain: "firewall", Action: spec.action, Effect: effect, Exposure: "agent", ResourceType: "firewall", ResourceKeyArgument: "id", ReadOnly: !spec.write, Default: !spec.write, Version: "1"}, Handler: func(c *kardia.Context, args tools.Arguments) (any, error) {
			id, _ := tools.StringArg(args, "id")
			switch spec.action {
			case "snapshot":
				if ctx := tools.Lifetime(c); seam.PanelScope(ctx) != "" {
					ip, _ := tools.BoolArg(args, "ip")
					return s.deps.Facade.PanelSnapshot(ctx, ip)
				}
				return s.deps.Facade.Snapshot(tools.Lifetime(c))
			case "rule-ensure":
				if ctx := tools.Lifetime(c); seam.PanelScope(ctx) != "" {
					return s.deps.Facade.CreateRule(ctx, args["rule"].(domain.RuleInput))
				}
				return s.deps.Facade.EnsureRule(tools.Lifetime(c), id)
			default:
				return s.deps.Facade.UnblockIP(tools.Lifetime(c), id)
			}
		}})
	}
	return descriptors
}

// AgentSchemas 按正式装配的默认配置返回当前工具定义，不连接业务服务。
func AgentSchemas() []tools.PublicSchema {
	return tools.AgentSchemas((&Service{}).agentDescriptors())
}
