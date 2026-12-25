package harness

import (
	"context"
	"reflect"
	"sync/atomic"
	"testing"

	"elysian/server/internal/agent/harness/model"
	websitetools "elysian/server/internal/agent/tools/websites"
)

func TestWebsiteOperationsRequireCurrentDefinition(t *testing.T) {
	invoker := &dockerSelectionTools{schemas: websitetools.AgentSchemas()}
	m := &Manager{deps: Deps{Tools: invoker, EnforceFrozenCatalog: true}}
	for _, schema := range invoker.schemas {
		t.Run(schema.Name, func(t *testing.T) {
			op := frozenOperation(schema, "{}")
			if err := m.checkBuiltinCatalog(op); err != nil {
				t.Fatal(err)
			}
			old := schema
			old.Metadata.Version = "1"
			if schema.Metadata.Version == "1" {
				old.Description += "（旧定义）"
			}
			stale := frozenOperation(old, "{}")
			runtimeErrorCode(t, m.checkBuiltinCatalog(stale), catalogChangedCode)
			// 只替换摘要不能把原有审批移交给另一份工具定义。
			stale.Capability.CatalogDigest = op.Capability.CatalogDigest
			runtimeErrorCode(t, m.checkBuiltinCatalog(stale), catalogChangedCode)
			op.Capability.CatalogDigest = ""
			runtimeErrorCode(t, m.checkBuiltinCatalog(op), catalogChangedCode)
		})
	}
	for _, name := range []string{"website_start", "website_stop", "website_deployment_logs", "website_source_analysis"} {
		op := Operation{Capability: Capability{Name: name, Source: "builtin"}}
		runtimeErrorCode(t, m.checkBuiltinCatalog(op), catalogChangedCode)
	}
}

func TestWebsiteNewRunUsesCurrentToolsInSavedChat(t *testing.T) {
	invoker := &dockerSelectionTools{schemas: websitetools.AgentSchemas()}
	var step atomic.Int32
	m, session, _ := agentManager(t, func(_ context.Context, _ model.Profile, r model.Request) (model.Response, error) {
		if r.ToolChoice == "store_working_memory" {
			return memoryReply(r), nil
		}
		switch step.Add(1) {
		case 1:
			return finalReply("已就绪"), nil
		case 2:
			return searchReply("website_deployments_list"), nil
		case 3:
			return toolReply("website_deployments_list"), nil
		default:
			return finalReply("已查询部署任务"), nil
		}
	}, func(d *Deps) { d.Tools, d.EnforceFrozenCatalog = invoker, true })
	ctx := t.Context()
	env, err := m.GetEnvironment(ctx, session.ID)
	if err != nil {
		t.Fatal(err)
	}
	env.Tools = []string{"website_list", "website_source_get", "website_deployment_submit", "website_deployments_list", "website_logs"}
	saved, err := m.PutEnvironment(ctx, session.ID, env.Revision, env)
	if err != nil {
		t.Fatal(err)
	}
	first := submitAgentTest(t, m, session, "website-new", "准备部署")
	if run := runtimeFinished(t, m, first.ID); run.Status != StateSucceeded {
		t.Fatalf("新建失败：%+v", run.Error)
	}
	next, _, err := m.ContinueTask(ctx, first.TaskID, AgentInput{RequestID: "website-continue", Content: "列出所有项目的部署任务"})
	if err != nil {
		t.Fatal(err)
	}
	if run := runtimeFinished(t, m, next.ID); run.Status != StateSucceeded || invoker.count.Load() != 1 {
		t.Fatalf("跨项目查询失败：%+v，调用 %d 次", run.Error, invoker.count.Load())
	}
	for _, run := range []Run{first, next} {
		for _, name := range []string{"website_power", "website_sources_list", "website_deployment_resume", "website_access_logs"} {
			if _, ok := dockerSnapshotTool(*run.Snapshot, name); !ok {
				t.Fatalf("新运行缺少 %s", name)
			}
		}
	}
	if got, err := m.GetEnvironment(ctx, session.ID); err != nil || !reflect.DeepEqual(got, saved) {
		t.Fatalf("会话配置被改写：%+v %v", got, err)
	}
	readOnly := m.withCurrentAgentTools(Environment{Tools: []string{"website_logs"}})
	if !reflect.DeepEqual(readOnly.Tools, []string{"website_logs", "website_access_logs"}) {
		t.Fatalf("只读日志选择不应带入写工具：%v", readOnly.Tools)
	}
}

func TestWebsiteUpgradeRejectsPendingApprovalBeforeDispatch(t *testing.T) {
	invoker := &dockerSelectionTools{schemas: websitetools.AgentSchemas()}
	for i := range invoker.schemas {
		if invoker.schemas[i].Name == "website_access_set" {
			invoker.schemas[i].Description = "审批后切换直连或域名访问；只复用管理员已配置且适用于目标域名的证书，不接受密钥原文"
			invoker.schemas[i].Metadata.Version = "2"
			invoker.schemas[i].Parameters["required"] = []string{"id", "mode", "domain"}
		}
	}
	client := func(_ context.Context, _ model.Profile, request model.Request) (model.Response, error) {
		if request.ToolChoice == "store_working_memory" {
			return memoryReply(request), nil
		}
		if missingOperationTools(request, "website_access_set") {
			return searchReply("website_access_set"), nil
		}
		reply := toolReply("website_access_set")
		reply.ToolCalls[0].Arguments = []byte(`{"id":"site","mode":"direct","domain":""}`)
		return reply, nil
	}
	m, session, _ := agentManager(t, client, func(d *Deps) {
		// 先用旧部署的注册表创建审批，再切到当前版本和审核基线。
		d.Tools, d.Catalog = invoker, &Extensions{MountRoot: "/srv"}
	})
	run, _, err := m.CreateTask(t.Context(), session.ID, AgentInput{
		RequestID: "website-access", Content: "切换直连", AuthorizationMode: AuthorizationOnDemand, PermissionMode: PermissionAsk,
	})
	if err != nil {
		t.Fatal(err)
	}
	approval := waitingApproval(t, m, run.ID)
	m.mu.Lock()
	invoker.schemas = websitetools.AgentSchemas()
	m.deps.EnforceFrozenCatalog = true
	m.mu.Unlock()
	if _, err := m.DecideAccess(t.Context(), approval.ID, accessInput(approval, "once", "website-access-confirm")); err != nil {
		t.Fatal(err)
	}
	got := runtimeFinished(t, m, run.ID)
	if got.EndReason != catalogChangedCode || invoker.count.Load() != 0 {
		t.Fatalf("不匹配的审批必须在派发前拦截：%s，调用 %d 次", got.EndReason, invoker.count.Load())
	}
}
