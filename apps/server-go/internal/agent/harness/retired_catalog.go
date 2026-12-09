package harness

import "elysian/server/internal/agent/toolmeta"

// retiredFromNewChats 汇总新普通聊天不再注入的平台工具判定。
func retiredFromNewChats(name string) bool {
	if _, ok := toolmeta.PlatformReplacement(name); ok {
		return true
	}
	return retiredDatabaseTool(name)
}

// withCurrentAgentTools 在环境副本中承接退役工具；新 Run 与目录共用派生，
// 旧环境和已接受快照保持不变。旧只读信任不迁移到承接工具。
func (m *Manager) withCurrentAgentTools(env Environment) Environment {
	env = m.withDatabaseTools(env)
	env = m.withDockerTools(env)
	available := map[string]bool{}
	if m.deps.Tools != nil {
		for _, schema := range m.deps.Tools.Schemas() {
			if schema.Metadata.Exposure == "agent" {
				available[schema.Name] = true
			}
		}
	}
	selected := map[string]bool{}
	for _, name := range env.Tools {
		if !retiredFromNewChats(name) {
			selected[name] = true
		}
	}
	if env.Tools != nil {
		current := make([]string, 0, len(env.Tools))
		for _, name := range env.Tools {
			if replacement, retired := toolmeta.PlatformReplacement(name); retired {
				if available[replacement] && !selected[replacement] {
					current = append(current, replacement)
					selected[replacement] = true
				}
			} else if !retiredDatabaseTool(name) {
				current = append(current, name)
			}
		}
		env.Tools = current
	}
	if env.TrustedReadOnly != nil {
		trusted := make([]string, 0, len(env.TrustedReadOnly))
		for _, name := range env.TrustedReadOnly {
			if !retiredFromNewChats(name) {
				trusted = append(trusted, name)
			}
		}
		env.TrustedReadOnly = trusted
	}
	return env
}
