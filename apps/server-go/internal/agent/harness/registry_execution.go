package harness

import (
	"context"
	"encoding/json"
	"errors"

	hstate "elysian/server/internal/agent/harness/state"
	"elysian/server/internal/agent/hostexec"
	"elysian/server/internal/agent/jsonvalue"
	"elysian/server/internal/agent/kardia"
	"elysian/server/internal/agent/tools"
	"elysian/server/internal/agent/webfetch"
)

func (m *Manager) authorizeDispatch(ctx context.Context, s CapabilitySnapshot, o Operation) (context.Context, error) {
	if err := waitRecords(m.store, ctx); err != nil {
		return nil, err
	}
	args, err := jsonvalue.Object([]byte(o.ArgumentsJSON))
	if err != nil {
		return nil, err
	}
	binding, err := tools.NewDispatchBinding(o.RunID, o.ID, o.DispatchID, o.Capability.Name, args, s.Digest)
	if err != nil {
		return nil, err
	}
	authorized, err := m.toolAuthority.Authorize(ctx, binding, o, func(checkCtx context.Context) error {
		guardErr := m.checkDispatchGuard()
		if o.Capability.Metadata.Domain == "host" && !o.ReadOnly() {
			if o.Capability.Name == "host_process_cancel" && (o.Human == nil || o.Human.Digest != hstate.DigestJSON(o.ArgumentsJSON)) {
				return bad("host-approval", "进程与本次批准不符")
			}
			if o.Human == nil || o.DecisionSource != "human-approval" || o.ApprovalID == "" || m.deps.ApprovalActive == nil || !m.deps.ApprovalActive(*o.Human) || approvalExpired(Approval{ExpiresAt: o.Human.ExpiresAt}, m.deps.Now()) {
				return bad("host-approval", "终端批准已过期或登录身份发生变化")
			}
		}
		if o.Capability.Metadata.Domain == "cron" && !o.ReadOnly() {
			if o.CronPlan == nil || o.CronPlan.Digest == "" || o.Human == nil || o.Human.Digest != o.CronPlan.Digest {
				return bad("cron-approval", "定时任务计划与本次批准不符")
			}
			if o.DecisionSource != "human-approval" || o.ApprovalID == "" || m.deps.ApprovalActive == nil || !m.deps.ApprovalActive(*o.Human) || approvalExpired(Approval{ExpiresAt: o.Human.ExpiresAt}, m.deps.Now()) {
				return bad("cron-approval", "定时任务批准已过期或登录身份发生变化")
			}
		}
		if err := m.store.DispatchError(); err != nil {
			return err
		}
		stored, err := readOperation(checkCtx, m.store, o.ID)
		if err != nil {
			return err
		}
		if stored.Status != "dispatched" || stored.DispatchID != o.DispatchID || hstate.DigestJSON(stored) != hstate.DigestJSON(o) {
			return bad("dispatch-changed", "派发操作与持久化授权不符")
		}
		run, err := m.store.Get(checkCtx, o.RunID)
		if err != nil {
			return err
		}
		if run.CancelRequestedAt != "" || run.Status != StateRunning {
			return context.Canceled
		}
		m.mu.Lock()
		defer m.mu.Unlock()
		if m.closed || m.storageError || checkCtx.Err() != nil {
			return context.Canceled
		}
		if err := m.checkOperationAuthorization(checkCtx, o); err != nil {
			return err
		}
		if err := m.checkRevocations(checkCtx, s, o); err != nil {
			return err
		}
		if err := m.checkFixedGrants(s); err != nil {
			return err
		}
		return guardErr
	})
	if err != nil {
		return nil, err
	}
	if o.Capability.Source == "builtin" {
		authorized = m.bindBuiltinDescriptor(authorized, o.Capability.Name, &o)
	}
	return authorized, nil
}

func (m *Manager) checkFixedGrants(s CapabilitySnapshot) error {
	if len(s.Grants) == 0 {
		return nil
	}
	extensions := m.extensionServices()
	if extensions == nil || extensions.Config == nil {
		return bad("execution-unavailable", "无法复核固定授权：授权配置未就绪")
	}
	for _, grant := range s.Grants {
		if _, err := extensions.Config.GetGrant(grant.ID, grant.Revision, false); err != nil {
			return err
		}
	}
	return nil
}

func capabilityMetadata(c Capability) tools.Metadata {
	metadata := c.Metadata
	if metadata.Domain == "" {
		metadata.Domain = c.Source
	}
	if metadata.Action == "" {
		metadata.Action = c.Name
	}
	if metadata.Effect == "" {
		if c.ReadOnly {
			metadata.Effect = "read"
		} else {
			metadata.Effect = "write"
		}
	}
	if metadata.Exposure == "" {
		metadata.Exposure = "agent"
	}
	if metadata.Version == "" {
		metadata.Version = "1"
	}
	if metadata.Backend == "" {
		switch c.Source {
		case "workspace":
			metadata.Backend = "workspace"
		case "mcp-tool", "mcp-resource", "mcp-prompt":
			metadata.Backend = "mcp"
		case "skill-load", toolDiscoverySource:
			metadata.Backend = "store"
		default:
			metadata.Backend = "domain"
		}
	}
	metadata.ReadOnly = c.ReadOnly
	return metadata
}

func (m *Manager) registerRunCatalog(ctx context.Context, s CapabilitySnapshot) error {
	descriptors := []tools.Descriptor{}
	for _, capability := range append(append([]Capability{}, s.Tools...), s.Materials...) {
		c := capability
		if c.Source == "wiki" {
			return bad("context-retired", "旧能力快照包含已退役的内置工具")
		}
		description := c.Description
		if description == "" {
			description = c.Name
		}
		var handler kernelHandler
		if hstate.IsKernelSource(c.Source) {
			var err error
			handler, err = handlerForKernelCapability(c)
			if err != nil {
				return err
			}
			if handler.execute != nil {
				continue
			}
		}
		if c.Source == "builtin" {
			continue
		}
		var schema map[string]any
		if err := json.Unmarshal(c.Parameters, &schema); err != nil {
			return err
		}
		descriptors = append(descriptors, tools.Descriptor{Name: c.Name, Description: description, JSONParameters: schema, Metadata: capabilityMetadata(c), ValidateArguments: func(args tools.Arguments) error {
			raw, err := json.Marshal(args)
			if err != nil {
				return err
			}
			if handler.validateArgs != nil {
				return handler.validateArgs(raw)
			}
			if m.deps.Catalog == nil {
				return bad("capability-unavailable", "扩展能力不可用")
			}
			return m.deps.Catalog.Validate(c, raw)
		}, Handler: func(access *kardia.Context, args tools.Arguments) (any, error) {
			ctx := tools.Lifetime(access)
			o, ok := tools.Payload(ctx).(Operation)
			if !ok || hstate.DigestJSON(o.Capability) != hstate.DigestJSON(c) || o.SnapshotDigest != s.Digest {
				return nil, bad("dispatch-changed", "工具处理器与固定授权不符")
			}
			if handler.executeInCatalog != nil {
				return handler.executeInCatalog(m, ctx, s, o)
			}
			if c.Source == "skill-load" && s.ToolLoading == onDemandToolsV2 {
				if err := tools.ConsumeBackend(ctx, o.DispatchID); err != nil {
					return nil, err
				}
				return m.executeSkillLoadV2(ctx, s, o)
			}
			if m.deps.Catalog == nil {
				return nil, bad("capability-unavailable", "扩展能力不可用")
			}
			if err := m.deps.Catalog.Check(ctx, s, o); err != nil {
				return nil, err
			}
			if err := waitRecords(m.store, ctx); err != nil {
				return CapabilityResult{BusinessError: &Failure{Code: "record-storage-unavailable", Message: "执行前记录副本同步失败，该操作未派发", Evidence: &tools.ExecutionEvidence{Execution: "not-started", Changes: "none", Recovery: "correct", Stage: "dispatch-gate"}}}, nil
			}

			if err := tools.Revalidate(ctx); err != nil {
				return nil, err
			}
			return m.deps.Catalog.ExecuteBackend(ctx, s, o)
		}})
	}
	return m.toolRuntime.RegisterCatalogContext(ctx, s.Digest, descriptors)
}

func (m *Manager) executeRegistryOperation(ctx context.Context, s CapabilitySnapshot, o Operation, limit int) (finalResult CapabilityResult, finalErr error) {
	if err := m.checkBuiltinCatalog(o); err != nil {
		return CapabilityResult{}, err
	}
	if err := m.registerRunCatalog(ctx, s); err != nil {
		return CapabilityResult{}, err
	}
	defer func() { finalErr = errors.Join(finalErr, m.toolRuntime.ReleaseCatalog(s.Digest)) }()
	args, err := jsonvalue.Object([]byte(o.ArgumentsJSON))
	if err != nil {
		return CapabilityResult{}, err
	}
	value, err := m.executeRegistryWithRetry(ctx, s, o, args)
	if err != nil {
		if errors.Is(err, hostexec.ErrUnconfirmed) {
			return CapabilityResult{Unknown: true}, err
		}
		var rejected *catalogRejection
		if errors.As(err, &rejected) {
			return CapabilityResult{}, rejected
		}
		if business, ok := tools.AsBusinessError(err); ok && ctx.Err() == nil && (recoverableBusinessError(o.Capability, business) || hstate.SupportedRecoveryPolicy(s.RecoveryPolicy) && (business.NotDispatched || o.Capability.Source == "builtin" && business.NoBusinessEffect)) {
			result := CapabilityResult{BusinessError: businessFailure(business)}
			if value != nil {
				raw, truncated, projectErr := projectResult(value, limit)
				if projectErr != nil {
					return CapabilityResult{}, projectErr
				}
				if o.Capability.Metadata.Domain == "host" {
					if result, ok := value.(map[string]any); ok && result["truncated"] == true {
						truncated = true
					}
				}
				result.Value, result.Truncated = raw, truncated
			}
			return result, nil
		}
		// 仅内置网页工具定义的安全业务错误可继续交给模型，不透传底层错误。
		var webError *webfetch.Error
		if o.Capability.Source == "builtin" && o.Capability.Name == "web_fetch" && ctx.Err() == nil && errors.As(err, &webError) {
			return CapabilityResult{BusinessError: &Failure{Code: webError.Code, Message: webError.Message}}, nil
		}
		// 同步内置工具已声明可公开的业务原因：保留精确文案，运行仍终止，不推断未派发。
		if o.Capability.Source == "builtin" && ctx.Err() == nil {
			if business, ok := tools.AsBusinessError(err); ok {
				return CapabilityResult{}, bad(business.Code, business.Message)
			}
		}
		if result, ok := value.(CapabilityResult); ok {
			return classifyRecoveryResult(s, o, result), err
		}
		if o.Capability.Metadata.Async {
			return CapabilityResult{Unknown: true}, err
		}
		return CapabilityResult{}, err
	}
	if submitted, ok := value.(tools.Submission); ok {
		if !o.Capability.Metadata.Async || submitted.Task.ID == "" || submitted.Task.Domain == "" || submitted.Task.RequestID == "" {
			return CapabilityResult{Unknown: true}, bad("invalid-task-reference", "异步提交缺少可恢复的任务身份")
		}
		if expected := o.Task; expected != nil && (expected.Domain != submitted.Task.Domain || expected.ID != "" && expected.ID != submitted.Task.ID || expected.RequestID != "" && expected.RequestID != submitted.Task.RequestID) {
			return CapabilityResult{Unknown: true}, bad("task-identity-changed", "提交回执与固定任务身份不符")
		}
		raw, _, err := projectResult(submitted.Value, limit)
		return CapabilityResult{Value: raw, Task: &submitted.Task}, err
	}
	if result, ok := value.(CapabilityResult); ok {
		return classifyRecoveryResult(s, o, result), nil
	}
	if o.Capability.Metadata.Async {
		return CapabilityResult{Unknown: true}, bad("invalid-task-reference", "异步工具未返回可恢复的接受回执")
	}
	if o.Capability.Source != "builtin" {
		return CapabilityResult{}, errors.New("工具结果类型无效")
	}
	raw, truncated, err := projectResult(value, limit)
	if o.Capability.Metadata.Domain == "host" {
		if result, ok := value.(map[string]any); ok && result["truncated"] == true {
			truncated = true
		}
	}
	return CapabilityResult{Value: raw, Truncated: truncated}, err
}

func recoverableBusinessError(c Capability, failure *tools.BusinessError) bool {
	if c.Source != "builtin" {
		return false
	}
	if c.ReadOnly && !c.Metadata.Async {
		return true
	}
	if c.Metadata.Async {
		return c.Metadata.TaskRequestArgument != "" && failure.NotDispatched
	}
	// 同步写工具的输入预检拒绝：变更未派发，业务原因原样交回模型纠正；
	// NotDispatched 只能由可信内置域在预检处声明，执行中失败不会置位。
	return failure.NotDispatched
}
