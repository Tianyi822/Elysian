package harness

import (
	"strings"

	"elysian/server/internal/agent/harness/state"
	"elysian/server/internal/agent/toolmeta"
)

const (
	PermissionAsk           = state.PermissionAsk
	PermissionAssist        = state.PermissionAssist
	PermissionFull          = state.PermissionFull
	PermissionPolicyVersion = state.PermissionPolicyVersion
)

func normalizePermissionMode(mode PermissionMode) (PermissionMode, error) {
	if mode == "" {
		return PermissionAsk, nil
	}
	switch mode {
	case PermissionAsk, PermissionAssist, PermissionFull:
		return mode, nil
	default:
		return "", bad("invalid-permission-mode", "权限模式必须为 ask、assist 或 full")
	}
}

// 省略 mode 与显式 ask 共用旧幂等表示。
func canonicalPermissionMode(mode PermissionMode) PermissionMode {
	if mode == PermissionAsk {
		return ""
	}
	return mode
}

// 此 allowlist 归 harness 所有；仅凭插件的 readOnly 标注
// 不能把新操作变成免审批的平台读取。
func confirmedPlatformRead(c Capability) bool {
	if !c.ReadOnly {
		return false
	}
	if allowed(c.Name) {
		return true
	}
	if c.Metadata.Exposure != "agent" || !c.Metadata.ReadOnly {
		return false
	}
	switch c.Name {
	case "file_list", "file_read", "security_snapshot", "security_users", "security_login_records",
		"firewall_snapshot", "firewall_connections", "firewall_stats", "database_instances", toolmeta.DatabaseInstanceCheck,
		toolmeta.DatabaseList, toolmeta.DatabaseMetadata, toolmeta.DatabaseDiscover, toolmeta.DatabaseMetrics, toolmeta.DatabaseTaskStatus, toolmeta.DatabaseTaskLogs,
		"logs_read", "platform_memory", "platform_metrics", "platform_sample", "platform_dependencies", "panel_info", "panel_update_check", "panel_update_history", "web_fetch",
		"registry_host_check", "docker_host_capacity", "docker_registry_list", "docker_registry_probe", "docker_context_view", "docker_container_inspect", "docker_image_inspect", "docker_image_search", "docker_image_tags", "docker_image_pull_get", "docker_image_pull_logs", "docker_container_logs", "docker_container_stats", "docker_container_recreate_preview", "docker_networks_list", "docker_volumes_list", "website_list", "caddy_config_current", "website_runtimes", "website_source_get", "website_source_analysis",
		"website_deployments_list", "website_deployment_get", "website_deployment_logs", "website_logs", "website_sources_list", "website_access_logs":
		return true
	}
	return false
}

func operationDecision(s CapabilitySnapshot, o Operation) (bool, string) {
	c := o.Capability
	if c.Source == "builtin" {
		switch c.Name {
		case "host_exec":
			if o.HostPlan != nil && o.HostPlan.ReadOnly {
				return true, "trusted-read-only"
			}
			return false, "human-approval"
		case "host_process_cancel":
			return false, "human-approval"
		case "host_process_output":
			return true, "trusted-read-only"
		}
	}
	if c.Source == "builtin" && c.Metadata.Exposure != "" && c.Metadata.Exposure != "agent" {
		return false, "human-approval"
	}
	if trusted(s, c) {
		return true, "trusted-read-only"
	}
	// 外部 capability 保留其独立的显式信任／审批规则。
	managed := s.PolicyVersion == PermissionPolicyVersion && strings.HasPrefix(c.Source, "mcp-") || c.Source == "workspace" || c.Source == "builtin"
	if !managed {
		return false, "human-approval"
	}
	mode, _ := normalizePermissionMode(s.PermissionMode)
	if mode == PermissionFull {
		return true, "full-authorized"
	}
	if mode == PermissionAssist {
		if c.Source == "workspace" && !c.ReadOnly {
			return true, "assist-workspace"
		}
	}
	return false, "human-approval"
}
