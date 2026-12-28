package harness

import (
	"context"
	"crypto/sha256"
	"encoding/hex"
	"encoding/json"
	"errors"
	"net/http"
	"slices"
	"strings"
	"sync"
	"sync/atomic"
	"testing"
	"time"

	"elysian/server/internal/agent/harness/model"
	"elysian/server/internal/agent/harness/toolbridge"
	"elysian/server/internal/agent/hostexec"
	"elysian/server/internal/agent/kardia"
	"elysian/server/internal/agent/tools"
	"elysian/server/internal/contract"
	"elysian/server/internal/shared"
)

func testCronPlanDigest(t *testing.T, plan contract.CronPlan) string {
	t.Helper()
	plan.Digest = ""
	raw, err := json.Marshal(plan)
	if err != nil {
		t.Fatal(err)
	}
	sum := sha256.Sum256(raw)
	return hex.EncodeToString(sum[:])
}

type stubCronState struct {
	mu          sync.Mutex
	updatedAt   string
	jobName     string
	executions  int
	runNowCalls int
}

func stubCronPlugin(t *testing.T, st *stubCronState) *kardia.Plugin {
	t.Helper()
	str := tools.Schema{Type: tools.SchemaString}
	boolSch := tools.Schema{Type: tools.SchemaBoolean}
	intSch := tools.Schema{Type: tools.SchemaInteger}
	specs := []struct {
		name, action, effect string
		readOnly             bool
		props                map[string]tools.Schema
		req                  []string
	}{
		{"cron_list", "list", "read", true, map[string]tools.Schema{"enabled": boolSch, "query": str}, nil},
		{"cron_get", "get", "read", true, map[string]tools.Schema{"id": str}, []string{"id"}},
		{"cron_runs_list", "runs_list", "read", true, map[string]tools.Schema{"id": str, "limit": intSch}, []string{"id"}},
		{"cron_run_logs", "run_logs", "read", true, map[string]tools.Schema{"id": str, "runId": str, "offset": intSch}, []string{"id", "runId"}},
		{"cron_create", "create", "write", false, map[string]tools.Schema{"name": str, "schedule": str}, []string{"name", "schedule"}},
		{"cron_update", "update", "write", false, map[string]tools.Schema{"id": str, "name": str, "schedule": str}, []string{"id", "name", "schedule"}},
		{"cron_toggle", "toggle", "write", false, map[string]tools.Schema{"id": str, "enabled": boolSch}, []string{"id", "enabled"}},
		{"cron_delete", "delete", "write", false, map[string]tools.Schema{"id": str}, []string{"id"}},
		{"cron_run_now", "run_now", "execute", false, map[string]tools.Schema{"id": str, "requestId": str}, []string{"id"}},
		{"cron_run_cancel", "run_cancel", "write", false, map[string]tools.Schema{"id": str, "runId": str}, []string{"id", "runId"}},
	}
	return &kardia.Plugin{
		Name:   "cron-stub",
		Inject: kardia.InjectMap{tools.ServiceName: nil},
		Apply: func(c *kardia.Context, _ any) (kardia.Disposable, error) {
			descriptors := make([]tools.Descriptor, 0, len(specs))
			for _, spec := range specs {
				spec := spec
				descriptors = append(descriptors, tools.Descriptor{
					Name:        spec.name,
					Description: "定时任务测试工具 " + spec.name,
					Parameters:  tools.Schema{Type: tools.SchemaObject, Properties: spec.props, Required: spec.req},
					Metadata: tools.Metadata{
						Domain:       "cron",
						Action:       spec.action,
						Effect:       spec.effect,
						Exposure:     "agent",
						ResourceType: "cron",
						Version:      "1",
						ReadOnly:     spec.readOnly,
						Default:      true,
					},
					Handler: func(access *kardia.Context, args tools.Arguments) (any, error) {
						ctx := tools.Lifetime(access)
						if err := tools.ConsumeBackend(ctx, tools.DispatchID(ctx)); err != nil {
							return nil, err
						}
						if spec.readOnly {
							return map[string]any{"ok": true, "tool": spec.name}, nil
						}
						op, _ := tools.Payload(ctx).(Operation)
						if op.CronPlan == nil {
							return nil, &tools.BusinessError{
								Code:          "cron-plan-invalid",
								Message:       "缺少定时任务审批计划",
								NotDispatched: true,
								Evidence:      &tools.ExecutionEvidence{Execution: "not-started", Changes: "none", Recovery: "correct", Stage: "cron-preflight"},
							}
						}
						st.mu.Lock()
						defer st.mu.Unlock()
						if op.CronPlan.ExpectedUpdatedAt != "" && op.CronPlan.ExpectedUpdatedAt != st.updatedAt {
							return nil, &tools.BusinessError{
								Code:             "cron-approval-drift",
								Message:          "定时任务在审批期间已被修改，本次变更未执行",
								NotDispatched:    true,
								NoBusinessEffect: true,
								Evidence:         &tools.ExecutionEvidence{Execution: "not-started", Changes: "none", Recovery: "correct", Stage: "cron-preflight"},
							}
						}
						st.executions++
						if spec.name == "cron_update" {
							if name, ok := args["name"].(string); ok {
								st.jobName = name
							}
							st.updatedAt = "T3"
						}
						if spec.name == "cron_run_now" {
							st.runNowCalls++
							return map[string]any{"runId": "run-immediate-1", "status": "running"}, nil
						}
						return map[string]any{"ok": true, "tool": spec.name}, nil
					},
				})
			}
			return nil, tools.RegisterAll(c, descriptors...)
		},
	}
}

func TestCronPermissionMatrix(t *testing.T) {
	readTools := []string{"cron_list", "cron_get", "cron_runs_list", "cron_run_logs"}
	writeTools := []string{"cron_create", "cron_update", "cron_toggle", "cron_delete", "cron_run_now", "cron_run_cancel"}

	for _, mode := range []PermissionMode{PermissionAsk, PermissionAssist, PermissionFull} {
		snapshot := CapabilitySnapshot{PermissionMode: mode, PolicyVersion: PermissionPolicyVersion}
		for _, name := range readTools {
			op := Operation{Capability: Capability{
				Name:     name,
				Source:   "builtin",
				ReadOnly: true,
				Metadata: tools.Metadata{Domain: "cron", Exposure: "agent", ReadOnly: true},
			}}
			if direct, source := operationDecision(snapshot, op); !direct || source != "trusted-read-only" {
				t.Fatalf("只读工具 %s 在模式 %s 下应免审批放行，实际 direct=%v source=%q", name, mode, direct, source)
			}
			if err := authorizeOperationScope(snapshot, op); err != nil {
				t.Fatalf("只读工具 %s 作用域校验应放行，实际：%v", name, err)
			}
		}
		for _, name := range writeTools {
			op := Operation{Capability: Capability{
				Name:     name,
				Source:   "builtin",
				ReadOnly: false,
				Metadata: tools.Metadata{Domain: "cron", Exposure: "agent", ReadOnly: false},
			}}
			if direct, source := operationDecision(snapshot, op); direct || source != "human-approval" {
				t.Fatalf("写控工具 %s 在模式 %s 下必须强制人工审批，实际 direct=%v source=%q", name, mode, direct, source)
			}
			if err := authorizeOperationScope(snapshot, op); err == nil {
				t.Fatalf("写控工具 %s 缺少 CronPlan 时应被 authorizeOperationScope 拒绝", name)
			}
			op.CronPlan = &contract.CronPlan{Action: name, Impact: "test", Digest: "abc"}
			if err := authorizeOperationScope(snapshot, op); err != nil {
				t.Fatalf("写控工具 %s 持有 CronPlan 时应绕过长期授权，实际：%v", name, err)
			}
		}
	}
}

func TestCronWriteRequiresHumanApprovalInFullMode(t *testing.T) {
	writeCases := []struct {
		name string
		args map[string]any
	}{
		{"cron_create", map[string]any{"name": "n", "schedule": "0 * * * *"}},
		{"cron_update", map[string]any{"id": "job-1", "name": "n2", "schedule": "0 * * * *"}},
		{"cron_toggle", map[string]any{"id": "job-1", "enabled": false}},
		{"cron_delete", map[string]any{"id": "job-1"}},
		{"cron_run_now", map[string]any{"id": "job-1", "requestId": "req-1"}},
		{"cron_run_cancel", map[string]any{"id": "job-1", "runId": "run-1"}},
	}

	for _, tc := range writeCases {
		t.Run(tc.name, func(t *testing.T) {
			st := &stubCronState{updatedAt: "T1", jobName: "原名称"}
			bridge, err := toolbridge.NewWithPlugins(nil, stubCronPlugin(t, st))
			if err != nil {
				t.Fatal(err)
			}
			defer bridge.Close(t.Context())

			var proposed atomic.Int32
			baseNow := time.Date(2026, 12, 28, 12, 0, 0, 0, time.UTC)
			m, session, _ := agentManager(t, func(_ context.Context, _ model.Profile, r model.Request) (model.Response, error) {
				if r.ToolChoice == "store_working_memory" {
					return memoryReply(r), nil
				}
				if proposed.Add(1) == 1 {
					rawArgs, _ := json.Marshal(tc.args)
					return model.Response{FinishReason: "tool_calls", ToolCalls: []model.ToolCall{{ID: "c1", Name: tc.name, Arguments: rawArgs}}}, nil
				}
				return finalReply("已完成"), nil
			}, func(d *Deps) {
				continuousDeps(d)
				d.Tools = bridge
				d.Catalog = &Extensions{}
				d.Now = func() time.Time { return baseNow }
				d.PrepareCronPlan = func(_ context.Context, toolName string, _ []byte) (*contract.CronPlan, error) {
					p := contract.CronPlan{
						Action:            toolName,
						JobID:             "job-1",
						JobName:           "测试任务",
						Schedule:          "0 * * * *",
						ExpectedUpdatedAt: "T1",
						Impact:            "将修改定时任务",
					}
					p.Digest = testCronPlanDigest(t, p)
					return &p, nil
				}
				d.Approver = func(context.Context) *hostexec.Approval {
					return &hostexec.Approval{User: "admin", Session: "s1", Epoch: "e1"}
				}
				d.ApprovalActive = func(a hostexec.Approval) bool { return a.Session == "s1" && a.Epoch == "e1" }
			})

			run := agentHTTPJSON[Run](t, m.Router(), "POST", "/sessions/"+session.ID+"/tasks", AgentInput{
				RequestID:         "cron-full-" + tc.name,
				Content:           "执行定时任务操作",
				AuthorizationMode: AuthorizationOnDemand,
				ExtensionMode:     "enabled",
				PermissionMode:    PermissionFull,
			}, http.StatusAccepted)

			approval := waitingApproval(t, m, run.ID)
			if approval.Access != nil {
				t.Fatalf("%s 审批不应挂载长期 AccessRequest：%+v", tc.name, approval.Access)
			}
			if approval.Operation.CronPlan == nil || approval.Operation.CronPlan.Action != tc.name {
				t.Fatalf("%s 审批缺少冻结 CronPlan：%+v", tc.name, approval.Operation.CronPlan)
			}
			expires, err := time.Parse(time.RFC3339Nano, approval.ExpiresAt)
			if err != nil || expires.Sub(baseNow) != 5*time.Minute {
				t.Fatalf("%s 审批有效期应恰好为 5 分钟，实际 created=%s expires=%s err=%v", tc.name, approval.CreatedAt, approval.ExpiresAt, err)
			}

			decided, err := m.Decide(t.Context(), approval.ID, "approved")
			if err != nil {
				t.Fatalf("批准失败：%v", err)
			}
			if decided.Human == nil || decided.Human.Digest != approval.Operation.CronPlan.Digest || decided.Human.ExpiresAt != approval.ExpiresAt {
				t.Fatalf("%s 批准未正确绑定 Human 身份与 CronPlan 摘要：%+v", tc.name, decided.Human)
			}

			done := runtimeFinished(t, m, run.ID)
			if done.Status != StateSucceeded {
				t.Fatalf("%s 运行未成功：status=%s err=%+v", tc.name, done.Status, done.Error)
			}
			if tc.name == "cron_run_now" {
				calls, err := m.Calls(t.Context(), run.ID, "", 20)
				if err != nil {
					t.Fatal(err)
				}
				found := false
				for _, call := range calls.Items {
					if call.Tool == "cron_run_now" {
						found = true
						if !strings.Contains(string(call.Result), `"runId":"run-immediate-1"`) || !strings.Contains(string(call.Result), `"status":"running"`) {
							t.Fatalf("cron_run_now 应立即返回 runId 与 status=running，实际：%s", call.Result)
						}
					}
				}
				if !found {
					t.Fatalf("未找到 cron_run_now 调用记录：%+v", calls.Items)
				}
				ops, err := m.Operations(t.Context(), run.ID)
				if err != nil || len(ops) != 1 || ops[0].Task != nil || ops[0].Status == StateWaitingTask {
					t.Fatalf("cron_run_now 不应进入 StateWaitingTask：%+v err=%v", ops, err)
				}
			}
		})
	}
}

func TestCronApprovalExpiryLoginChangeAndTOCTOUDrift(t *testing.T) {
	for _, scenario := range []string{"expired-before-dispatch", "login-changed", "toctou-drift", "no-approver"} {
		t.Run(scenario, func(t *testing.T) {
			st := &stubCronState{updatedAt: "T1", jobName: "原名称"}
			bridge, err := toolbridge.NewWithPlugins(nil, stubCronPlugin(t, st))
			if err != nil {
				t.Fatal(err)
			}
			defer bridge.Close(t.Context())

			baseNow := time.Date(2026, 12, 28, 12, 0, 0, 0, time.UTC)
			var elapsed atomic.Int64
			var proposed atomic.Int32
			m, session, _ := agentManager(t, func(_ context.Context, _ model.Profile, r model.Request) (model.Response, error) {
				if r.ToolChoice == "store_working_memory" {
					return memoryReply(r), nil
				}
				if proposed.Add(1) == 1 {
					rawArgs, _ := json.Marshal(map[string]any{"id": "job-1", "name": "拟修改名称", "schedule": "0 * * * *"})
					return model.Response{FinishReason: "tool_calls", ToolCalls: []model.ToolCall{{ID: "u1", Name: "cron_update", Arguments: rawArgs}}}, nil
				}
				return finalReply("结束"), nil
			}, func(d *Deps) {
				continuousDeps(d)
				d.Tools = bridge
				d.Catalog = &Extensions{}
				d.Now = func() time.Time { return baseNow.Add(time.Duration(elapsed.Load())) }
				d.PrepareCronPlan = func(_ context.Context, toolName string, _ []byte) (*contract.CronPlan, error) {
					p := contract.CronPlan{
						Action:            toolName,
						JobID:             "job-1",
						JobName:           "拟修改名称",
						Schedule:          "0 * * * *",
						ExpectedUpdatedAt: "T1",
						Impact:            "将修改任务",
					}
					p.Digest = testCronPlanDigest(t, p)
					return &p, nil
				}
				d.Approver = func(context.Context) *hostexec.Approval {
					if scenario == "no-approver" {
						return nil
					}
					return &hostexec.Approval{User: "admin", Session: "s1", Epoch: "e1"}
				}
				d.ApprovalActive = func(a hostexec.Approval) bool {
					return scenario != "login-changed" && a.Session == "s1" && a.Epoch == "e1"
				}
			})

			run := agentHTTPJSON[Run](t, m.Router(), "POST", "/sessions/"+session.ID+"/tasks", AgentInput{
				RequestID:         "cron-guard-" + scenario,
				Content:           "更新定时任务",
				AuthorizationMode: AuthorizationOnDemand,
				ExtensionMode:     "enabled",
				PermissionMode:    PermissionFull,
			}, http.StatusAccepted)

			approval := waitingApproval(t, m, run.ID)
			switch scenario {
			case "no-approver":
				if _, err := m.Decide(t.Context(), approval.ID, "approved"); err == nil {
					t.Fatal("缺少 Approver 时必须拒绝批准")
				}
				return
			case "expired-before-dispatch":
				elapsed.Store(int64(6 * time.Minute))
				if _, err := m.Decide(t.Context(), approval.ID, "approved"); err == nil {
					t.Fatal("超过 5 分钟后批准必须被拒绝")
				}
				return
			case "toctou-drift":
				st.mu.Lock()
				st.updatedAt = "T2"
				st.jobName = "他人已改配置"
				st.mu.Unlock()
			}

			if _, err := m.Decide(t.Context(), approval.ID, "approved"); err != nil {
				t.Fatalf("批准失败：%v", err)
			}
			done := runtimeFinished(t, m, run.ID)

			st.mu.Lock()
			gotExec, gotName, gotUpdated := st.executions, st.jobName, st.updatedAt
			st.mu.Unlock()
			if gotExec != 0 {
				t.Fatalf("%s 场景不应执行变更，实际 executions=%d", scenario, gotExec)
			}
			if scenario == "toctou-drift" {
				if gotName != "他人已改配置" || gotUpdated != "T2" {
					t.Fatalf("TOCTOU 漂移被覆盖：name=%s updatedAt=%s", gotName, gotUpdated)
				}
				calls, err := m.Calls(t.Context(), run.ID, "", 20)
				if err != nil {
					t.Fatal(err)
				}
				found := false
				for _, call := range calls.Items {
					if call.Tool == "cron_update" && call.Error != nil && call.Error.Code == "cron-approval-drift" {
						found = true
					}
				}
				if !found {
					t.Fatalf("未记录 cron-approval-drift 拒绝回执：%+v", calls.Items)
				}
			} else if done.Status == StateSucceeded {
				t.Fatalf("%s 场景运行不应成功：%+v", scenario, done)
			}
		})
	}
}

func TestWithCurrentAgentToolsBackfillsAndFiltersCronTools(t *testing.T) {
	allCron := []string{
		"cron_list", "cron_get", "cron_runs_list", "cron_run_logs",
		"cron_create", "cron_update", "cron_toggle", "cron_delete",
		"cron_run_now", "cron_run_cancel",
	}

	env := Environment{
		Tools:           []string{"platform_sample", "cron_list", "cron_create"},
		TrustedReadOnly: []string{"cron_list"},
	}
	agent := &dockerSelectionTools{schemas: []tools.PublicSchema{
		{Name: "platform_sample", Metadata: tools.Metadata{Exposure: "agent", Domain: "platform"}},
	}}
	m := &Manager{deps: Deps{Tools: agent}}

	filtered := m.withCurrentAgentTools(env)
	if !slices.Equal(filtered.Tools, []string{"platform_sample"}) || len(filtered.TrustedReadOnly) != 0 {
		t.Fatalf("服务未装配时应过滤 cron_* 工具与信任：tools=%v trusted=%v", filtered.Tools, filtered.TrustedReadOnly)
	}

	for _, name := range allCron {
		agent.schemas = append(agent.schemas, tools.PublicSchema{Name: name, Metadata: tools.Metadata{Exposure: "agent", Domain: "cron"}})
	}
	backfilled := m.withCurrentAgentTools(filtered)
	for _, name := range allCron {
		if !slices.Contains(backfilled.Tools, name) {
			t.Fatalf("应自动补齐 %s，实际：%v", name, backfilled.Tools)
		}
	}
}

func TestCronExtensionsPrepareAndDispatchExpiryGuards(t *testing.T) {
	baseNow := time.Date(2026, 12, 28, 12, 0, 0, 0, time.UTC)
	plan := contract.CronPlan{
		Action:            "cron_update",
		JobID:             "job-1",
		ExpectedUpdatedAt: "T1",
		Impact:            "将修改定时任务",
	}
	plan.Digest = testCronPlanDigest(t, plan)

	ext := &Extensions{
		PrepareCronPlan: func(_ context.Context, toolName string, _ []byte) (*contract.CronPlan, error) {
			if toolName != "cron_update" {
				t.Fatalf("unexpected tool: %s", toolName)
			}
			p := plan
			return &p, nil
		},
	}
	snap := CapabilitySnapshot{AuthorizationMode: AuthorizationOnDemand}
	readOp := Operation{
		Capability: Capability{Name: "cron_list", Source: "builtin", ReadOnly: true, Metadata: tools.Metadata{Domain: "cron", Exposure: "agent", ReadOnly: true}},
		Access:     &AccessRequest{Digest: "should-not-exist"},
	}
	if prepared, err := ext.Prepare(t.Context(), snap, readOp); err != nil || prepared.CronPlan != nil {
		t.Fatalf("只读 cron 工具不应生成 CronPlan：%+v err=%v", prepared, err)
	}
	writeOp := Operation{
		Capability:    Capability{Name: "cron_update", Source: "builtin", ReadOnly: false, Metadata: tools.Metadata{Domain: "cron", Exposure: "agent"}},
		ArgumentsJSON: `{"id":"job-1","name":"x","schedule":"0 * * * *"}`,
		Access:        &AccessRequest{Digest: "must-be-cleared"},
	}
	prepared, err := ext.Prepare(t.Context(), snap, writeOp)
	if err != nil || prepared.CronPlan == nil || prepared.CronPlan.Digest != plan.Digest || prepared.Access != nil {
		t.Fatalf("写控 cron 工具应生成冻结 CronPlan 并清空 Access：%+v err=%v", prepared, err)
	}

	// 直接校验 authorizeDispatch 在批准后过期、摘要不符、缺少 human-approval 时均失败闭合。
	s, _ := openRuntimeTestStore(t)
	var now time.Time
	now = baseNow
	m := &Manager{
		store:         s,
		toolAuthority: tools.NewAuthority(),
		deps: Deps{
			Now:            func() time.Time { return now },
			ApprovalActive: func(a hostexec.Approval) bool { return a.Epoch == "e1" },
		},
	}
	validOp := Operation{
		ID:             "op-1",
		RunID:          "run-1",
		DispatchID:     "disp-1",
		ApprovalID:     "appr-1",
		DecisionSource: "human-approval",
		ArgumentsJSON:  `{"id":"job-1","name":"x","schedule":"0 * * * *"}`,
		Capability:     writeOp.Capability,
		CronPlan:       &plan,
		Human:          &hostexec.Approval{User: "admin", Session: "s1", Epoch: "e1", Digest: plan.Digest, ExpiresAt: stamp(baseNow.Add(5 * time.Minute))},
	}

	// 1. 批准后超过 5 分钟 -> 拒绝派发。
	now = baseNow.Add(5 * time.Minute)
	if _, err := m.authorizeDispatch(t.Context(), snap, validOp); err == nil || !strings.Contains(err.Error(), "过期") {
		t.Fatalf("批准后超过 5 分钟应拒绝派发，实际：%v", err)
	}

	// 2. 摘要被篡改 -> 拒绝派发。
	now = baseNow.Add(time.Minute)
	tampered := validOp
	tamperedPlan := plan
	tamperedPlan.JobID = "job-2"
	tamperedPlan.Digest = testCronPlanDigest(t, tamperedPlan)
	tampered.CronPlan = &tamperedPlan
	if _, err := m.authorizeDispatch(t.Context(), snap, tampered); err == nil || !strings.Contains(err.Error(), "不符") {
		t.Fatalf("CronPlan 摘要与 Human 绑定不符应拒绝派发，实际：%v", err)
	}

	// 3. 缺少 human-approval 来源 -> 拒绝派发。
	wrongSource := validOp
	wrongSource.DecisionSource = "full-authorized"
	if _, err := m.authorizeDispatch(t.Context(), snap, wrongSource); err == nil {
		t.Fatal("非 human-approval 来源必须拒绝派发")
	}

	// 4. 改密 / 会话失效 -> 拒绝派发。
	staleEpoch := validOp
	staleHuman := *validOp.Human
	staleHuman.Epoch = "e0"
	staleEpoch.Human = &staleHuman
	if _, err := m.authorizeDispatch(t.Context(), snap, staleEpoch); err == nil {
		t.Fatal("ApprovalActive 返回 false 时必须拒绝派发")
	}

	// 5. PrepareCronPlan 的 4xx 校验/冲突错误包装为 cron-plan，取消/503/内部错误保持原样。
	for _, errCase := range []struct {
		name     string
		err      error
		wantCode string
	}{
		{name: "invalid-request", err: shared.InvalidRequest("Cron 表达式无效"), wantCode: "cron-plan"},
		{name: "not-found", err: shared.NotFound("未找到定时任务"), wantCode: "cron-plan"},
		{name: "conflict", err: shared.Conflict("任务版本已变化"), wantCode: "cron-plan"},
		{name: "unavailable", err: shared.Unavailable("定时任务服务不可用"), wantCode: ""},
		{name: "canceled", err: context.Canceled, wantCode: ""},
		{name: "internal", err: errors.New("sqlite io error"), wantCode: ""},
	} {
		t.Run("prepare-err-"+errCase.name, func(t *testing.T) {
			e := &Extensions{
				PrepareCronPlan: func(context.Context, string, []byte) (*contract.CronPlan, error) {
					return nil, errCase.err
				},
			}
			_, gotErr := e.Prepare(t.Context(), snap, writeOp)
			var hErr *Error
			if errCase.wantCode != "" {
				if !errors.As(gotErr, &hErr) || hErr.Code != errCase.wantCode {
					t.Fatalf("expected harness error code %q, got %v", errCase.wantCode, gotErr)
				}
			} else if !errors.Is(gotErr, errCase.err) {
				t.Fatalf("expected original fatal error %v, got %v", errCase.err, gotErr)
			}
		})
	}
}

func TestCronPreparePlanRejectionRecoversRun(t *testing.T) {
	for _, path := range []string{"extensions-prepare", "deps-fallback"} {
		t.Run(path, func(t *testing.T) {
			st := &stubCronState{updatedAt: "T1", jobName: "新任务"}
			bridge, err := toolbridge.NewWithPlugins(nil, stubCronPlugin(t, st))
			if err != nil {
				t.Fatal(err)
			}
			defer bridge.Close(t.Context())

			baseNow := time.Date(2026, 12, 28, 12, 0, 0, 0, time.UTC)
			var proposed atomic.Int32
			prepareFn := func(_ context.Context, toolName string, rawArgs []byte) (*contract.CronPlan, error) {
				var args struct {
					Name     string `json:"name"`
					Schedule string `json:"schedule"`
				}
				_ = json.Unmarshal(rawArgs, &args)
				if args.Schedule == "bad-cron" {
					return nil, shared.InvalidRequest("Cron 表达式无效")
				}
				p := contract.CronPlan{
					Action:   toolName,
					JobName:  args.Name,
					Schedule: args.Schedule,
					Impact:   "将创建定时任务",
				}
				p.Digest = testCronPlanDigest(t, p)
				return &p, nil
			}

			m, session, _ := agentManager(t, func(_ context.Context, _ model.Profile, r model.Request) (model.Response, error) {
				if r.ToolChoice == "store_working_memory" {
					return memoryReply(r), nil
				}
				switch proposed.Add(1) {
				case 1:
					rawArgs, _ := json.Marshal(map[string]any{"name": "测试任务", "schedule": "bad-cron"})
					return model.Response{FinishReason: "tool_calls", ToolCalls: []model.ToolCall{{ID: "c1", Name: "cron_create", Arguments: rawArgs}}}, nil
				case 2:
					text := allRequestText(r)
					if !strings.Contains(text, "not-started") || !strings.Contains(text, "cron-plan") || !strings.Contains(text, "correct") || !strings.Contains(text, "Cron 表达式无效") {
						t.Errorf("第二轮缺少可纠正的 cron-plan 拒绝回执：%s", text)
					}
					rawArgs, _ := json.Marshal(map[string]any{"name": "测试任务", "schedule": "0 * * * *"})
					return model.Response{FinishReason: "tool_calls", ToolCalls: []model.ToolCall{{ID: "c2", Name: "cron_create", Arguments: rawArgs}}}, nil
				default:
					return finalReply("已按正确表达式创建"), nil
				}
			}, func(d *Deps) {
				continuousDeps(d)
				d.Tools = bridge
				ext := &Extensions{}
				if path == "extensions-prepare" {
					ext.PrepareCronPlan = prepareFn
				} else {
					d.PrepareCronPlan = prepareFn
				}
				d.Catalog = ext
				d.Now = func() time.Time { return baseNow }
				d.Approver = func(context.Context) *hostexec.Approval {
					return &hostexec.Approval{User: "admin", Session: "s1", Epoch: "e1"}
				}
				d.ApprovalActive = func(a hostexec.Approval) bool { return a.Session == "s1" && a.Epoch == "e1" }
			})

			run := agentHTTPJSON[Run](t, m.Router(), "POST", "/sessions/"+session.ID+"/tasks", AgentInput{
				RequestID:         "cron-recover-" + path,
				Content:           "帮我创建定时任务",
				AuthorizationMode: AuthorizationOnDemand,
				ExtensionMode:     "enabled",
				PermissionMode:    PermissionFull,
			}, http.StatusAccepted)

			approval := waitingApproval(t, m, run.ID)
			if approval.Operation.CronPlan == nil || approval.Operation.CronPlan.Schedule != "0 * * * *" {
				t.Fatalf("应进入纠正后的审批请求，实际：%+v", approval.Operation.CronPlan)
			}
			if _, err := m.Decide(t.Context(), approval.ID, "approved"); err != nil {
				t.Fatalf("批准失败：%v", err)
			}
			done := runtimeFinished(t, m, run.ID)
			if done.Status != StateSucceeded || proposed.Load() != 3 {
				t.Fatalf("纠正后运行应成功结束：status=%s proposals=%d err=%+v", done.Status, proposed.Load(), done.Error)
			}
			calls, err := m.Calls(t.Context(), run.ID, "", 20)
			if err != nil {
				t.Fatal(err)
			}
			foundRejected := false
			for _, call := range calls.Items {
				if call.Tool == "cron_create" && call.Status == StateFailed && call.Error != nil && call.Error.Code == "cron-plan" && call.Evidence != nil && call.Evidence.Execution == "not-started" && call.Evidence.Changes == "none" && call.Evidence.Recovery == "correct" {
					foundRejected = true
				}
			}
			if !foundRejected {
				t.Fatalf("未记录可恢复的 cron-plan 拒绝调用证据：%+v", calls.Items)
			}
		})
	}
}

func TestCronApprovalLocalExpiry(t *testing.T) {
	original := time.Local
	time.Local = time.FixedZone("Local", -5*3600)
	defer func() { time.Local = original }()
	const expires = "2026-11-01T06:02:00Z"
	approvals := []Approval{{ExpiresAt: expires, Operation: Operation{CronPlan: &contract.CronPlan{}}}, {ExpiresAt: expires}}
	got := new(Manager).approvalResponses(t.Context(), approvals)
	if got[0].approval.ExpiresAt != "2026-11-01T01:02:00-05:00" || got[1].approval.ExpiresAt != expires || approvals[0].ExpiresAt != expires {
		t.Fatal("定时任务审批到期时刻只应在本域响应中按服务器偏移展示")
	}
}
