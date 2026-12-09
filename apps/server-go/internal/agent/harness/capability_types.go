package harness

import (
	"context"
	"encoding/json"

	"elysian/server/internal/agent/execution"
	execconfig "elysian/server/internal/agent/execution/config"
	"elysian/server/internal/agent/harness/skills"
	"elysian/server/internal/agent/harness/workspace"
	"elysian/server/internal/agent/mcp"
	"elysian/server/internal/agent/tools"
)

const StateWaitingApproval = "waiting-approval"
const StateWaitingResource = "waiting-resource"
const StateWaitingTask = "waiting-task"
const StateWaitingRecovery = "waiting-recovery"

type CapabilityResult struct {
	Task          *tools.TaskReference
	Value         json.RawMessage
	Truncated     bool
	BusinessError *Failure
	Unknown       bool
	Context       *ContextItem
	Workspace     *workspace.Version
}

type operationPreparer interface {
	Prepare(context.Context, CapabilitySnapshot, Operation) (Operation, error)
}

type operationDispatchChecker interface {
	DispatchCheck(context.Context, CapabilitySnapshot, Operation) error
}

type operationScopeCloser interface {
	CloseOperation(context.Context, Operation) error
}

// Catalog 固定可用契约并执行派发前撤销检查；所有副作用始终在父进程。
type CapabilityCatalog interface {
	Snapshot(context.Context, Environment) (CapabilitySnapshot, error)
	Validate(Capability, json.RawMessage) error
	Check(context.Context, CapabilitySnapshot, Operation) error
	Execute(context.Context, CapabilitySnapshot, Operation) (CapabilityResult, error)
}

// AgentCatalog exposes the services used by Agent discovery, authorization and dispatch.
type AgentCatalog interface {
	CapabilityCatalog
	SnapshotForAgent(context.Context, Environment, bool) (CapabilitySnapshot, error)
	ExtensionServices() *ExtensionServices
	ExtensionStatus() (skills, mcp, execution RuntimeCapability)
	ExecuteBackend(context.Context, CapabilitySnapshot, Operation) (CapabilityResult, error)
}

// ExtensionServices is the local extension adapter's dependency view.
// A nil view means the catalog does not provide local extension services.
type ExtensionServices struct {
	Skills          *skills.Store
	Servers         *mcp.Store
	MCP             *mcp.Client
	Config          *execconfig.Store
	Executor        *execution.Executor
	Workspaces      *workspace.Store
	SkillsReason    string
	MCPReason       string
	ExecutionReason string
}

func (m *Manager) extensionServices() *ExtensionServices {
	if m.deps.Catalog == nil {
		return nil
	}
	return m.deps.Catalog.ExtensionServices()
}
