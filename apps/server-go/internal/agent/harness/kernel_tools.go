package harness

import (
	"context"
	"encoding/json"

	"elysian/server/internal/agent/harness/model"
	"elysian/server/internal/agent/harness/state"
	"elysian/server/internal/agent/tools"
)

type kernelHandler struct {
	verify           func(*agentExecution, ModelRequestRecord) error
	prepare          func(*agentExecution, ModelRequestRecord, model.ToolCall) error
	execute          func(*agentExecution, context.Context, int, model.ToolCall) error
	customSchema     bool
	validateArgs     func(json.RawMessage) error
	executeInCatalog func(*Manager, context.Context, CapabilitySnapshot, Operation) (CapabilityResult, error)
}

var kernelHandlers = map[state.KernelKind]kernelHandler{
	state.KernelUserInput: {
		prepare: (*agentExecution).prepareUserInput,
		execute: func(a *agentExecution, ctx context.Context, index int, call model.ToolCall) error {
			if err := a.userInputAccess(); err != nil {
				return err
			}
			return a.executeUserInput(ctx, index, call, "")
		},
		customSchema: true,
	},
	state.KernelPlan: {
		verify:       (*agentExecution).validatePlanAccess,
		execute:      (*agentExecution).executePlan,
		customSchema: true,
	},
	state.KernelTaskHistory: {
		verify: func(a *agentExecution, record ModelRequestRecord) error {
			if !state.ContinuousRun(a.run) {
				return bad("tool-denied", "该运行不支持任务历史检索")
			}
			return a.validateVisibleProposal(record, state.ToolTaskHistory)
		},
		execute: (*agentExecution).executeTaskHistory,
	},
	state.KernelToolSearch: {
		validateArgs: func(raw json.RawMessage) error {
			_, err := parseToolSearch(raw)
			return err
		},
		executeInCatalog: func(m *Manager, ctx context.Context, s CapabilitySnapshot, o Operation) (CapabilityResult, error) {
			if err := tools.ConsumeBackend(ctx, o.DispatchID); err != nil {
				return CapabilityResult{}, err
			}
			s = m.discoverable(s)
			if s.ToolLoading == onDemandToolsV2 {
				return m.searchToolsV2(ctx, s, o)
			}
			return searchTools(s, json.RawMessage(o.ArgumentsJSON))
		},
	},
}

func kernelUnavailable() error {
	return bad("capability-unavailable", "内核工具定义或处理器不可用")
}

func handlerForKernelTool(tool state.KernelTool) (kernelHandler, error) {
	h := kernelHandlers[tool.Kind]
	switch tool.Dispatch {
	case state.DispatchAgent:
		if h.execute != nil && (h.verify != nil || h.prepare != nil) {
			return h, nil
		}
	case state.DispatchCatalog:
		if h.validateArgs != nil && h.executeInCatalog != nil {
			return h, nil
		}
	}
	return kernelHandler{}, kernelUnavailable()
}

func handlerForKernelCapability(c Capability) (kernelHandler, error) {
	tool, ok := state.KernelToolByName(c.Name)
	if !ok || tool.Capability.Source != c.Source {
		return kernelHandler{}, kernelUnavailable()
	}
	return handlerForKernelTool(tool)
}

func (a *agentExecution) kernelProposalHandler(name string) (kernelHandler, error) {
	if a.run.DriverVersion == "v2" {
		if c, ok := a.capability(name); ok && state.IsKernelSource(c.Source) {
			return handlerForKernelCapability(c)
		}
	}
	// 特殊 Agent 工具对旧快照或缺失快照保留其访问检查。
	if tool, ok := state.KernelToolByName(name); ok && tool.Dispatch == state.DispatchAgent {
		return handlerForKernelTool(tool)
	}
	return kernelHandler{}, nil
}

func kernelUsesOwnSchemaCorrection(name string) bool {
	tool, ok := state.KernelToolByName(name)
	return ok && kernelHandlers[tool.Kind].customSchema
}

func validateKernelSnapshot(s CapabilitySnapshot) error {
	for _, list := range [][]Capability{s.Tools, s.Materials} {
		for _, c := range list {
			if state.IsKernelSource(c.Source) {
				if _, err := handlerForKernelCapability(c); err != nil {
					return err
				}
			}
		}
	}
	return nil
}

func addAgentKernelTools(s *CapabilitySnapshot, run Run) {
	for _, tool := range state.KernelTools() {
		if tool.Dispatch == state.DispatchAgent && (!tool.ContinuousOnly || state.ContinuousRun(run)) {
			s.Tools = append(s.Tools, tool.Capability)
		}
	}
}

func addCatalogKernelTools(s *CapabilitySnapshot) {
	for _, tool := range state.KernelTools() {
		if tool.Dispatch == state.DispatchCatalog {
			s.Tools = append(s.Tools, tool.Capability)
		}
	}
}

func (a *agentExecution) verifyAgentProposal(record ModelRequestRecord, call model.ToolCall, handler kernelHandler) error {
	if handler.verify != nil {
		return handler.verify(a, record)
	}
	if c, ok := a.capability(call.Name); ok && c.Source == "builtin" {
		if err := a.manager.checkBuiltinCatalog(Operation{Capability: c}); err != nil {
			return err
		}
	}
	if err := a.validateVisibleProposal(record, call.Name); err != nil {
		return err
	}
	if err := a.validateProposal(call.Name, call.Arguments); err != nil {
		return bad("tool-denied", "模型请求了未获准的工具或参数")
	}
	return nil
}

func (a *agentExecution) dispatchAgentProposal(ctx context.Context, step, index int, proposal model.ToolCall, args, canonical json.RawMessage) error {
	// 澄清 handler 会在被拒绝的批次中为每个提议记录一次失败调用。
	if a.userInputError != "" {
		return a.executeUserInput(ctx, index, proposal, a.userInputError)
	}
	handler, err := a.kernelProposalHandler(proposal.Name)
	if err != nil {
		return err
	}
	if handler.execute != nil {
		return handler.execute(a, ctx, index, proposal)
	}
	if a.run.DriverVersion == "v2" {
		return a.executeOperation(ctx, index, proposal, canonical)
	}
	_, err = a.manager.invoke(ctx, a.run, step, proposal.Name, args)
	return err
}
