package harness

import (
	"context"

	"elysian/server/internal/agent/harness/catalogfrozen"
	hstate "elysian/server/internal/agent/harness/state"
	"elysian/server/internal/agent/tools"
)

const catalogChangedCode = "tool-catalog-changed"

// A rejection from this gate proves the selected handler was never entered.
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
	return catalogfrozen.Compatible(o, current, snapshot.AuthorizationMode != AuthorizationOnDemand)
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
