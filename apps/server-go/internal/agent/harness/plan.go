package harness

import (
	"context"
	"encoding/json"
	"errors"
	"strings"

	"elysian/server/internal/agent/harness/model"
	"elysian/server/internal/agent/harness/sessionstore"
	"elysian/server/internal/agent/harness/state"
	"elysian/server/internal/agent/mcp"
)

const planTool = state.ToolPlan

func planCapability() Capability {
	tool, _ := state.KernelToolByName(state.ToolPlan)
	return tool.Capability
}

func parsePlan(raw json.RawMessage) ([]PlanStep, error) {
	if err := mcp.Validate(planCapability().Parameters, raw); err != nil {
		return nil, bad("invalid-plan", "计划须包含 1–20 个步骤，每步提供编号、最多 200 字的名称及 pending、in_progress 或 completed 状态")
	}
	var args struct {
		Steps []PlanStep `json:"steps"`
	}
	if err := json.Unmarshal(raw, &args); err != nil {
		return nil, bad("invalid-plan", "任务计划格式无效")
	}
	ids := map[string]bool{}
	active := 0
	for i := range args.Steps {
		step := &args.Steps[i]
		step.Title = strings.TrimSpace(step.Title)
		if !requestPattern.MatchString(step.ID) || ids[step.ID] || step.Title == "" {
			return nil, bad("invalid-plan", "步骤编号必须有效且唯一，步骤名称不能为空")
		}
		ids[step.ID] = true
		if step.Status == "in_progress" {
			active++
		}
	}
	if active > 1 {
		return nil, bad("invalid-plan", "同一时间最多一个步骤进行中")
	}
	return args.Steps, nil
}

func (a *agentExecution) validatePlanAccess(record ModelRequestRecord) error {
	c, ok := a.capability(planTool)
	if a.run.DriverVersion != "v2" || a.run.WorkflowID != "" || !ok || c.Source != planSource {
		return bad("tool-denied", "该运行不支持任务规划")
	}
	return a.validateVisibleProposal(record, planTool)
}

// 计划、回执和恢复游标一起提交。没有外部操作，不申请资源租约或审批。
func (a *agentExecution) executePlan(ctx context.Context, index int, proposal model.ToolCall) error {
	m := a.manager
	guardErr := m.checkDispatchGuard()
	m.mu.Lock()
	defer m.mu.Unlock()
	if m.closed || m.storageError || ctx.Err() != nil || m.store.DispatchError() != nil {
		return context.Canceled
	}
	if err := a.validatePlanAccess(*a.pending); err != nil {
		return err
	}
	if guardErr != nil {
		return guardErr
	}
	_, err := m.store.ChangeRun(ctx, a.run.ID, "update-plan", func(tx sessionstore.Tx, r *Run) error {
		if r.Status != StateRunning || r.CancelRequestedAt != "" {
			return context.Canceled
		}
		var raw string
		err := tx.PlanInvocation(ctx, r.ID, a.pending.ID, proposal.ID, &raw)
		if err == nil {
			var existing Call
			if err := json.Unmarshal([]byte(raw), &existing); err != nil {
				return err
			}
			if existing.Tool != planTool || existing.ArgumentsJSON != string(proposal.Arguments) {
				return bad("invalid-worker-call", "计划回执与原工具调用不一致")
			}
			return nil
		}
		if !errors.Is(err, sessionstore.ErrNotFound) {
			return err
		}
		if callLimitReached(*r) {
			return bad("call-limit", "工具调用次数已达上限")
		}
		if err := toolTokenBudget(*r); err != nil {
			return err
		}
		now := stamp(m.deps.Now())
		call := Call{ID: m.deps.NewID(), RunID: r.ID, Tool: planTool, ModelRequestID: a.pending.ID, ModelCallID: proposal.ID,
			ArgumentsJSON: string(proposal.Arguments), StepIndex: r.Usage.Calls, StartedAt: now, EndedAt: now, Status: StateSucceeded}
		steps, invalid := parsePlan(proposal.Arguments)
		if invalid != nil {
			call.Status = StateFailed
			call.Error = &Failure{Code: "invalid-plan", Message: invalid.Error()}
		} else {
			revision := 1
			if r.Plan != nil {
				revision = r.Plan.Revision + 1
			}
			source := ""
			if r.Plan != nil {
				source = r.Plan.SourceRunID
			}
			r.Plan = &RunPlan{SourceRunID: source, Revision: revision, UpdatedAt: now, Steps: steps}
			call.Result, _ = json.Marshal(r.Plan)
			if err := ensureResultBudget(ctx, tx, *r, len(call.Result)); err != nil {
				return err
			}
			if len(call.Result) > r.Limits.ResultBytes || !state.ContinuousRun(*r) && r.Usage.ResultBytes+len(call.Result) > r.Limits.RunResultBytes {
				return bad("result-limit", "计划超过本轮结果容量限制")
			}
			r.Usage.ResultBytes += len(call.Result)
		}
		r.Usage.Calls++
		r.Resume = &RecoveryCursor{ResponseID: a.pending.ID, CallIndex: index + 1}
		if err := saveCall(ctx, tx, call); err != nil {
			return err
		}
		return tx.Event(ctx, r, "plan/update", call.ID, &call.StepIndex, nil)
	})
	if err != nil {
		if _, ok := err.(*Error); !ok && !errors.Is(err, context.Canceled) && ctx.Err() == nil {
			m.storageFailedLocked(err)
		}
		return storageFailure(err)
	}
	return nil
}

const planSource = state.PlanSource
