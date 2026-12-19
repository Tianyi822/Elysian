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

// AgentCatalog 暴露 Agent 发现、授权与派发所使用的服务。
type AgentCatalog interface {
	SnapshotForAgent(context.Context, Environment, bool) (CapabilitySnapshot, error)
	Validate(Capability, json.RawMessage) error
	Check(context.Context, CapabilitySnapshot, Operation) error
	ExtensionServices() *ExtensionServices
	ExtensionStatus() (skills, mcp, execution RuntimeCapability)
	ExecuteBackend(context.Context, CapabilitySnapshot, Operation) (CapabilityResult, error)
}

// ExtensionServices 是本地扩展适配器的依赖视图。
// nil 视图表示目录不提供本地扩展服务。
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
