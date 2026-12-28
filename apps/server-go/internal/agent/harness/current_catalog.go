package harness

import (
	"slices"
	"strings"
)

// 只在读出保存的环境时过滤失效内置工具。扩展别名和工作区能力仍由各自的固定目录核验。
func (m *Manager) filterSavedTools(env *Environment) {
	available := map[string]bool{}
	if m.deps.Tools != nil {
		for _, schema := range m.deps.Tools.Schemas() {
			if schema.Metadata.Exposure == "agent" {
				available[schema.Name] = true
			}
		}
	}
	unavailable := func(name string) bool {
		if available[name] || strings.HasPrefix(name, "mcp_") || strings.HasPrefix(name, "skill_") ||
			strings.HasPrefix(name, "resource_") || strings.HasPrefix(name, "prompt_") {
			return false
		}
		_, workspace := taskWorkspaceCapability(name)
		return !workspace
	}
	env.Tools = slices.DeleteFunc(env.Tools, unavailable)
	env.TrustedReadOnly = slices.DeleteFunc(env.TrustedReadOnly, unavailable)
}

var hostTools = []string{"host_exec", "host_process_output", "host_process_cancel"}

var cronTools = []string{
	"cron_list", "cron_get", "cron_runs_list", "cron_run_logs",
	"cron_create", "cron_update", "cron_toggle", "cron_delete",
	"cron_run_now", "cron_run_cancel",
}

// 普通聊天按已装配的当前目录补齐审核过的配套工具，不修改持久记录。
func (m *Manager) withCurrentAgentTools(env Environment) Environment {
	env = m.withDatabaseTools(env)
	env = m.withDockerTools(env)
	available := map[string]bool{}
	website := map[string]bool{}
	if m.deps.Tools != nil {
		for _, schema := range m.deps.Tools.Schemas() {
			if schema.Metadata.Exposure == "agent" &&
				(!contains(hostTools, schema.Name) || schema.Metadata.Domain == "host") &&
				(!contains(cronTools, schema.Name) || schema.Metadata.Domain == "cron") {
				available[schema.Name] = true
				if schema.Metadata.Domain == "website" {
					website[schema.Name] = true
				}
			}
		}
	}
	// 宿主执行或定时任务服务可能未装配或已停用。不能让失效的选择或信任阻断会话。
	missingUnavailable := func(name string) bool {
		return (contains(hostTools, name) || contains(cronTools, name)) && !available[name]
	}
	env.Tools = slices.DeleteFunc(slices.Clone(env.Tools), missingUnavailable)
	env.TrustedReadOnly = slices.DeleteFunc(slices.Clone(env.TrustedReadOnly), missingUnavailable)
	selected := map[string]bool{}
	for _, name := range env.Tools {
		selected[name] = true
	}
	// 已选择部署或日志的会话使用当前配套工具。只读选择不增加写操作。
	if selected["website_deployment_submit"] && website["website_deployment_submit"] {
		for _, name := range []string{"website_sources_list", "website_deployment_resume", "website_power"} {
			if website[name] && !selected[name] {
				env.Tools = append(env.Tools, name)
			}
		}
	}
	if selected["website_logs"] && website["website_logs"] && website["website_access_logs"] && !selected["website_access_logs"] {
		env.Tools = append(env.Tools, "website_access_logs")
	}
	for _, name := range hostTools {
		if available[name] && !selected[name] {
			env.Tools = append(env.Tools, name)
		}
	}
	for _, name := range cronTools {
		if available[name] && !selected[name] {
			env.Tools = append(env.Tools, name)
		}
	}
	return env
}
