package harness

import (
	"context"
	"encoding/json"
	"fmt"

	"elysian/server/internal/agent/harness/catalogfrozen"
	hstate "elysian/server/internal/agent/harness/state"
	"elysian/server/internal/agent/mcp"
	"elysian/server/internal/agent/tools"
)

const catalogChangedCode = "tool-catalog-changed"

// 此门禁的拒绝可证明所选 handler 从未被进入。
type catalogRejection struct{ cause *Error }

func (e *catalogRejection) Error() string { return e.cause.Error() }
func (e *catalogRejection) Unwrap() error { return e.cause }

func rejectCatalog(name string) error {
	return &catalogRejection{&Error{
		Status: 400, Code: catalogChangedCode,
		Message: "工具 " + name + " 与已登记的派发目录不符，本次未执行",
	}}
}

func (m *Manager) checkLiveBuiltin(name string) error {
	if !m.deps.EnforceFrozenCatalog || !catalogfrozen.Governed(name) {
		return nil
	}
	current, found := m.builtinSchema(name)
	if !found || catalogfrozen.ValidateCurrent(current) != nil {
		return rejectCatalog(name)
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

func (m *Manager) checkBuiltinCatalog(snapshot CapabilitySnapshot, o Operation) error {
	c := o.Capability
	if c.Source != "builtin" {
		return nil
	}
	enforced := m.deps.EnforceFrozenCatalog && catalogfrozen.Governed(c.Name)
	if !enforced && c.CatalogDigest == "" {
		return nil
	}
	current, found := m.builtinSchema(c.Name)
	if !found || enforced && catalogfrozen.ValidateCurrent(current) != nil ||
		!matchesBuiltinCatalog(snapshot, o, current, enforced) {
		return rejectCatalog(c.Name)
	}
	return nil
}

func matchesBuiltinCatalog(snapshot CapabilitySnapshot, o Operation, current tools.PublicSchema, enforced bool) bool {
	digest := o.Capability.CatalogDigest
	if digest == "" || digest == hstate.DigestJSON(current) {
		return !enforced || catalogfrozen.MatchesCurrent(o, current)
	}
	if compatibleLegacyPanelHistory(o, current) {
		return true
	}
	return catalogfrozen.Compatible(o, current, snapshot.AuthorizationMode != AuthorizationOnDemand)
}

// compatibleLegacyPanelHistory preserves the exact v1 history descriptor and
// argument validation for Runs created before the source parameter was added.
func compatibleLegacyPanelHistory(operation Operation, current tools.PublicSchema) bool {
	if current.Name != "panel_update_history" || current.Metadata.Version != "2" || current.Metadata.ReadOnly != true {
		return false
	}
	legacy := tools.PublicSchema{
		Name:        "panel_update_history",
		Description: fmt.Sprintf("列出所选策略下的上游提交标题，缺省 %d 条", 20),
		Parameters: tools.Schema{
			Type:     tools.SchemaObject,
			Required: []string{"channel"},
			Properties: map[string]tools.Schema{
				"channel": {Type: tools.SchemaString, Enum: tools.EnumOf("commit", "release"), Description: "更新策略"},
				"limit":   {Type: tools.SchemaInteger, Description: "条数上限，缺省用配置值"},
			},
		}.JSONSchema(),
		Metadata: tools.Metadata{Domain: "panel", Action: "panel_update_history", Effect: "read", Exposure: "agent", ReadOnly: true, Default: true, Version: "1"},
	}
	if operation.Capability.CatalogDigest != hstate.DigestJSON(legacy) ||
		legacyOperationDigest(operation) != operation.Capability.CatalogDigest ||
		operation.Capability.Metadata != legacy.Metadata || operation.Capability.Description != legacy.Description {
		return false
	}
	if err := mcp.Validate(operation.Capability.Parameters, json.RawMessage(operation.ArgumentsJSON)); err != nil {
		return false
	}
	return true
}

func legacyOperationDigest(operation Operation) string {
	frozen := tools.PublicSchema{Name: operation.Capability.Name, Description: operation.Capability.Description, Metadata: operation.Capability.Metadata}
	if json.Unmarshal(operation.Capability.Parameters, &frozen.Parameters) != nil || frozen.Parameters == nil {
		return ""
	}
	return hstate.DigestJSON(frozen)
}

func (m *Manager) bindBuiltinDescriptor(ctx context.Context, name string, matches func(tools.PublicSchema) bool) context.Context {
	if !m.deps.EnforceFrozenCatalog || !catalogfrozen.Governed(name) {
		return ctx
	}
	return tools.WithDispatchDescriptorCheck(ctx, func(schema tools.PublicSchema, native bool) error {
		if !native || schema.Name != name || catalogfrozen.ValidateCurrent(schema) != nil || matches != nil && !matches(schema) {
			return rejectCatalog(name)
		}
		return nil
	})
}
