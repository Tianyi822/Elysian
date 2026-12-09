package harness

import (
	"sort"

	"elysian/server/internal/agent/toolmeta"
	"elysian/server/internal/agent/tools"
)

// ordinaryDatabaseTool 是当前聊天可用的数据库工具精确名单。新建会话默认
// 带入；续聊与编辑重发经 withDatabaseTools 补齐，否则模型会被 create_service 的指引引向一个
// 搜不到的部署工具。与 Docker 工具同法：只补已审核的名字，不回写会话环境。
func ordinaryDatabaseTool(s tools.PublicSchema) bool {
	if s.Metadata.Domain != "database" || s.Metadata.Exposure != "agent" {
		return false
	}
	switch s.Name {
	case "database_instances", "database_instance_create", "database_provision", toolmeta.DatabaseInstanceCheck, toolmeta.DatabaseLogicalDelete, toolmeta.DatabaseInstanceDelete:
		return true
	}
	return false
}

// withDatabaseTools 在环境副本中补齐已审核的数据库工具；保存的环境与已接受快照不变。
func (m *Manager) withDatabaseTools(env Environment) Environment {
	if m.deps.Tools == nil {
		return env
	}
	var names []string
	for _, schema := range m.deps.Tools.Schemas() {
		if ordinaryDatabaseTool(schema) && !contains(env.Tools, schema.Name) {
			names = append(names, schema.Name)
		}
	}
	if len(names) == 0 {
		return env
	}
	sort.Strings(names)
	env.Tools = append(append([]string(nil), env.Tools...), names...)
	return env
}

func retiredDatabaseTool(name string) bool { return toolmeta.RetiredDatabase(name) }
