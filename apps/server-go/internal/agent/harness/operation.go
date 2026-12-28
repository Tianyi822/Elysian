package harness

import (
	"context"
	"encoding/json"
	"errors"
	"time"

	"elysian/server/internal/agent/execution"
	execconfig "elysian/server/internal/agent/execution/config"
	"elysian/server/internal/agent/harness/model"
	"elysian/server/internal/agent/harness/sessionstore"
	"elysian/server/internal/agent/harness/skills"
	"elysian/server/internal/agent/harness/state"
	"elysian/server/internal/agent/harness/worker"
	"elysian/server/internal/agent/harness/workspace"
	"elysian/server/internal/agent/jsonvalue"
	"elysian/server/internal/agent/mcp"
	"elysian/server/internal/agent/tools"
	"elysian/server/internal/applog"
	"elysian/server/internal/shared"
)

func (a *agentExecution) capability(name string) (Capability, bool) {
	if a.run.Snapshot != nil {
		for _, c := range a.run.Snapshot.Tools {
			if c.Name == name {
				return c, true
			}
		}
		for _, c := range a.run.Snapshot.Materials {
			if c.Name == name {
				return c, true
			}
		}
	}
	return Capability{}, false
}
func (a *agentExecution) validateProposal(name string, args json.RawMessage) error {
	obj, err := jsonvalue.Object(args)
	if err != nil {
		return bad("invalid-arguments", "工具参数必须是无重复键的 JSON 对象")
	}
	if a.run.DriverVersion != "v2" {
		if _, workspaceTool := taskWorkspaceCapability(name); workspaceTool {
			return bad("tool-denied", "该能力只允许 Agent v2 运行调用")
		}
		if !allowed(name) || len(obj) != 0 {
			return bad("tool-denied", "工具未获准")
		}
		return nil
	}
	c, ok := a.capability(name)
	if !ok {
		return bad("tool-denied", "工具不在运行固定的能力目录中")
	}
	if c.Source == "mcp-prompt" {
		selected := false
		if a.run.Selection != nil {
			for _, p := range a.run.Selection.Prompts {
				if p.ServerID == c.Ref.ID && p.Name == c.OriginalName {
					want, e := jsonvalue.Canonical(p.Arguments)
					got, g := jsonvalue.Canonical(args)
					selected = e == nil && g == nil && string(want) == string(got)
				}
			}
		}
		if !selected {
			return bad("prompt-denied", "提示模板只能由用户在本轮输入显式选择")
		}
	}
	if c.Source == "builtin" {
		return mcp.Validate(c.Parameters, args)
	}
	if state.IsKernelSource(c.Source) {
		handler, err := handlerForKernelCapability(c)
		if err != nil {
			return err
		}
		if handler.validateArgs == nil {
			return bad("tool-denied", "该能力须由 Agent 直接调用")
		}
		return handler.validateArgs(args)
	}
	if a.manager.deps.Catalog == nil {
		return bad("capability-unavailable", "扩展能力不可用")
	}
	return a.manager.deps.Catalog.Validate(c, args)
}
func (m *Manager) validateSelection(s CapabilitySnapshot, input AgentInput) error {
	for _, r := range input.Skills {
		ok := false
		allowedSkills := s.Environment.Skills
		if s.Automatic != nil {
			allowedSkills = s.Automatic.Skills
		}
		for _, allowed := range allowedSkills {
			if r.ID == allowed.ID && r.Revision == allowed.Revision && (r.Digest == "" || r.Digest == allowed.Digest) {
				ok = true
			}
		}
		if !ok {
			return bad("skill-denied", "显式技能不在会话环境中")
		}
	}
	for _, r := range input.Resources {
		ok := false
		for _, allowed := range s.Environment.Resources {
			if r == allowed {
				ok = true
			}
		}
		if !ok {
			return bad("resource-denied", "显式资料不在会话授权范围中")
		}
	}
	for _, p := range input.Prompts {
		ok := false
		for _, server := range s.Environment.Servers {
			if server.ID == p.ServerID {
				ok = true
			}
		}
		if !ok {
			return bad("prompt-denied", "提示模板服务不在会话环境中")
		}
		if _, err := jsonvalue.Object(p.Arguments); err != nil {
			return bad("invalid-prompt", "提示模板参数无效")
		}
	}
	return nil
}
func trusted(s CapabilitySnapshot, c Capability) bool {
	if c.Source == toolDiscoverySource {
		return c.Name == toolSearchName && c.ReadOnly
	}
	if c.Source == "builtin" {
		return confirmedPlatformRead(c)
	}
	// 任务工作区读取是本地不可变读取。它们不需要外部 MCP
	// capability 所需的显式 trustedReadOnly 选择加入；
	// 写入仍受审批门禁约束，因为 ReadOnly 为 false。
	if c.Source == "workspace" {
		return c.Name == TaskWorkspaceList || c.Name == TaskWorkspaceRead
	}
	if !c.ReadOnly {
		return false
	}
	if s.ToolLoading == onDemandToolsV2 && (c.Source == "mcp-tool" || c.Source == "mcp-resource" || c.Source == "mcp-prompt") {
		return c.ReadOnly
	}
	for _, name := range s.Environment.TrustedReadOnly {
		if name == c.Name {
			return true
		}
	}
	return c.Source == "skill-load"
}

func (a *agentExecution) executeOperation(ctx context.Context, index int, proposal model.ToolCall, args json.RawMessage) (operationErr error) {
	defer func() { operationErr = capabilityError(operationErr) }()
	m := a.manager
	c, ok := a.capability(proposal.Name)
	if !ok {
		return bad("tool-denied", "能力不存在")
	}
	if err := a.validateProposal(proposal.Name, args); err != nil {
		return err
	}
	if a.pending != nil {
		if err := a.validateVisibleProposal(*a.pending, proposal.Name); err != nil {
			return err
		}
	}
	m.mu.Lock()
	execution := m.executionLocked(a.run.ID)
	dbCtx := context.Background()
	if execution == nil || execution.deleted || ctx.Err() != nil {
		m.mu.Unlock()
		return context.Canceled
	}
	run, err := m.store.Get(dbCtx, a.run.ID)
	if err != nil {
		m.storageFailedLocked(err)
		m.mu.Unlock()
		return storageFailure(err)
	}
	if m.closed || execution == nil || execution.finishing || run.Status != StateRunning || run.CancelRequestedAt != "" || ctx.Err() != nil {
		m.mu.Unlock()
		return context.Canceled
	}
	var o Operation
	scopeClosed := false
	var scopeCloseError error
	closeScope := func() error {
		if scopeClosed || o.ID == "" {
			return scopeCloseError
		}
		scopeClosed = true
		if closer, ok := m.deps.Catalog.(operationScopeCloser); ok {
			scopeCloseError = closer.CloseOperation(context.Background(), o)
		}
		return scopeCloseError
	}
	// 已准入的目录检查可能启动 stdio 进程。每次返回时都回收其
	// 作用域，包括取消与存储错误路径。
	defer func() {
		if closeErr := closeScope(); closeErr != nil {
			m.mu.Lock()
			m.executionUnresponsiveLocked(execution, "MCP 容器停止未确认，任务派发已暂停")
			m.mu.Unlock()
			operationErr = errors.Join(operationErr, closeErr)
		}
	}()
	if err := a.resolveInvocationLocked(ctx, dbCtx, execution, run, index, proposal, args, c, &o); err != nil || o.Status == "completed" {
		m.mu.Unlock()
		return err
	}
	if err := m.checkBuiltinCatalog(o); err != nil {
		m.mu.Unlock()
		return err
	}
	direct, approval, err := a.consumeApprovalLocked(ctx, dbCtx, execution, run, index, &o)
	if err != nil || (!direct && approval == nil) {
		m.mu.Unlock()
		return err
	}
	decisionSource := o.DecisionSource
	if o.Access != nil && direct && o.Authorization == nil && a.run.Snapshot.PolicyVersion == PermissionPolicyVersion {
		o.Authorization = &OperationAuthorization{ID: o.ID, Digest: o.Access.Digest, Decision: "once", CreatedAt: stamp(m.deps.Now())}
		// 自动决定先落 SQLite/JSONL，镜像准备及外部派发只消费已持久化的操作授权。
		_, err = m.store.ChangeRun(dbCtx, run.ID, "access-auto-decision", func(tx sessionstore.Tx, r *Run) error {
			if r.CancelRequestedAt != "" || r.Status != StateRunning {
				return context.Canceled
			}
			if err := saveOperation(dbCtx, tx, o); err != nil {
				return err
			}
			return tx.Event(dbCtx, r, "access/automatic", "", nil, map[string]string{"operationId": o.ID, "source": decisionSource})
		})
		if err == nil {
			m.mu.Unlock()
			err = waitRecords(m.store, ctx)
			m.mu.Lock()
		}
		if err != nil {
			m.mu.Unlock()
			if state.ContinuousRun(run) && m.store.DispatchError() != nil {
				return a.suspendForRecovery(StateWaitingStorage, &Failure{Code: "record-storage-unavailable", Message: "操作授权已保存，等待记录副本恢复后按原身份继续"}, "")
			}
			return storageFailure(err)
		}
	}
	m.mu.Unlock()
	syncErr := waitRecords(m.store, ctx)
	m.mu.Lock()
	if syncErr != nil {
		m.mu.Unlock()
		if state.ContinuousRun(run) {
			return a.suspendForRecovery(StateWaitingStorage, &Failure{Code: "record-storage-unavailable", Message: "操作检查点已保存，等待记录同步恢复"}, "")
		}
		return storageFailure(syncErr)
	}

	call, barrier, err := a.recordOperationDispatchLocked(ctx, dbCtx, run, index, c, &o, direct, approval)
	if err != nil {
		m.mu.Unlock()
		return err
	}
	done := make(chan struct{})
	execution.callDone = done
	m.mu.Unlock()
	defer close(done)
	callCtx, cancel := context.WithTimeout(ctx, time.Duration(run.Limits.CallTimeoutSeconds)*time.Second)
	defer cancel()
	result, err := a.dispatchOperation(callCtx, execution, o, o.ReadOnly(), run.Limits)
	if err != nil {
		return err
	}
	if closeErr := closeScope(); closeErr != nil {
		result.r.Unknown = state.ExternalOperation(o) || result.r.Unknown
		if result.e == nil {
			result.e = closeErr
		}
	}
	return a.settleOperationResult(ctx, dbCtx, execution, run, index, c, o, call, barrier, result)
}

// resolveInvocationLocked 返回时仍持有 Manager.mu，包括 Prepare 临时释放锁的路径。
func (a *agentExecution) resolveInvocationLocked(ctx, dbCtx context.Context, execution *executionState, run Run, index int, proposal model.ToolCall, args json.RawMessage, c Capability, o *Operation) error {
	m := a.manager
	originID := ""
	if a.pending != nil {
		originID = a.pending.ID
	}
	var raw string
	err := m.store.OperationInvocation(dbCtx, run.ID, originID, index, &raw)
	if err == nil {
		if err = json.Unmarshal([]byte(raw), o); err != nil {
			return storageFailure(err)
		}
		if o.Status != "completed" && o.Status != "dispatched" && o.Status != "unknown" {
			if err = m.checkBuiltinCatalog(*o); err != nil {
				return err
			}
		}
		if err = requireOperationWorkspace(dbCtx, m.store, *o); err != nil {
			return err
		}
	} else if errors.Is(err, sessionstore.ErrNotFound) {
		// 在解析授权目录和准备变更之前拒绝过期的首次调用。
		if err = m.checkBuiltinCatalog(Operation{Capability: c}); err != nil {
			return err
		}
		if err = toolTokenBudget(run); err == nil {
			err = ensureResultBudget(dbCtx, m.store, run, run.Limits.ResultBytes)
		}
		if err != nil {
			return storageFailure(err)
		}
		*o = Operation{ID: m.deps.NewID(), RunID: run.ID, TaskID: run.TaskID, ModelRequestID: originID, CallIndex: index, ModelCallID: proposal.ID, ArgumentsJSON: string(args), Capability: c, SnapshotDigest: a.run.Snapshot.Digest, Status: "planned", CreatedAt: stamp(m.deps.Now()), CallID: m.deps.NewID()}
		o.Source = "model"
		if workflowDriver(run) == "operation" {
			o.Source = "workflow"
		}
		o.WorkflowID = run.WorkflowID
		o.ScopeID, o.NodeID = run.ScopeID, run.NodeID
		o.WorkflowStepID = run.WorkflowStepID
		o.WorkflowAttempt = run.WorkflowAttempt
		v, readErr := readWorkspaceVersion(dbCtx, m.store, run.TaskID)
		if readErr != nil {
			return storageFailure(readErr)
		}
		o.WorkspaceRevision = v.Revision
		if err = requireOperationWorkspace(dbCtx, m.store, *o); err != nil {
			return err
		}
		if preparer, ok := m.deps.Catalog.(operationPreparer); ok {
			if a.run.Snapshot.AuthorizationMode == AuthorizationOnDemand || c.Name == "host_exec" || c.Metadata.Domain == "cron" {
				m.mu.Unlock()
				*o, err = preparer.Prepare(ctx, *a.run.Snapshot, *o)
				m.mu.Lock()
				current, readErr := m.store.Get(dbCtx, run.ID)
				if readErr != nil {
					return storageFailure(readErr)
				}
				if m.closed || current.CancelRequestedAt != "" || current.Status != StateRunning || ctx.Err() != nil {
					return context.Canceled
				}
			} else {
				*o, err = preparer.Prepare(ctx, *a.run.Snapshot, *o)
			}
			if err != nil {
				var failure *Error
				if c.Name == "host_exec" && run.WorkflowID == "" && state.EvidenceRecoveryRun(run) && errors.As(err, &failure) && failure.Code == "host-plan" {
					o.Error = &Failure{Code: failure.Code, Message: failure.Message, Evidence: &tools.ExecutionEvidence{Execution: "not-started", Changes: "none", Stage: "host-plan"}}
					return m.recordRejectedOperation(dbCtx, run, o, "host/plan-rejected")
				}
				if c.Metadata.Domain == "cron" && run.WorkflowID == "" && state.EvidenceRecoveryRun(run) && errors.As(err, &failure) && failure.Code == "cron-plan" {
					o.Error = &Failure{Code: failure.Code, Message: failure.Message, Evidence: &tools.ExecutionEvidence{Execution: "not-started", Changes: "none", Recovery: "correct", Stage: "cron-plan"}}
					return m.recordRejectedOperation(dbCtx, run, o, "cron/plan-rejected")
				}
				return err
			}
		}
		if c.Metadata.Domain == "cron" && !c.ReadOnly && o.CronPlan == nil && m.deps.PrepareCronPlan != nil {
			m.mu.Unlock()
			plan, planErr := m.deps.PrepareCronPlan(ctx, c.Name, []byte(o.ArgumentsJSON))
			m.mu.Lock()
			current, readErr := m.store.Get(dbCtx, run.ID)
			if readErr != nil {
				return storageFailure(readErr)
			}
			if m.closed || current.CancelRequestedAt != "" || current.Status != StateRunning || ctx.Err() != nil {
				return context.Canceled
			}
			if planErr != nil {
				var invalid *shared.InvalidRequestError
				if errors.As(planErr, &invalid) && invalid.Status >= 400 && invalid.Status < 500 {
					planErr = bad("cron-plan", invalid.Message)
				}
				var failure *Error
				if run.WorkflowID == "" && state.EvidenceRecoveryRun(run) && errors.As(planErr, &failure) && failure.Code == "cron-plan" {
					o.Error = &Failure{Code: failure.Code, Message: failure.Message, Evidence: &tools.ExecutionEvidence{Execution: "not-started", Changes: "none", Recovery: "correct", Stage: "cron-plan"}}
					return m.recordRejectedOperation(dbCtx, run, o, "cron/plan-rejected")
				}
				return planErr
			}
			if plan == nil {
				return bad("cron-plan", "缺少定时任务审批计划")
			}
			o.CronPlan = plan
			o.Access = nil
		}

		if o.Access != nil && o.Execution != nil {
			seconds := run.Limits.CallTimeoutSeconds
			remaining := run.Limits.RunTimeoutSeconds - int(run.ActiveMilliseconds/1000)
			if !state.ContinuousRun(run) && remaining < seconds {
				seconds = remaining
			}
			if seconds < 1 {
				seconds = 1
			}
			if o.Execution.Profile.TimeoutSeconds > seconds {
				o.Execution.Profile.TimeoutSeconds = seconds
			}
			o.Access.ScopeKey, err = accessScopeKey(*o)
			if err != nil {
				return err
			}
			o.Access.Digest = state.AccessDigest(*o)
		}
		o.FileChanges, err = m.prepareOperationChanges(ctx, *o)
		if err != nil {
			return err
		}
		// 在创建审批前，资源身份由不可变 capability snapshot 与
		// 精确的 JSON 参数字符串派生。
		o.ResourceClaims, o.ResourceRules = operationResourceClaims(*a.run.Snapshot, *o)
		o.ClaimsDigest = state.DigestJSON(o.ResourceClaims)
	} else {
		m.storageFailedLocked(err)
		return storageFailure(err)
	}
	if o.SnapshotDigest != a.run.Snapshot.Digest || o.ArgumentsJSON != string(args) || o.ModelCallID != proposal.ID {
		return bad("operation-changed", "操作内容与原始快照不符")
	}
	if o.ClaimsDigest == "" {
		if len(o.ResourceClaims) != 0 || len(o.ResourceRules) != 0 {
			return bad("resource-claims-changed", "操作资源声明缺少固定摘要")
		}
		o.ResourceClaims, o.ResourceRules = operationResourceClaims(*a.run.Snapshot, *o)
		o.ClaimsDigest = state.DigestJSON(o.ResourceClaims)
	} else {
		claims, refs := operationResourceClaims(*a.run.Snapshot, *o)
		storedClaims := o.ResourceClaims
		if storedClaims == nil {
			storedClaims = []ResourceClaim{} // 空 claims 在持久化 JSON 中省略。
		}
		if state.DigestJSON(claims) != o.ClaimsDigest || state.DigestJSON(storedClaims) != o.ClaimsDigest || state.DigestJSON(refs) != state.DigestJSON(o.ResourceRules) {
			return bad("resource-claims-changed", "操作资源声明与固定快照不符")
		}
	}
	if o.Status == "completed" {
		return nil
	}
	if o.Status == "dispatched" || o.Status == "unknown" {
		return bad("outcome-unknown", "已派发操作结果未确认，禁止重复执行")
	}
	if err = toolTokenBudget(run); err == nil {
		err = ensureResultBudget(dbCtx, m.store, run, run.Limits.ResultBytes)
	}
	if err != nil {
		return storageFailure(err)
	}
	if err = m.checkRevocations(ctx, *a.run.Snapshot, *o); err != nil {
		return err
	}
	if err = a.checkOperationGuardLocked(ctx, execution, *o); err != nil {
		return err
	}
	return authorizeOperationScope(accessSnapshot(*a.run.Snapshot, *o), *o)
}

// consumeApprovalLocked 返回直行决定或已有审批。两者皆无且无错误表示已记录拒绝。
func (a *agentExecution) consumeApprovalLocked(ctx, dbCtx context.Context, execution *executionState, run Run, index int, o *Operation) (bool, *Approval, error) {
	m := a.manager
	var err error
	direct, decisionSource := operationDecision(*a.run.Snapshot, *o)
	if o.Access != nil && a.run.Snapshot.PolicyVersion != PermissionPolicyVersion {
		direct, decisionSource = false, "human-approval"
		if o.ApprovalID == "" {
			denied, readErr := m.accessWasDenied(dbCtx, run, *o)
			if readErr != nil {
				return false, nil, storageFailure(readErr)
			}
			if denied {
				err = m.finishAccessDenied(dbCtx, run, *o)
				return false, nil, err
			}
			remembered, readErr := m.matchingAuthorization(dbCtx, run, *o)
			if readErr != nil {
				return false, nil, readErr
			}
			if remembered != nil {
				direct, decisionSource = true, "session-authorization"
				o.Authorization = &OperationAuthorization{ID: o.ID, Digest: o.Access.Digest, Decision: "session", SessionAuthorizationID: remembered.ID, CreatedAt: stamp(m.deps.Now())}
			}
		}
	}
	if o.Access != nil && a.run.Snapshot.PolicyVersion == PermissionPolicyVersion {
		// 已人工决定或准备失败的操作继续沿用精确审批，不因自动模式绕过拒绝或未知结果。
		if o.ApprovalID != "" {
			direct, decisionSource = false, "human-approval"
		}
		if o.ApprovalID == "" {
			denied, readErr := m.accessWasDenied(dbCtx, run, *o)
			if readErr != nil {
				return false, nil, readErr
			}
			if denied {
				err = m.finishAccessDenied(dbCtx, run, *o)
				return false, nil, err
			}
		}
	}

	o.PolicyVersion = a.run.Snapshot.PolicyVersion
	o.PermissionMode = a.run.Snapshot.PermissionMode
	o.DecisionSource = decisionSource
	if err = a.checkOperationGuardLocked(ctx, execution, *o); err != nil {
		return false, nil, err
	}
	if o.ApprovalID == "" {
		wait, readErr := unknownResourceWait(dbCtx, m.store, *o, stamp(m.deps.Now()))
		if readErr != nil {
			return false, nil, storageFailure(readErr)
		}
		if wait != nil {
			blocked := false
			_, err = m.store.ChangeRun(dbCtx, run.ID, "operation-blocked-before-approval", func(tx sessionstore.Tx, r *Run) error {
				if r.CancelRequestedAt != "" || r.Status != StateRunning {
					return context.Canceled
				}
				now := stamp(m.deps.Now())
				current, err := unknownResourceWait(dbCtx, tx, *o, now)
				if err != nil || current == nil {
					return err
				}
				blocked = true
				o.Status, o.ResourceWait = StateWaitingResource, current
				return interruptResourceWaiter(dbCtx, tx, r, *o, now)
			})
			if err != nil {
				return false, nil, storageFailure(err)
			}
			if blocked {
				return false, nil, worker.ErrSuspended
			}
		}
	}
	if !direct && o.ApprovalID == "" {
		var count int
		if err = m.store.PendingApprovalCount(dbCtx, &count); err != nil {
			return false, nil, storageFailure(err)
		}
		if count >= 32 {
			return false, nil, &Error{Status: 429, Code: "approvals-full", Message: "待审批运行已达 32 个上限"}
		}
		o.Policy = "approval-required"
		o.Status = StateWaitingApproval
		o.ApprovalID = m.deps.NewID()
		approval := Approval{Kind: "operation", WorkflowID: run.WorkflowID, WorkflowStepID: run.WorkflowStepID, WorkflowAttempt: run.WorkflowAttempt, ID: o.ApprovalID, RunID: o.RunID, OperationID: o.ID, Status: "pending", CreatedAt: o.CreatedAt, ExpiresAt: stamp(m.deps.Now().Add(24 * time.Hour)), Operation: *o}
		approval.ScopeID, approval.NodeID = run.ScopeID, run.NodeID
		if o.Capability.Metadata.Domain == "host" || o.Capability.Metadata.Domain == "cron" {
			approval.ExpiresAt = stamp(m.deps.Now().Add(5 * time.Minute))
		}
		approval.Access = o.Access
		_, err = m.store.ChangeRun(dbCtx, run.ID, "approval-intent", func(tx sessionstore.Tx, r *Run) error {
			if err := saveOperation(dbCtx, tx, *o); err != nil {
				return err
			}
			if err := saveApproval(dbCtx, tx, approval); err != nil {
				return err
			}
			r.Status = StateWaitingApproval
			r.Phase = StateWaitingApproval
			r.Resume = &RecoveryCursor{ResponseID: o.ModelRequestID, CallIndex: index}
			return tx.Event(dbCtx, r, "approval/request", "", nil, map[string]string{"approvalId": approval.ID, "operationId": o.ID})
		})
		if err != nil {
			m.storageFailedLocked(err)
			return false, nil, storageFailure(err)
		}
		return false, nil, worker.ErrSuspended
	}
	var approval *Approval
	if !direct {
		var raw string
		var aa Approval
		if err = m.store.ApprovalRecord(dbCtx, o.ApprovalID, &raw); err == nil {
			err = json.Unmarshal([]byte(raw), &aa)
		}
		if err != nil {
			return false, nil, storageFailure(err)
		}
		if o.Access != nil && aa.Status == "denied" {
			err = m.finishAccessDenied(dbCtx, run, *o)
			return false, nil, err
		}
		if aa.Status != "approved" || approvalExpired(aa, m.deps.Now()) || !state.ApprovedOperationMatches(aa.Operation, *o) {
			return false, nil, bad("approval-invalid", "审批已失效或操作发生变化")
		}
		approval = &aa
		if o.Capability.Metadata.Domain == "host" || o.Capability.Metadata.Domain == "cron" {
			if aa.Human == nil {
				if o.Capability.Metadata.Domain == "cron" {
					return false, nil, bad("cron-approval", "必须由面板用户确认本次定时任务操作")
				}
				return false, nil, bad("host-approval", "必须由面板用户确认本次终端操作")
			}
		}
		o.DecisionSource = "human-approval"
	}
	return direct, approval, nil
}

func (a *agentExecution) recordOperationDispatchLocked(ctx, dbCtx context.Context, run Run, index int, c Capability, o *Operation, direct bool, approval *Approval) (Call, ExecutionBarrier, error) {
	m := a.manager
	decisionSource := o.DecisionSource
	if o.Access != nil {
		if err := m.checkOperationAuthorization(dbCtx, *o); err != nil {
			return Call{}, ExecutionBarrier{}, err
		}
		if o.Execution != nil && o.Access.Runtime != nil {
			// 审批在下载前已持久化；准备阶段不会派发任何用户代码。
			m.mu.Unlock()
			prepared, prepareErr := m.prepareAuthorizedRuntime(ctx, run, *o)
			m.mu.Lock()
			if prepareErr != nil {
				return Call{}, ExecutionBarrier{}, prepareErr
			}
			*o = prepared
			if err := m.checkOperationAuthorization(dbCtx, *o); err != nil {
				return Call{}, ExecutionBarrier{}, err
			}
		}
	}
	if err := m.checkBuiltinCatalog(*o); err != nil {
		return Call{}, ExecutionBarrier{}, err
	}
	dispatchedAt := stamp(m.deps.Now())
	call := Call{ID: o.CallID, RunID: run.ID, OperationID: o.ID, ModelRequestID: o.ModelRequestID, ModelCallID: o.ModelCallID, Tool: c.Name, ArgumentsJSON: o.ArgumentsJSON, Status: StateRunning, StartedAt: dispatchedAt, StepIndex: run.Usage.Calls}
	barrier := ExecutionBarrier{WorkflowID: run.WorkflowID, ID: m.deps.NewID(), RunID: run.ID, OperationID: o.ID, Status: "dispatched", CreatedAt: dispatchedAt}
	barrier.ScopeID, barrier.NodeID = run.ScopeID, run.NodeID
	resourceWaiting := false
	_, err := m.store.ChangeRun(dbCtx, run.ID, "operation-dispatch", func(tx sessionstore.Tx, r *Run) error {
		if state.ContinuousRun(*r) {
			if err := validateOperationIdentity(dbCtx, tx, *o); err != nil {
				return err
			}
		}
		if r.CancelRequestedAt != "" || r.Status != StateRunning {
			return context.Canceled
		}
		acquired, acquireErr := acquireResourceLease(dbCtx, tx, *o, dispatchedAt)
		if acquireErr != nil {
			return acquireErr
		}
		if !acquired {
			resourceWaiting = true
			o.Status = StateWaitingResource
			o.ResourceWait, acquireErr = resourceWaitReason(dbCtx, tx, *o, dispatchedAt)
			if acquireErr != nil {
				return acquireErr
			}
			// 等待时保持绑定审批的字段不变。旧资源
			// 元数据在本地派生；只有在取得后才开始派发。
			if err := saveOperation(dbCtx, tx, *o); err != nil {
				return err
			}
			if o.ResourceWait != nil && o.ResourceWait.Unknown {
				return interruptResourceWaiter(dbCtx, tx, r, *o, dispatchedAt)
			}
			r.Status = StateWaitingResource
			r.Phase = StateWaitingResource
			r.Resume = &RecoveryCursor{ResponseID: o.ModelRequestID, CallIndex: index}
			return tx.Event(dbCtx, r, "resource/waiting", o.CallID, &index, map[string]string{"operationId": o.ID})
		}
		if callLimitReached(*r) {
			return bad("call-budget", "工具调用次数达到上限")
		}
		if err := toolTokenBudget(*r); err != nil {
			return err
		}
		if err := ensureResultBudget(dbCtx, tx, *r, r.Limits.ResultBytes); err != nil {
			return err
		}
		if resourceBudgetRun(*r) {
			call.ReservedResultBytes = r.Limits.ResultBytes
		}
		if err := m.workflowReserveCall(dbCtx, tx, r); err != nil {
			return err
		}
		if approval != nil {
			o.Human = approval.Human
			approval.Status = "consumed"
			if err := saveApproval(dbCtx, tx, *approval); err != nil {
				return err
			}
		}
		o.Status = "dispatched"
		o.ResourceWait = nil
		o.DispatchID = m.deps.NewID()
		if c.Metadata.Async && c.Metadata.TaskDomain != "" {
			arguments, _ := jsonvalue.Object([]byte(o.ArgumentsJSON))
			requestID := taskArgument(arguments, c.Metadata.TaskRequestArgument)
			taskID := taskArgument(arguments, c.Metadata.TaskIDArgument)
			o.Task = &tools.TaskReference{Domain: c.Metadata.TaskDomain, ID: taskID, RequestID: requestID}
		}
		o.DispatchedAt = dispatchedAt
		if direct {
			o.Policy = decisionSource
		}
		if err := saveOperation(dbCtx, tx, *o); err != nil {
			return err
		}
		if !o.ReadOnly() || state.ExternalOperation(*o) {
			if err := saveBarrier(dbCtx, tx, barrier); err != nil {
				return err
			}
		}
		if err := saveCall(dbCtx, tx, call); err != nil {
			return err
		}
		r.Usage.Calls++
		return tx.Event(dbCtx, r, "call/started", call.ID, &call.StepIndex, map[string]string{"operationId": o.ID, "dispatchId": o.DispatchID})
	})
	if err != nil {
		if _, ok := err.(*Error); !ok {
			m.storageFailedLocked(err)
		}
		return Call{}, ExecutionBarrier{}, err
	}
	if resourceWaiting {
		return Call{}, ExecutionBarrier{}, worker.ErrSuspended
	}
	return call, barrier, nil
}

type operationOutcome struct {
	r CapabilityResult
	e error
}

func (a *agentExecution) dispatchOperation(callCtx context.Context, execution *executionState, dispatchedOperation Operation, readOnly bool, limits Limits) (operationOutcome, error) {
	m := a.manager
	results := make(chan operationOutcome, 1)
	go func() {
		var result operationOutcome
		defer func() {
			if recovered := recover(); recovered != nil {
				applog.Default().RecoveredPanic("Agent 操作派发", recovered)
				result.e = bad("operation-failed", "操作内部错误")
				result.r.Unknown = !readOnly || state.ExternalOperation(dispatchedOperation)
			}
			if result.r.Task != nil {
				m.rememberExecutionTask(execution, *result.r.Task)
				m.rememberLateOperationTask(dispatchedOperation, *result.r.Task)
			}
			results <- result
		}()
		if result.e = m.store.DispatchError(); result.e != nil {
			return
		}
		guardErr := m.checkDispatchGuard()
		m.mu.Lock()
		if m.closed || execution.finishing || m.storageError || callCtx.Err() != nil {
			result.e = context.Canceled
		} else if m.store.DispatchError() != nil {
			result.e = m.store.DispatchError()
		} else if result.e = m.checkRevocations(callCtx, *a.run.Snapshot, dispatchedOperation); result.e == nil {
			result.e = guardErr
		}
		m.mu.Unlock()
		if result.e != nil {
			return
		}
		authorized, authErr := m.authorizeDispatch(callCtx, *a.run.Snapshot, dispatchedOperation)
		if authErr != nil {
			result.e = authErr
			return
		}
		result.r, result.e = m.executeRegistryOperation(authorized, *a.run.Snapshot, dispatchedOperation, limits.ResultBytes)
	}()
	var result operationOutcome
	select {
	case result = <-results:
	case <-execution.deletedDone:
		return operationOutcome{}, context.Canceled
	case <-callCtx.Done():
		timer := time.NewTimer(time.Duration(limits.CancelGraceSeconds) * time.Second)
		select {
		case result = <-results:
			timer.Stop()
		case <-execution.deletedDone:
			timer.Stop()
			return operationOutcome{}, context.Canceled
		case <-timer.C:
			result.e = bad("operation-unresponsive", "操作未确认停止")
			result.r.Unknown = true
			m.mu.Lock()
			m.executionUnresponsiveLocked(execution, "操作未确认停止，任务派发已暂停")
			m.mu.Unlock()
		}
	}
	var rejected *catalogRejection
	if errors.As(result.e, &rejected) {
		result.r.BusinessError = &Failure{
			Code: rejected.cause.Code, Message: rejected.cause.Message,
			Evidence: &tools.ExecutionEvidence{Execution: "not-started", Changes: "none", Stage: "dispatch-gate"},
		}
	} else if callCtx.Err() != nil {
		result.e = callCtx.Err()
		result.r.Unknown = state.ExternalOperation(dispatchedOperation) || result.r.Unknown
	}
	return result, nil
}

func (a *agentExecution) settleOperationResult(ctx, dbCtx context.Context, execution *executionState, run Run, index int, c Capability, o Operation, call Call, barrier ExecutionBarrier, result operationOutcome) error {
	m := a.manager
	// 只有同一任务、同一审批基线且已发布的实体版本可以推进数据库指针。
	if v := result.r.Workspace; v != nil && !result.r.Unknown {
		valid := v.TaskID == run.TaskID && v.BaseRevision == o.WorkspaceRevision && v.Revision > v.BaseRevision && m.deps.Workspaces != nil
		if valid {
			actual, verifyErr := m.deps.Workspaces.Version(ctx, v.TaskID, v.Revision)
			valid = verifyErr == nil && actual == *v
		}
		if !valid {
			result.r.Workspace = nil
			result.e = bad("workspace-result-invalid", "工作区结果与任务、已批准基线或文件版本不符，保留原工作区")
		}
	}
	m.mu.Lock()
	defer m.mu.Unlock()
	if execution.deleted {
		return context.Canceled
	}
	if m.storageError {
		return storageFailure(errors.New("存储失败"))
	}
	if result.r.Task != nil {
		o.Task = result.r.Task
		o.PendingResult = append(json.RawMessage(nil), result.r.Value...)
		o.Status = StateWaitingTask
		_, err := m.store.ChangeRun(dbCtx, run.ID, "operation-task-accepted", func(tx sessionstore.Tx, r *Run) error {
			if err := saveOperation(dbCtx, tx, o); err != nil {
				return err
			}
			if err := saveCall(dbCtx, tx, call); err != nil {
				return err
			}
			if !state.Terminal(r.Status) && r.CancelRequestedAt == "" {
				r.Status = StateWaitingTask
				r.Phase = StateWaitingTask
				r.Resume = &RecoveryCursor{ResponseID: o.ModelRequestID, CallIndex: index}
			}
			return tx.Event(dbCtx, r, "operation/task-accepted", call.ID, &call.StepIndex, map[string]any{"operationId": o.ID, "task": o.Task})
		})
		if err != nil {
			m.storageFailedLocked(err)
			return storageFailure(err)
		}
		return worker.ErrSuspended
	}
	o.EndedAt = stamp(m.deps.Now())
	call.EndedAt = o.EndedAt
	// 当本次调用位于 Manager 锁之外时，重试记录会被持久化。
	var retryRaw string
	if e := m.store.LatestInstructionResult(dbCtx, call.ID, &retryRaw); e == nil {
		var persisted Call
		if json.Unmarshal([]byte(retryRaw), &persisted) == nil {
			call.Attempts = persisted.Attempts
		}
	}
	o.Status = "completed"
	call.Status = StateSucceeded
	if result.r.Unknown {
		o.Status = "unknown"
		call.Status = StateInterrupted
		call.Error = &Failure{Code: "outcome-unknown", Message: "操作已派发，结果未确认"}
		if result.r.BusinessError != nil {
			copy := *result.r.BusinessError
			call.Error = &copy
		}
		var cause *Error
		if errors.As(capabilityError(result.e), &cause) {
			call.Error = &Failure{Code: cause.Code, Message: cause.Message}
		}
		if state.EvidenceRecoveryRun(run) && call.Error.Evidence == nil {
			call.Error.Evidence = &tools.ExecutionEvidence{Execution: "unknown", Changes: "unknown", Recovery: "verify", Stage: "dispatch", Suggestion: "等待系统核实任务身份和真实回执，禁止重复提交"}
		}
	}
	if result.e != nil && call.Error == nil {
		call.Status = StateFailed
		call.Error = &Failure{Code: "operation-failed", Message: "操作执行失败，运行已停止"}
		var typed *Error
		if errors.As(capabilityError(result.e), &typed) {
			call.Error = &Failure{Code: typed.Code, Message: typed.Message}
		}
	}
	var catalogRejected *catalogRejection
	if result.r.BusinessError != nil && !result.r.Unknown && (result.e == nil || errors.As(result.e, &catalogRejected)) {
		call.Status = StateFailed
		call.Error = result.r.BusinessError
		if c.Metadata.Async {
			o.Task = nil // 明确未接受任务的预检拒绝，不保留虚假的异步任务指针。
		}
	}
	if call.Error != nil {
		call.Evidence = call.Error.Evidence
	}
	if len(result.r.Value) > run.Limits.ResultBytes {
		call.Status = StateFailed
		call.Error = &Failure{Code: "result-too-large", Message: "操作结果超过单次容量限制"}
		result.r.Value = nil
		result.e = bad("result-too-large", call.Error.Message)
	}
	if len(call.Attempts) > 0 && call.Attempts[len(call.Attempts)-1].Number < 3 {
		call.Attempts = append(call.Attempts, ToolAttempt{Number: call.Attempts[len(call.Attempts)-1].Number + 1, Error: call.Error})
	}
	o.Error = call.Error
	call.Result = result.r.Value
	call.Truncated = result.r.Truncated
	call.ReservedResultBytes = 0
	if resourceBudgetRun(run) && result.r.Unknown {
		// 未知结果的接受凭据也计量；保留未来核实回执所需的剩余容量。
		call.ReservedResultBytes = max(0, run.Limits.ResultBytes-len(call.Result))
	}
	_, err := m.store.ChangeRun(dbCtx, run.ID, "operation-result", func(tx sessionstore.Tx, r *Run) error {
		if r.Recovery != nil && r.Recovery.OperationID == o.ID && r.Recovery.Status == "correcting" {
			r.Recovery.Status, r.Recovery.Message = "recovered", "只读查询重试成功，继续任务"
			if call.Error != nil {
				r.Recovery.Status, r.Recovery.Message = "exhausted", "只读查询重试结束，已将具体原因交回模型"
			}
		}
		if !state.ContinuousRun(*r) && r.Usage.ResultBytes+len(call.Result) > r.Limits.RunResultBytes {
			call.Result = nil
			call.Status = StateFailed
			call.Error = &Failure{Code: "result-budget", Message: "运行结果总量达到上限"}
			o.Error = call.Error
			result.e = bad("result-budget", call.Error.Message)
		}
		if err := m.workflowSettleCall(dbCtx, tx, r, len(call.Result)); err != nil {
			return err
		}
		r.Usage.ResultBytes += len(call.Result)
		verifiedWorkspace := state.EvidenceRecoveryRun(*r) && result.r.BusinessError != nil && result.r.BusinessError.Evidence != nil && result.r.BusinessError.Evidence.Stage == "workspace-verified" && result.r.BusinessError.Evidence.Execution == "finished"
		if result.r.Workspace != nil && (!result.r.Unknown || verifiedWorkspace) {
			if err := commitWorkspaceVersion(dbCtx, tx, *result.r.Workspace); err != nil {
				return err
			}

		}
		if !o.ReadOnly() || state.ExternalOperation(o) || result.r.Unknown {
			if result.r.Unknown {
				barrier.Status = "unknown"
			} else {
				barrier.Status = "confirmed"
			}
			if err := saveBarrier(dbCtx, tx, barrier); err != nil {
				return err
			}
		}
		// 每个操作都持有资源租约，包括受信任内置操作。
		// 内置操作不创建执行屏障，但其租约仍
		// 必须在结果后释放，否则会阻塞后续派发。
		if err := settleOperationProtection(dbCtx, tx, o.ID, o.EndedAt, result.r.Unknown); err != nil {
			return err
		}
		if result.r.Unknown && state.EvidenceRecoveryRun(*r) && !state.Terminal(r.Status) && r.CancelRequestedAt == "" {
			state.BeginRecovery(r, &o, m.deps.Now())
		}
		if err := saveOperation(dbCtx, tx, o); err != nil {
			return err
		}
		if err := saveCall(dbCtx, tx, call); err != nil {
			return err
		}
		if result.r.Context != nil && !result.r.Unknown && result.e == nil && call.Status == StateSucceeded && call.Error == nil {
			item := *result.r.Context
			item.ID = m.deps.NewID()
			item.RunID = r.ID
			item.TaskID = r.TaskID
			item.CreatedAt = o.EndedAt
			item.EventSeq = state.NextSeq(r.LastSeq)
			item.CallID = call.ID
			item.Content = ""
			b, _ := json.Marshal(item)
			if _, err := tx.InsertContextItem(dbCtx, item.ID, item.RunID, item.TaskID, string(b)); err != nil {
				return err
			}
		}
		r.Resume = &RecoveryCursor{ResponseID: o.ModelRequestID, CallIndex: index + 1}
		if workflowDriver(*r) == "operation" && call.Status == StateSucceeded && r.CancelRequestedAt == "" && ctx.Err() == nil {
			output := string(call.Result)
			if output == "" {
				output = "null"
			}
			if e := state.ValidateWorkflowJSON(r.WorkflowOutputSchemaJSON, output); e != nil {
				result.e = e
			} else {
				r.WorkflowOutputCallID = call.ID
				r.Status = StateSucceeded
				r.EndedAt = o.EndedAt
				r.EndReason = "completed"
			}
		}
		return tx.Event(dbCtx, r, "call/finished", call.ID, &call.StepIndex, map[string]any{"operationId": o.ID, "status": call.Status, "error": call.Error})
	})
	if err != nil {
		m.storageFailedLocked(err)
		return storageFailure(err)
	}
	execution.nextStep++
	if result.r.Unknown {
		if o.Recovery != nil {
			return worker.ErrSuspended
		}
		return bad("outcome-unknown", "操作结果未知，必须人工核实")
	}
	if result.e != nil {
		return result.e
	}
	if workflowDriver(run) == "operation" && call.Status != StateSucceeded {
		return bad("operation-failed", "步骤能力调用失败，需要人工恢复")
	}
	return nil
}

// checkOperationGuardLocked 在等待外部维护检查时放开锁；返回前重验原执行和撤销状态。
func (a *agentExecution) checkOperationGuardLocked(ctx context.Context, execution *executionState, o Operation) error {
	m := a.manager
	guard := m.deps.DispatchGuard
	if guard == nil {
		return nil
	}
	m.mu.Unlock()
	err := guard()
	m.mu.Lock()
	if m.closed || m.storageError || m.executionLocked(o.RunID) != execution || execution.deleted || execution.finishing || ctx.Err() != nil {
		return context.Canceled
	}
	if err != nil {
		return err
	}
	return m.checkRevocations(ctx, *a.run.Snapshot, o)
}

// 仅转交各扩展包明确公开的错误，不输出底层诊断或服务正文。
func capabilityError(err error) error {
	var remote *mcp.Error
	var container *execution.Error
	var config *execconfig.Error
	var skill *skills.Error
	var files *workspace.Error
	switch {
	case errors.As(err, &remote):
		return &Error{Status: remote.Status, Code: remote.Code, Message: remote.Message}
	case errors.As(err, &container):
		return &Error{Status: container.Status, Code: container.Code, Message: container.Message}
	case errors.As(err, &config):
		return &Error{Status: config.Status, Code: config.Code, Message: config.Message}
	case errors.As(err, &skill):
		return &Error{Status: skill.Status, Code: skill.Code, Message: skill.Message}
	case errors.As(err, &files):
		return &Error{Status: files.Status, Code: files.Code, Message: files.Message}
	default:
		return err
	}
}
