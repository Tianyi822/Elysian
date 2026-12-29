package cron

import (
	"context"
	"encoding/json"
	"errors"
	"net/http"
	"net/http/httptest"
	"path/filepath"
	"slices"
	"strings"
	"testing"
	"time"

	"elysian/server/internal/agent/kardia"
	"elysian/server/internal/agent/tools"
	"elysian/server/internal/contract"
	domain "elysian/server/internal/cron"
	"elysian/server/internal/seam"
)

func newTestCronFacade(t *testing.T, auth func(context.Context) error) (*domain.AgentFacade, http.Handler, func()) {
	t.Helper()
	dir := t.TempDir()
	now := time.Date(2026, 12, 28, 12, 0, 0, 0, time.UTC)
	stack, err := domain.Assemble(domain.Deps{
		Available:      true,
		DBPath:         filepath.Join(dir, "cron.db"),
		LogsDir:        filepath.Join(dir, "logs"),
		AgentAuthorize: auth,
		Now:            func() time.Time { return now },
	})
	if err != nil {
		t.Fatalf("装配定时任务域失败：%v", err)
	}
	cleanup := func() {
		ctx, cancel := context.WithTimeout(context.Background(), 5*time.Second)
		defer cancel()
		if err := stack.Close(ctx); err != nil {
			t.Errorf("关闭定时任务域失败：%v", err)
		}
	}
	return stack.Agent, stack.Router, cleanup
}

func installPlugin(t *testing.T, deps Deps) (*kardia.Context, *tools.Registry) {
	t.Helper()
	root := kardia.NewContext()
	fibers, err := tools.Install(context.Background(), root, tools.Plugin, Plugin(deps, Config{}))
	if err != nil {
		t.Fatalf("装载 cron 工具插件失败：%v", err)
	}
	t.Cleanup(func() {
		for i := len(fibers) - 1; i >= 0; i-- {
			if err := fibers[i].Dispose(context.Background()); err != nil {
				t.Errorf("销毁 cron 工具插件失败：%v", err)
			}
		}
	})
	registry, err := tools.RegistryFrom(root)
	if err != nil {
		t.Fatalf("获取工具注册表失败：%v", err)
	}
	return root, registry
}

func TestMissingFacadeFailsClosed(t *testing.T) {
	for _, tc := range []struct {
		name   string
		facade *domain.AgentFacade
	}{
		{name: "nil facade", facade: nil},
		{name: "unavailable facade", facade: &domain.AgentFacade{}},
	} {
		t.Run(tc.name, func(t *testing.T) {
			root := kardia.NewContext()
			if _, err := tools.Install(context.Background(), root, tools.Plugin, Plugin(Deps{Facade: tc.facade}, Config{})); err == nil {
				t.Fatal("缺少可用 AgentFacade 时装载应失败闭合")
			}
		})
	}
}

func TestDescriptorsAndSchemas(t *testing.T) {
	facade, _, cleanup := newTestCronFacade(t, func(context.Context) error { return nil })
	defer cleanup()
	_, registry := installPlugin(t, Deps{Facade: facade})

	wantRead := []string{"cron_list", "cron_get", "cron_runs_list", "cron_run_logs"}
	wantWrite := []string{"cron_create", "cron_update", "cron_toggle", "cron_delete", "cron_run_now", "cron_run_cancel"}
	wantAll := append(slices.Clone(wantRead), wantWrite...)
	slices.Sort(wantAll)

	schemas := registry.Schemas()
	if len(schemas) != 10 {
		t.Fatalf("期望注册 10 个工具，实际 %d：%v", len(schemas), schemas)
	}
	gotNames := make([]string, 0, len(schemas))
	for _, s := range schemas {
		gotNames = append(gotNames, s.Name)
		version := "2"
		switch s.Name {
		case "cron_run_now":
			version = "4"
		case "cron_run_logs", "cron_list", "cron_get", "cron_create", "cron_update", "cron_toggle", "cron_delete", "cron_run_cancel":
			version = "3"
		}
		if s.Metadata.Domain != "cron" || s.Metadata.Exposure != "agent" || s.Metadata.Version != version || !s.Metadata.Default || s.Metadata.Async {
			t.Fatalf("工具 %s 元数据不符：%+v", s.Name, s.Metadata)
		}
		isRead := slices.Contains(wantRead, s.Name)
		if s.Metadata.ReadOnly != isRead {
			t.Fatalf("工具 %s ReadOnly=%v 期望 %v", s.Name, s.Metadata.ReadOnly, isRead)
		}
		if isRead && s.Metadata.Effect != "read" {
			t.Fatalf("只读工具 %s Effect=%q 期望 read", s.Name, s.Metadata.Effect)
		}
		if !isRead && s.Metadata.Effect == "read" {
			t.Fatalf("写控工具 %s Effect 不能为 read", s.Name)
		}
	}
	slices.Sort(gotNames)
	if !slices.Equal(gotNames, wantAll) {
		t.Fatalf("工具列表不符：got=%v want=%v", gotNames, wantAll)
	}

	// AgentSchemas 无需启动业务服务即可导出同样 10 项。
	staticSchemas := AgentSchemas()
	if len(staticSchemas) != 10 {
		t.Fatalf("AgentSchemas 期望 10 项，实际 %d", len(staticSchemas))
	}
}

func TestUnauthorizedCallRejected(t *testing.T) {
	authErr := errors.New("未授权调用")
	facade, _, cleanup := newTestCronFacade(t, func(context.Context) error { return authErr })
	defer cleanup()
	root, registry := installPlugin(t, Deps{Facade: facade})

	if _, err := registry.Execute(root, "cron_list", tools.Arguments{}); !errors.Is(err, authErr) {
		t.Fatalf("未授权读取应被拒绝，实际：%v", err)
	}
}

func TestAgentWriteToolsFailClosedWithoutExpectedPlan(t *testing.T) {
	facade, _, cleanup := newTestCronFacade(t, func(context.Context) error { return nil })
	defer cleanup()
	root, registry := installPlugin(t, Deps{Facade: facade})

	calls := []struct {
		name string
		args tools.Arguments
	}{
		{"cron_create", tools.Arguments{
			"name":     "test",
			"schedule": "0 * * * *",
			"payload":  map[string]any{"mode": "inline", "runtime": "sh", "content": "echo ok"},
		}},
		{"cron_update", tools.Arguments{
			"id":       "job-1",
			"name":     "test",
			"schedule": "0 * * * *",
			"payload":  map[string]any{"mode": "inline", "runtime": "sh", "content": "echo ok"},
		}},
		{"cron_toggle", tools.Arguments{"id": "job-1", "enabled": false}},
		{"cron_delete", tools.Arguments{"id": "job-1"}},
		{"cron_run_now", tools.Arguments{"id": "job-1"}},
		{"cron_run_cancel", tools.Arguments{"id": "job-1", "runId": "run-1"}},
	}
	for _, tc := range calls {
		t.Run(tc.name, func(t *testing.T) {
			if _, err := registry.Execute(root, tc.name, tc.args); err == nil {
				t.Fatalf("%s 在缺少 ExpectedPlan 时必须拒绝执行", tc.name)
			}
		})
	}
}

func TestAgentUpdateToggleDeleteRejectDriftedPlan(t *testing.T) {
	allowCtx := context.Background()
	facade, _, cleanup := newTestCronFacade(t, func(context.Context) error { return nil })
	defer cleanup()

	var currentPlan *contract.CronPlan
	root, registry := installPlugin(t, Deps{
		Facade:       facade,
		ExpectedPlan: func(context.Context) *contract.CronPlan { return currentPlan },
	})

	createRaw, _ := json.Marshal(map[string]any{
		"name":     "初始任务",
		"schedule": "0 * * * *",
		"payload":  map[string]any{"mode": "inline", "runtime": "sh", "content": "echo v1"},
	})
	createPlan, err := facade.PreparePlan(allowCtx, "cron_create", createRaw)
	if err != nil {
		t.Fatalf("PreparePlan(cron_create) 失败：%v", err)
	}
	currentPlan = createPlan
	createdVal, err := registry.Execute(root, "cron_create", tools.Arguments{
		"name":     "初始任务",
		"schedule": "0 * * * *",
		"payload":  map[string]any{"mode": "inline", "runtime": "sh", "content": "echo v1"},
	})
	if err != nil {
		t.Fatalf("cron_create 失败：%v", err)
	}
	created := createdVal.(domain.AgentJobSummary)

	updateRaw, _ := json.Marshal(map[string]any{
		"id":       created.ID,
		"name":     "审批更新",
		"schedule": "*/15 * * * *",
		"payload":  map[string]any{"mode": "inline", "runtime": "sh", "content": "echo approved"},
	})
	updatePlan, err := facade.PreparePlan(allowCtx, "cron_update", updateRaw)
	if err != nil {
		t.Fatalf("PreparePlan(cron_update) 失败：%v", err)
	}

	// 批准后、派发前底层任务被修改，导致版本漂移。
	if _, err := facade.Toggle(allowCtx, created.ID, false); err != nil {
		t.Fatalf("模拟并发修改失败：%v", err)
	}

	// cron_update 携带旧计划必须被拒绝，且不得覆盖并发修改。
	currentPlan = updatePlan
	if _, err := registry.Execute(root, "cron_update", tools.Arguments{
		"id":       created.ID,
		"name":     "审批更新",
		"schedule": "*/15 * * * *",
		"payload":  map[string]any{"mode": "inline", "runtime": "sh", "content": "echo approved"},
	}); err == nil || !strings.Contains(err.Error(), "审批期间已被修改") {
		t.Fatalf("cron_update 遇到漂移计划应拒绝执行，实际：%v", err)
	}

	// cron_toggle 遇到漂移计划必须被拒绝。
	staleToggle := *updatePlan
	enabled := true
	staleToggle.Action = "cron_toggle"
	staleToggle.Enabled = &enabled
	currentPlan = &staleToggle
	if _, err := registry.Execute(root, "cron_toggle", tools.Arguments{"id": created.ID, "enabled": true}); err == nil || !strings.Contains(err.Error(), "审批期间已被修改") {
		t.Fatalf("cron_toggle 遇到漂移计划应拒绝执行，实际：%v", err)
	}

	// cron_delete 遇到漂移计划必须被拒绝。
	staleDelete := *updatePlan
	staleDelete.Action = "cron_delete"
	currentPlan = &staleDelete
	if _, err := registry.Execute(root, "cron_delete", tools.Arguments{"id": created.ID}); err == nil || !strings.Contains(err.Error(), "审批期间已被修改") {
		t.Fatalf("cron_delete 遇到漂移计划应拒绝执行，实际：%v", err)
	}

	// cron_run_now 遇到漂移计划必须被拒绝，且不得产生执行记录。
	staleRunNow := *updatePlan
	staleRunNow.Action = "cron_run_now"
	currentPlan = &staleRunNow
	if _, err := registry.Execute(root, "cron_run_now", tools.Arguments{"id": created.ID, "requestId": "drift-run-1"}); err == nil || !strings.Contains(err.Error(), "审批期间已被修改") {
		t.Fatalf("cron_run_now 遇到漂移计划应拒绝执行，实际：%v", err)
	} else if biz, ok := tools.AsBusinessError(err); !ok || biz.Code != "cron-approval-drift" {
		t.Fatalf("cron_run_now 漂移错误码不符：%T %v", err, err)
	}
	if runs, err := facade.RunsList(allowCtx, created.ID, 10); err != nil || len(runs.Runs) != 0 {
		t.Fatalf("cron_run_now 漂移被拒后不应产生执行记录：runs=%+v err=%v", runs, err)
	}

	// cron_toggle / cron_delete / cron_run_now 遇到空或纯空白 ExpectedUpdatedAt 必须失败闭合。
	for _, blank := range []string{"", "   "} {
		emptyToggle := *updatePlan
		emptyToggle.Action = "cron_toggle"
		emptyToggle.Enabled = &enabled
		emptyToggle.ExpectedUpdatedAt = blank
		currentPlan = &emptyToggle
		if _, err := registry.Execute(root, "cron_toggle", tools.Arguments{"id": created.ID, "enabled": true}); err == nil || !strings.Contains(err.Error(), "缺少审批计划修订版本") {
			t.Fatalf("cron_toggle 空修订版本(%q)应拒绝执行，实际：%v", blank, err)
		} else if biz, ok := tools.AsBusinessError(err); !ok || biz.Code != "cron-approval-drift" {
			t.Fatalf("cron_toggle 空修订版本错误码不符：%T %v", err, err)
		}

		emptyDelete := *updatePlan
		emptyDelete.Action = "cron_delete"
		emptyDelete.ExpectedUpdatedAt = blank
		currentPlan = &emptyDelete
		if _, err := registry.Execute(root, "cron_delete", tools.Arguments{"id": created.ID}); err == nil || !strings.Contains(err.Error(), "缺少审批计划修订版本") {
			t.Fatalf("cron_delete 空修订版本(%q)应拒绝执行，实际：%v", blank, err)
		} else if biz, ok := tools.AsBusinessError(err); !ok || biz.Code != "cron-approval-drift" {
			t.Fatalf("cron_delete 空修订版本错误码不符：%T %v", err, err)
		}

		emptyRunNow := *updatePlan
		emptyRunNow.Action = "cron_run_now"
		emptyRunNow.ExpectedUpdatedAt = blank
		currentPlan = &emptyRunNow
		if _, err := registry.Execute(root, "cron_run_now", tools.Arguments{"id": created.ID, "requestId": "empty-rev-run"}); err == nil || !strings.Contains(err.Error(), "缺少审批计划修订版本") {
			t.Fatalf("cron_run_now 空修订版本(%q)应拒绝执行，实际：%v", blank, err)
		} else if biz, ok := tools.AsBusinessError(err); !ok || biz.Code != "cron-approval-drift" {
			t.Fatalf("cron_run_now 空修订版本错误码不符：%T %v", err, err)
		}
	}

	// 核实原任务未被覆盖、删除或触发执行，仍为「初始任务」且停用状态。
	detail, err := facade.Get(allowCtx, created.ID)
	if err != nil {
		t.Fatalf("回读任务失败：%v", err)
	}
	if detail.Job.Name != "初始任务" || detail.Job.Enabled {
		t.Fatalf("漂移拦截失败，任务状态被改写：%+v", detail.Job)
	}
	if runs, err := facade.RunsList(allowCtx, created.ID, 10); err != nil || len(runs.Runs) != 0 {
		t.Fatalf("空修订版本被拒后不应产生执行记录：runs=%+v err=%v", runs, err)
	}
}

func TestRunNowRequiresAuthorizedIdentity(t *testing.T) {
	facade, _, cleanup := newTestCronFacade(t, func(context.Context) error { return nil })
	defer cleanup()
	job, err := facade.Create(t.Context(), domain.JobMutationInput{
		Name: "身份核对", Schedule: "0 3 * * *", OverlapPolicy: "allow",
		Payload: contract.CronPayload{Mode: "inline", Runtime: "sh", Content: "echo marker"},
	})
	if err != nil {
		t.Fatal(err)
	}
	args, _ := json.Marshal(tools.Arguments{"id": job.ID})
	plan, err := facade.PreparePlan(t.Context(), "cron_run_now", args)
	if err != nil {
		t.Fatal(err)
	}
	root, registry := installPlugin(t, Deps{Facade: facade, ExpectedPlan: func(context.Context) *contract.CronPlan { return plan }})
	if _, err := registry.Execute(root, "cron_run_now", tools.Arguments{"id": job.ID}); err == nil {
		t.Error("缺省请求标识且无授权操作身份时必须拒绝")
	}
	if runs, err := facade.RunsList(t.Context(), job.ID, 10); err != nil || len(runs.Runs) != 0 {
		t.Fatal("缺少身份时不得启动执行", err)
	}
}

func TestPanelAndAgentReturnTypesMatchRouterContract(t *testing.T) {
	// 使用真实的 single-use ConsumeBackend 票据模拟生产鉴权，确保单次工具调用绝不重复消费票据。
	facade, router, cleanup := newTestCronFacade(t, func(ctx context.Context) error {
		return tools.ConsumeBackend(ctx, tools.DispatchID(ctx))
	})
	defer cleanup()

	var currentPlan *contract.CronPlan
	runtime, err := tools.NewManagedRuntime(context.Background(), Plugin(Deps{
		Facade:       facade,
		ExpectedPlan: func(context.Context) *contract.CronPlan { return currentPlan },
	}, Config{}))
	if err != nil {
		t.Fatalf("构造 managed runtime 失败：%v", err)
	}
	t.Cleanup(func() {
		if err := runtime.Close(context.Background()); err != nil {
			t.Errorf("关闭 managed runtime 失败：%v", err)
		}
	})
	authority := tools.NewAuthority()
	if err := runtime.SetAuthority(authority); err != nil {
		t.Fatalf("绑定 Authority 失败：%v", err)
	}

	var lastOperation string
	seq := 0
	execAs := func(panel bool, toolName string, args tools.Arguments) (any, error) {
		t.Helper()
		seq++
		opID := "op-" + time.Now().Format("150405.000000000") + "-" + string(rune('a'+(seq%26)))
		ctx := context.Background()
		var payload any
		if panel {
			ctx = seam.WithPanelScope(ctx, "panel-session")
			payload = tools.PanelCaller{Username: "admin"}
		}
		lastOperation = opID
		binding, err := tools.NewDispatchBinding("run-1", opID, opID+"-disp", toolName, args, tools.GlobalCatalogID)
		if err != nil {
			return nil, err
		}
		authCtx, err := authority.Authorize(ctx, binding, payload, func(ctx context.Context) error { return ctx.Err() })
		if err != nil {
			return nil, err
		}
		return runtime.Execute(authCtx, toolName, args)
	}

	// 先通过 HTTP Router 创建含敏感 env 的任务，验证 panel cron_get 保留脱敏占位而 agent cron_get 剔除到 SecretEnvKeys。
	createBody := `{"name":"回执契约任务","schedule":"0 * * * *","payload":{"mode":"inline","runtime":"sh","content":"echo ok"},"env":[{"key":"PLAIN","value":"v1","secret":false},{"key":"API_KEY","value":"top-secret","secret":true}]}`
	req := httptest.NewRequest(http.MethodPost, "http://127.0.0.1/jobs", strings.NewReader(createBody))
	req.Header.Set("Content-Type", "application/json")
	req.Header.Set("Origin", "http://127.0.0.1")
	rec := httptest.NewRecorder()
	router.ServeHTTP(rec, req)
	if rec.Code != http.StatusCreated {
		t.Fatalf("创建测试任务失败：code=%d body=%s", rec.Code, rec.Body.String())
	}
	var job contract.ScheduledJob
	if err := json.Unmarshal(rec.Body.Bytes(), &job); err != nil {
		t.Fatalf("解析创建响应失败：%v", err)
	}

	// cron_list
	if got, err := execAs(true, "cron_list", tools.Arguments{}); err != nil {
		t.Fatalf("panel cron_list 失败：%v", err)
	} else if report, ok := got.(contract.ScheduledJobListReport); !ok || len(report.Jobs) != 1 {
		t.Fatalf("panel cron_list 返回类型或内容不符：%T %+v", got, got)
	}
	if got, err := execAs(false, "cron_list", tools.Arguments{}); err != nil {
		t.Fatalf("agent cron_list 失败：%v", err)
	} else if _, ok := got.(domain.AgentListResult); !ok {
		t.Fatalf("agent cron_list 返回类型不符：%T", got)
	}

	// cron_get
	if got, err := execAs(true, "cron_get", tools.Arguments{"id": job.ID}); err != nil {
		t.Fatalf("panel cron_get 失败：%v", err)
	} else if panelJob, ok := got.(contract.ScheduledJob); !ok || len(panelJob.Env) != 2 {
		t.Fatalf("panel cron_get 返回类型或 env 数量不符：%T %+v", got, got)
	} else {
		sawSecret := false
		for _, item := range panelJob.Env {
			if item.Key == "API_KEY" && item.Secret && item.Value == nil && item.HasValue {
				sawSecret = true
			}
		}
		if !sawSecret {
			t.Fatalf("panel cron_get 应保留敏感 env 脱敏占位：%+v", panelJob.Env)
		}
	}
	if got, err := execAs(false, "cron_get", tools.Arguments{"id": job.ID}); err != nil {
		t.Fatalf("agent cron_get 失败：%v", err)
	} else if detail, ok := got.(domain.AgentJobDetail); !ok || len(detail.Job.Env) != 1 || !slices.Equal(detail.SecretEnvKeys, []string{"API_KEY"}) {
		t.Fatalf("agent cron_get 返回类型或脱敏结构不符：%T %+v", got, got)
	}

	// cron_toggle (panel)
	if got, err := execAs(true, "cron_toggle", tools.Arguments{"id": job.ID, "enabled": false}); err != nil {
		t.Fatalf("panel cron_toggle 失败：%v", err)
	} else if toggled, ok := got.(contract.ScheduledJob); !ok || toggled.Enabled {
		t.Fatalf("panel cron_toggle 返回类型或状态不符：%T %+v", got, got)
	}

	// cron_run_now (panel -> trigger="manual" & contract.ScheduledRun)
	panelRunVal, err := execAs(true, "cron_run_now", tools.Arguments{"id": job.ID, "requestId": "panel-req-1"})
	if err != nil {
		t.Fatalf("panel cron_run_now 失败：%v", err)
	}
	panelRun, ok := panelRunVal.(contract.ScheduledRun)
	if !ok || panelRun.Trigger != "manual" || panelRun.ID == "" {
		t.Fatalf("panel cron_run_now 返回类型或 trigger 不符：%T %+v", panelRunVal, panelRunVal)
	}

	waitRunDone := func(runID string) {
		t.Helper()
		deadline := time.Now().Add(5 * time.Second)
		for time.Now().Before(deadline) {
			val, err := execAs(false, "cron_runs_list", tools.Arguments{"id": job.ID, "limit": 10})
			if err == nil {
				if runs, ok := val.(domain.AgentRunsResult); ok {
					for _, run := range runs.Runs {
						if run.ID == runID && run.Status != "running" {
							return
						}
					}
				}
			}
			time.Sleep(10 * time.Millisecond)
		}
		t.Fatalf("等待执行记录 %s 结束超时", runID)
	}

	// 等待本次手动执行结束，避免影响后续 delete。
	waitRunDone(panelRun.ID)

	// cron_runs_list
	if got, err := execAs(true, "cron_runs_list", tools.Arguments{"id": job.ID, "limit": 10}); err != nil {
		t.Fatalf("panel cron_runs_list 失败：%v", err)
	} else if runs, ok := got.([]contract.ScheduledRun); !ok || len(runs) == 0 {
		t.Fatalf("panel cron_runs_list 返回类型或内容不符：%T %+v", got, got)
	}
	if got, err := execAs(false, "cron_runs_list", tools.Arguments{"id": job.ID, "limit": 10}); err != nil {
		t.Fatalf("agent cron_runs_list 失败：%v", err)
	} else if _, ok := got.(domain.AgentRunsResult); !ok {
		t.Fatalf("agent cron_runs_list 返回类型不符：%T", got)
	}

	// cron_run_logs
	if got, err := execAs(true, "cron_run_logs", tools.Arguments{"id": job.ID, "runId": panelRun.ID, "offset": int64(0)}); err != nil {
		t.Fatalf("panel cron_run_logs 失败：%v", err)
	} else if _, ok := got.(contract.CronRunLogsPage); !ok {
		t.Fatalf("panel cron_run_logs 返回类型不符：%T", got)
	}
	if got, err := execAs(false, "cron_run_logs", tools.Arguments{"id": job.ID, "runId": panelRun.ID, "offset": 0}); err != nil {
		t.Fatalf("agent cron_run_logs 失败：%v", err)
	} else if _, ok := got.(domain.AgentRunLogsResult); !ok {
		t.Fatalf("agent cron_run_logs 返回类型不符：%T", got)
	}

	// cron_run_now (agent -> map with runId & status)
	latestVal, err := execAs(false, "cron_get", tools.Arguments{"id": job.ID})
	if err != nil {
		t.Fatalf("回读最新任务修订时间失败：%v", err)
	}
	latestDetail := latestVal.(domain.AgentJobDetail)
	plan := contract.CronPlan{
		Action:            "cron_run_now",
		JobID:             job.ID,
		ExpectedUpdatedAt: latestDetail.Job.UpdatedAt,
		Impact:            "立即运行",
		Digest:            "digest-run-now",
	}
	currentPlan = &plan
	agentRunVal, err := execAs(false, "cron_run_now", tools.Arguments{"id": job.ID, "requestId": "agent-req-1"})
	if err != nil {
		t.Fatalf("agent cron_run_now 失败：%v", err)
	}
	agentRunMap, ok := agentRunVal.(map[string]any)
	agentRunID, _ := agentRunMap["runId"].(string)
	if !ok || agentRunID == "" || agentRunMap["status"] == "" {
		t.Fatalf("agent cron_run_now 返回结构不符：%T %+v", agentRunVal, agentRunVal)
	}

	// 等待 agent 执行结束。
	waitRunDone(agentRunID)
	panelReplay, err := execAs(false, "cron_run_now", tools.Arguments{"id": job.ID, "requestId": "panel-req-1"})
	if err != nil || panelReplay.(map[string]any)["runId"] != panelRun.ID || panelReplay.(map[string]any)["trigger"] != "manual" {
		t.Fatalf("Ely 核实面板请求未返回原执行 %v", err)
	}
	for _, key := range []string{"agent-req-1", ""} {
		args := tools.Arguments{"id": job.ID}
		if key != "" {
			args["requestId"] = key
		}
		val, err := execAs(false, "cron_run_now", args)
		if err != nil {
			t.Fatal(err)
		}
		operation := lastOperation
		id := val.(map[string]any)["runId"].(string)
		if key != "" && id != agentRunID {
			t.Fatal("显式请求未重放")
		}
		waitRunDone(id)
		if key == "" {
			val, err = execAs(false, "cron_run_now", tools.Arguments{"id": job.ID, "requestId": operation})
			if err != nil || val.(map[string]any)["runId"] != id {
				t.Fatalf("缺省标识未绑定到持久操作 %v", err)
			}
		}
	}

	all, err := execAs(true, "cron_runs_list", tools.Arguments{"id": job.ID, "limit": 10})
	if err != nil || len(all.([]contract.ScheduledRun)) != 3 {
		t.Fatalf("面板、Ely 显式与缺省请求应各产生一次执行 %v", err)
	}

	for _, key := range []any{"", " \t", nil, "key\n", strings.Repeat("中", 43)} {
		if _, err := execAs(false, "cron_run_now", tools.Arguments{"id": job.ID, "requestId": key}); err == nil {
			t.Fatal("显式无效标识不得回退至授权操作身份")
		}
	}
	spaced, err := execAs(false, "cron_run_now", tools.Arguments{"id": job.ID, "requestId": " agent-req-1 "})
	if err != nil || spaced.(map[string]any)["runId"] == agentRunID {
		t.Fatal("Ely 应保留首尾空格", err)
	}
	spacedID := spaced.(map[string]any)["runId"].(string)
	waitRunDone(spacedID)
	check, err := execAs(true, "cron_run_now", tools.Arguments{"id": job.ID, "requestId": " agent-req-1 "})
	if err != nil || check.(contract.ScheduledRun).ID != spacedID || check.(contract.ScheduledRun).Trigger != "agent" {
		t.Fatal("面板应按精确标识回放 Ely 执行", err)
	}

	// cron_delete (panel -> map[string]bool{"ok": true})
	if got, err := execAs(true, "cron_delete", tools.Arguments{"id": job.ID}); err != nil {
		t.Fatalf("panel cron_delete 失败：%v", err)
	} else if res, ok := got.(map[string]bool); !ok || !res["ok"] {
		t.Fatalf("panel cron_delete 返回类型或内容不符：%T %+v", got, got)
	}

	// cron_run_cancel (panel -> contract.ScheduledRun)
	sleepBody := `{"name":"取消契约任务","schedule":"0 * * * *","payload":{"mode":"inline","runtime":"sh","content":"sleep 10"}}`
	sleepReq := httptest.NewRequest(http.MethodPost, "http://127.0.0.1/jobs", strings.NewReader(sleepBody))
	sleepReq.Header.Set("Content-Type", "application/json")
	sleepReq.Header.Set("Origin", "http://127.0.0.1")
	sleepRec := httptest.NewRecorder()
	router.ServeHTTP(sleepRec, sleepReq)
	if sleepRec.Code != http.StatusCreated {
		t.Fatalf("创建取消测试任务失败：code=%d body=%s", sleepRec.Code, sleepRec.Body.String())
	}
	var sleepJob contract.ScheduledJob
	if err := json.Unmarshal(sleepRec.Body.Bytes(), &sleepJob); err != nil {
		t.Fatalf("解析取消测试任务失败：%v", err)
	}
	sleepRunVal, err := execAs(true, "cron_run_now", tools.Arguments{"id": sleepJob.ID, "requestId": "cancel-req-1"})
	if err != nil {
		t.Fatalf("触发取消测试任务失败：%v", err)
	}
	sleepRun := sleepRunVal.(contract.ScheduledRun)
	if got, err := execAs(true, "cron_run_cancel", tools.Arguments{"id": sleepJob.ID, "runId": sleepRun.ID}); err != nil {
		t.Fatalf("panel cron_run_cancel 失败：%v", err)
	} else if _, ok := got.(contract.ScheduledRun); !ok {
		t.Fatalf("panel cron_run_cancel 返回类型不符：%T", got)
	}
}

func TestCronPatchDispatch(t *testing.T) {
	ctx := t.Context()
	facade, _, cleanup := newTestCronFacade(t, func(context.Context) error { return nil })
	defer cleanup()
	var plan *contract.CronPlan
	root, registry := installPlugin(t, Deps{Facade: facade, ExpectedPlan: func(context.Context) *contract.CronPlan { return plan }})
	job, err := facade.Create(ctx, domain.JobMutationInput{Name: "示例", Description: "备注", Schedule: "0 0 * * *", WorkingDir: "/tmp", Payload: contract.CronPayload{Mode: "inline", Runtime: "sh", Content: "echo ok"}, Env: []contract.CronEnvInput{{Key: "A", Value: "1"}, {Key: "B", Value: "2"}}})
	if err != nil {
		t.Fatal(err)
	}
	args := tools.Arguments{"id": job.ID, "enabled": false, "workingDir": "", "description": "", "env": []any{map[string]any{"key": "B", "value": ""}}}
	raw, _ := json.Marshal(args)
	plan, err = facade.PreparePlan(ctx, "cron_update", raw)
	if err != nil {
		t.Fatal(err)
	}
	if _, err := registry.Execute(root, "cron_update", args); err != nil {
		t.Fatal(err)
	}
	got, err := facade.Get(ctx, job.ID)
	if err != nil || got.Job.Enabled || got.Job.Description != "" || got.Job.WorkingDir != "" || got.Job.Schedule != job.Schedule || len(got.Job.Env) != 2 {
		t.Fatal(got, err)
	}
	for _, v := range got.Job.Env {
		if v.Value == nil || *v.Value != map[string]string{"A": "1", "B": ""}[v.Key] {
			t.Fatal(v)
		}
	}
	if result, err := registry.Execute(root, "cron_update", args); err == nil || result != nil {
		t.Fatal("旧审批必须拒绝且无结果", result, err)
	}
	if result, err := registry.Execute(root, "cron_get", tools.Arguments{"id": "missing"}); err == nil || result != nil {
		t.Fatal("失败查询不应带结果", result, err)
	}
}
