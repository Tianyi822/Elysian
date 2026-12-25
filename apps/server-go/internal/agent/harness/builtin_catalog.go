package harness

import (
	"context"
	"slices"

	"elysian/server/internal/agent/harness/catalogfrozen"
	"elysian/server/internal/agent/tools"
)

const (
	catalogChangedCode    = "tool-catalog-changed"
	catalogChangedMessage = "工具已更新或停用，本次操作未执行，请重新发送指令"
)

// 此门禁的拒绝可证明所选 handler 从未被进入。
type catalogRejection struct{ cause *Error }

func (e *catalogRejection) Error() string { return e.cause.Error() }
func (e *catalogRejection) Unwrap() error { return e.cause }

func rejectCatalog() error {
	return &catalogRejection{&Error{Status: 400, Code: catalogChangedCode, Message: catalogChangedMessage}}
}

// 旧 Run 可以继续使用仍有效的能力。只缩小模型可见范围，保留原始快照、摘要和回执。
func (m *Manager) discoverable(s CapabilitySnapshot) CapabilitySnapshot {
	if m == nil || !m.deps.EnforceFrozenCatalog {
		return s
	}
	stale := func(c Capability) bool {
		return c.Source == "builtin" && !catalogfrozen.Published(c.Name, c.CatalogDigest)
	}
	if slices.ContainsFunc(s.Tools, stale) {
		s.Tools = slices.DeleteFunc(slices.Clone(s.Tools), stale)
	}
	return s
}

func (m *Manager) currentBuiltin(schema tools.PublicSchema) bool {
	return schema.Metadata.Exposure == "agent" && (!m.deps.EnforceFrozenCatalog || catalogfrozen.ValidateCurrent(schema) == nil)
}

func (m *Manager) checkLiveBuiltin(name string) error {
	current, found := m.builtinSchema(name)
	if !found || !m.currentBuiltin(current) {
		return rejectCatalog()
	}
	return nil
}

func (m *Manager) builtinSchema(name string) (tools.PublicSchema, bool) {
	if m.deps.Tools != nil {
		for _, schema := range m.deps.Tools.Schemas() {
			if schema.Name == name {
				return schema, true
			}
		}
	}
	return tools.PublicSchema{}, false
}

// 只核验将要派发的操作。已完成的调用直接回放原回执，在途任务由所属域核实。
func (m *Manager) checkBuiltinCatalog(o Operation) error {
	if o.Capability.Source != "builtin" {
		return nil
	}
	current, found := m.builtinSchema(o.Capability.Name)
	if !found || !m.currentBuiltin(current) || !catalogfrozen.MatchesCurrent(o, current) {
		return rejectCatalog()
	}
	return nil
}

// 注册表选定真实描述符后再核对一次，避免检查与执行之间工具被替换。
func (m *Manager) bindBuiltinDescriptor(ctx context.Context, name string, op *Operation) context.Context {
	return tools.WithDispatchDescriptorCheck(ctx, func(schema tools.PublicSchema, native bool) error {
		if !native || schema.Name != name || !m.currentBuiltin(schema) || op != nil && !catalogfrozen.MatchesCurrent(*op, schema) {
			return rejectCatalog()
		}
		return nil
	})
}
