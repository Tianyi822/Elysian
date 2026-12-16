package harness

import (
	"context"
	"encoding/json"
	"errors"
	"reflect"
	"strings"
	"sync/atomic"
	"testing"

	"elysian/server/internal/agent/harness/model"
	"elysian/server/internal/agent/harness/sessionstore"
	hstate "elysian/server/internal/agent/harness/state"
	"elysian/server/internal/agent/harness/toolbridge"
	"elysian/server/internal/agent/harness/worker"
	"elysian/server/internal/agent/kardia"
	"elysian/server/internal/agent/tools"
	databasetools "elysian/server/internal/agent/tools/database"
)

func databaseBusinessBridge(t *testing.T) *toolbridge.Bridge {
	t.Helper()
	views := &dockerCatalogViews{}
	bridge, err := toolbridge.NewWithPlugins(views, databasetools.Plugin(databasetools.Deps{}, databasetools.Config{}))
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { _ = bridge.Close(context.Background()) })
	return bridge
}

// frozenDatabaseSpawn 还原升级前已接受的数据库目录，再运行真实原处理器。
// 新运行目录的退役由 database_catalog_test 单独核验，兼容测试不为生产增加逃生开关。
func frozenDatabaseSpawn(context.Context) (worker.Process, error) {
	return &agentTestProcess{runAgent: func(ctx context.Context, _ string, broker worker.AgentBroker) error {
		a := broker.(*agentExecution)
		m := a.manager
		m.mu.Lock()
		snapshot := *a.run.Snapshot
		snapshot.Tools = append([]Capability(nil), snapshot.Tools...)
		seen := map[string]bool{}
		for _, capability := range snapshot.Tools {
			seen[capability.Name] = true
		}
		for _, schema := range m.deps.Tools.Schemas() {
			if !retiredDatabaseTool(schema.Name) || seen[schema.Name] {
				continue
			}
			parameters, _ := json.Marshal(schema.Parameters)
			snapshot.Tools = append(snapshot.Tools, Capability{Name: schema.Name, Description: schema.Description, Parameters: parameters, Source: "builtin", ReadOnly: schema.Metadata.ReadOnly, Metadata: schema.Metadata, CatalogDigest: hstate.DigestJSON(schema)})
		}
		err := configureLoadingBudget(&snapshot, a.run, "")
		if err == nil {
			_, err = fixture(m).change(ctx, a.run.ID, "restore-legacy-fixture", func(tx sessionstore.Tx, r *Run) error {
				r.Snapshot = &snapshot
				a.run.Snapshot = &snapshot
				return saveRun(ctx, tx, r)
			})
		}
		m.mu.Unlock()
		if err != nil {
			return err
		}
		return (&agentTestProcess{}).RunAgent(ctx, a.run.ID, broker)
	}}, nil
}

func TestNativeDatabaseBusinessErrorContinuesSameBatchAndPersists(t *testing.T) {
	bridge := databaseBusinessBridge(t)
	var step atomic.Int32
	m, session, _ := agentManager(t, func(_ context.Context, _ model.Profile, request model.Request) (model.Response, error) {
		if request.ToolChoice == "store_working_memory" {
			return memoryReply(request), nil
		}
		switch step.Add(1) {
		case 1:
			return searchReply("database_discover"), nil
		case 2:
			reply := toolReply("database_discover", toolSearchName)
			reply.ToolCalls[0].Arguments = json.RawMessage(`{"engine":"MySQL","versionTag":"latest"}`)
			reply.ToolCalls[1].Arguments = json.RawMessage(`{"query":"docker_images_list"}`)
			return reply, nil
		case 3:
			text := allRequestText(request)
			if !strings.Contains(text, "database-retired") || !strings.Contains(text, "数据库独立工具已退役") || !strings.Contains(text, "docker_images_list") {
				t.Errorf("退役错误和同批搜索未返回模型：%s", text)
			}
			return toolReply("docker_images_list"), nil
		default:
			if !strings.Contains(allRequestText(request), "local-nginx") {
				t.Error("纠正后的本地镜像查询未完成")
			}
			return finalReply("已检查本地镜像，数据库独立工具已退役，数据库容器请使用 Docker 工具管理"), nil
		}
	}, func(d *Deps) { d.Tools, d.Catalog, d.Spawn = bridge, &Extensions{}, frozenDatabaseSpawn })
	run, _, err := m.CreateTask(context.Background(), session.ID, AgentInput{RequestID: "native-database-business", Content: "检查数据库镜像", ExtensionMode: "enabled", AuthorizationMode: AuthorizationOnDemand})
	if err != nil {
		t.Fatal(err)
	}
	finished := runtimeFinished(t, m, run.ID)
	if finished.Status != StateSucceeded {
		t.Fatalf("业务错误中断了整轮：%s %+v", finished.Status, finished.Error)
	}
	calls, err := m.Calls(context.Background(), run.ID, "", 50)
	if err != nil || len(calls.Items) != 4 {
		t.Fatalf("调用记录不完整：%+v %v", calls, err)
	}
	if calls.Items[1].Tool != "database_discover" || calls.Items[1].Status != StateFailed || calls.Items[1].Error == nil || calls.Items[1].Error.Code != "database-retired" || calls.Items[2].Tool != toolSearchName || calls.Items[2].Status != StateSucceeded || calls.Items[3].Status != StateSucceeded {
		t.Fatalf("同批续接记录不符：%+v", calls.Items)
	}
	lines, raw := readRecordLines(t, fixture(m), recordOwner{"session", session.ID})
	var copied *Call
	for _, line := range lines {
		if line.Type == "calls" && line.Key == calls.Items[1].ID {
			var call Call
			if json.Unmarshal(line.Document, &call) == nil {
				copied = &call
			}
		}
	}
	if copied == nil || !reflect.DeepEqual(*copied, calls.Items[1]) || strings.Contains(string(raw), "不应请求真实引擎") {
		t.Fatalf("SQLite 与 JSONL 业务错误不一致或泄露内部信息：%+v", copied)
	}
	var responseID string
	for _, line := range lines {
		if line.Type != "runs" {
			continue
		}
		var stored Run
		if json.Unmarshal(line.Document, &stored) == nil && stored.Resume != nil && stored.Resume.ResponseID == calls.Items[1].ModelRequestID && stored.Resume.CallIndex == 2 {
			responseID = stored.Resume.ResponseID
		}
	}
	if responseID == "" {
		t.Fatal("同批工具完成后的恢复游标未持久化")
	}
}

func TestNativeBusinessErrorsDoNotHideExecutionFailures(t *testing.T) {
	business := &tools.BusinessError{Code: "controlled-error", Message: "固定公开错误"}
	for _, failure := range []error{errors.New("SECRET_INTERNAL"), context.Canceled, context.DeadlineExceeded,
		errors.Join(business, errors.New("清理失败")), errors.Join(business, &tools.DeniedError{Name: "docker_images_list", Reason: "拒绝"})} {
		t.Run(failure.Error(), func(t *testing.T) {
			plugin := &kardia.Plugin{Name: "native-error-test", Inject: kardia.InjectMap{tools.ServiceName: nil}, Apply: func(c *kardia.Context, _ any) (kardia.Disposable, error) {
				return nil, tools.RegisterAll(c, tools.Descriptor{Name: "docker_images_list", Description: "读取镜像", Parameters: tools.Schema{Type: tools.SchemaObject},
					Metadata: tools.Metadata{Domain: "docker", Backend: "domain", Action: "list", Exposure: "agent", Effect: "read", ReadOnly: true, Default: true},
					Handler: func(c *kardia.Context, _ tools.Arguments) (any, error) {
						if err := tools.ConsumeBackend(tools.Lifetime(c), tools.DispatchID(tools.Lifetime(c))); err != nil {
							return nil, err
						}
						return nil, failure
					}})
			}}
			bridge, err := toolbridge.NewWithPlugins(nil, plugin)
			if err != nil {
				t.Fatal(err)
			}
			t.Cleanup(func() { _ = bridge.Close(context.Background()) })
			var requests atomic.Int32
			m, session, _ := agentManager(t, func(_ context.Context, _ model.Profile, request model.Request) (model.Response, error) {
				if request.ToolChoice == "store_working_memory" {
					return memoryReply(request), nil
				}
				if request.ToolChoice == "none" {
					return finalReply("工具执行失败，未取得结果。"), nil
				}
				requests.Add(1)
				return toolReply("docker_images_list"), nil
			}, func(d *Deps) { d.Tools = bridge })
			run := submitAgentTest(t, m, session, "native-fatal", "读取镜像")
			finished := runtimeFinished(t, m, run.ID)
			if finished.Status != StateFailed || requests.Load() != 1 {
				t.Fatalf("非业务错误仍继续执行：%s requests=%d", finished.Status, requests.Load())
			}
		})
	}
}

func TestUntypedToolFailureUsesModelReplyInsteadOfGenericRuntimeText(t *testing.T) {
	plugin := &kardia.Plugin{Name: "native-summary-test", Inject: kardia.InjectMap{tools.ServiceName: nil}, Apply: func(c *kardia.Context, _ any) (kardia.Disposable, error) {
		return nil, tools.RegisterAll(c, tools.Descriptor{Name: "docker_images_list", Description: "读取镜像", Parameters: tools.Schema{Type: tools.SchemaObject},
			Metadata: tools.Metadata{Domain: "docker", Backend: "domain", Action: "list", Exposure: "agent", Effect: "read", ReadOnly: true, Default: true},
			Handler: func(c *kardia.Context, _ tools.Arguments) (any, error) {
				if err := tools.ConsumeBackend(tools.Lifetime(c), tools.DispatchID(tools.Lifetime(c))); err != nil {
					return nil, err
				}
				return nil, errors.New("SECRET_INTERNAL")
			}})
	}}
	bridge, err := toolbridge.NewWithPlugins(nil, plugin)
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { _ = bridge.Close(context.Background()) })
	var summaries atomic.Int32
	m, session, _ := agentManager(t, func(_ context.Context, _ model.Profile, request model.Request) (model.Response, error) {
		if request.ToolChoice == "none" {
			summaries.Add(1)
			if len(request.Tools) != 0 {
				t.Error("失败总结不应携带工具")
			}
			return finalReply("读取镜像时发生内部错误，未能取得结果。"), nil
		}
		return toolReply("docker_images_list"), nil
	}, func(d *Deps) { d.Tools = bridge })
	run := submitAgentTest(t, m, session, "native-summary", "读取镜像")
	finished := runtimeFinished(t, m, run.ID)
	if finished.Status != StateFailed || summaries.Load() != 1 {
		t.Fatalf("失败总结未按一次请求生成：status=%s summaries=%d", finished.Status, summaries.Load())
	}
	page, err := m.Messages(context.Background(), session.ID, "", 10)
	if err != nil || len(page.Items) != 2 || page.Items[1].Origin != "" || page.Items[1].Content != "读取镜像时发生内部错误，未能取得结果。" {
		t.Fatalf("公开回复仍是固定占位：%+v %v", page, err)
	}
	output, err := m.ChatSnapshot(context.Background(), run.ID)
	if err != nil || output.Timeline.TerminalResult == nil || output.Timeline.TerminalResult.Origin != "model" || output.Timeline.TerminalResult.Content != page.Items[1].Content {
		t.Fatalf("时间线终态结果与模型答复不一致：%+v %v", output, err)
	}
	if strings.Contains(page.Items[1].Content, "工具执行失败，后续步骤已停止") || strings.Contains(page.Items[1].Content, "SECRET_INTERNAL") {
		t.Fatal("固定占位或内部诊断泄露到公开回复")
	}
}

func TestOnlyTrustedAsyncSubmissionCanAttestNotDispatched(t *testing.T) {
	for _, tc := range []struct {
		name, source                                string
		async, readOnly, submission, attested, want bool
	}{
		{"可信预检", "builtin", true, false, true, true, true},
		{"普通异步错误", "builtin", true, false, true, false, false},
		{"轮询不是提交", "builtin", true, true, false, true, false},
		{"同步写预检拒绝", "builtin", false, false, false, true, true},
		{"同步写执行失败", "builtin", false, false, false, false, false},
		{"外部工具声明", "mcp-tool", true, false, true, true, false},
	} {
		t.Run(tc.name, func(t *testing.T) {
			capability := Capability{Source: tc.source, ReadOnly: tc.readOnly, Metadata: tools.Metadata{Async: tc.async}}
			if tc.submission {
				capability.Metadata.TaskRequestArgument = "requestId"
			}
			business := &tools.BusinessError{Code: "test", Message: "拒绝", NotDispatched: tc.attested}
			if recoverableBusinessError(capability, business) != tc.want {
				t.Fatal("错误的预检恢复判断")
			}
			if _, ok := tools.AsBusinessError(errors.Join(business, errors.New("清理失败"))); ok {
				t.Fatal("清理失败被预检声明掩盖")
			}
		})
	}
}

// syncWriteBridge 注册固定返回 failure 的同步写工具，模拟 lifecycle 工具
// 经 lifecycleBusinessError 包装后的两条通路。
func syncWriteBridge(t *testing.T, failure error) *toolbridge.Bridge {
	t.Helper()
	plugin := &kardia.Plugin{Name: "sync-write-test", Inject: kardia.InjectMap{tools.ServiceName: nil}, Apply: func(c *kardia.Context, _ any) (kardia.Disposable, error) {
		return nil, tools.RegisterAll(c, tools.Descriptor{Name: "database_container_remove", Description: "审批后删除指定受管数据库容器，要求精确登记版本", Parameters: tools.Schema{Type: tools.SchemaObject, Properties: map[string]tools.Schema{
			"id":       {Type: tools.SchemaString},
			"expected": {Type: tools.SchemaString},
		}, Required: []string{"id", "expected"}},
			Metadata: tools.Metadata{Domain: "database", Backend: "domain", Action: "remove-container", Exposure: "agent", Effect: "write", ReadOnly: false, Default: true, ResourceType: "database", ResourceKeyArgument: "id", Version: "1"},
			Handler: func(c *kardia.Context, _ tools.Arguments) (any, error) {
				if err := tools.ConsumeBackend(tools.Lifetime(c), tools.DispatchID(tools.Lifetime(c))); err != nil {
					return nil, err
				}
				return nil, failure
			}})
	}}
	bridge, err := toolbridge.NewWithPlugins(nil, plugin)
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { _ = bridge.Close(context.Background()) })
	return bridge
}

func TestSyncWritePrecheckRejectionContinuesRunWithPreciseReason(t *testing.T) {
	bridge := syncWriteBridge(t, &tools.BusinessError{Code: "database-lifecycle-rejected", Message: "数据库登记版本已变化，请重新读取并审批", NotDispatched: true})
	var step atomic.Int32
	m, session, _ := agentManager(t, func(_ context.Context, _ model.Profile, request model.Request) (model.Response, error) {
		if request.ToolChoice == "store_working_memory" {
			return memoryReply(request), nil
		}
		switch step.Add(1) {
		case 1:
			reply := toolReply("database_container_remove")
			reply.ToolCalls[0].Arguments = json.RawMessage(`{"id":"db-1","expected":"stale"}`)
			return reply, nil
		default:
			text := allRequestText(request)
			if !strings.Contains(text, "数据库登记版本已变化，请重新读取并审批") {
				t.Errorf("预检拒绝的精确文案未返回模型：%s", text)
			}
			return finalReply("已提示重新读取登记版本"), nil
		}
	}, func(d *Deps) {
		d.Tools, d.Catalog, d.Spawn = bridge, &Extensions{MountRoot: "/srv"}, frozenDatabaseSpawn
	})
	run, _, err := m.CreateTask(context.Background(), session.ID, AgentInput{RequestID: "sync-precheck", Content: "删除数据库容器", AuthorizationMode: AuthorizationOnDemand, PermissionMode: PermissionFull})
	if err != nil {
		t.Fatal(err)
	}
	finished := runtimeFinished(t, m, run.ID)
	if finished.Status != StateSucceeded {
		t.Fatalf("预检拒绝应继续运行：%s %+v", finished.Status, finished.Error)
	}
	calls, err := m.Calls(context.Background(), run.ID, "", 50)
	if err != nil || len(calls.Items) != 1 {
		t.Fatalf("调用记录不完整：%+v %v", calls, err)
	}
	call := calls.Items[0]
	if call.Tool != "database_container_remove" || call.Status != StateFailed || call.Error == nil ||
		call.Error.Code != "database-lifecycle-rejected" || call.Error.Message != "数据库登记版本已变化，请重新读取并审批" {
		t.Fatalf("预检拒绝应保留精确码与文案：%+v", call)
	}
	lines, _ := readRecordLines(t, fixture(m), recordOwner{"session", session.ID})
	var copied *Call
	for _, line := range lines {
		if line.Type == "calls" && line.Key == call.ID {
			var persisted Call
			if json.Unmarshal(line.Document, &persisted) == nil {
				copied = &persisted
			}
		}
	}
	if copied == nil || copied.Error == nil || copied.Error.Code != "database-lifecycle-rejected" {
		t.Fatalf("JSONL 副本缺失精确业务原因：%+v", copied)
	}
}

func TestSyncWriteExecutionFailureStopsRunWithPreciseReason(t *testing.T) {
	bridge := syncWriteBridge(t, &tools.BusinessError{Code: "database-lifecycle-failed", Message: "数据库持久卷身份核对失败"})
	m, session, _ := agentManager(t, func(_ context.Context, _ model.Profile, request model.Request) (model.Response, error) {
		if request.ToolChoice == "store_working_memory" {
			return memoryReply(request), nil
		}
		reply := toolReply("database_container_remove")
		reply.ToolCalls[0].Arguments = json.RawMessage(`{"id":"db-1","expected":"current"}`)
		return reply, nil
	}, func(d *Deps) {
		d.Tools, d.Catalog, d.Spawn = bridge, &Extensions{MountRoot: "/srv"}, frozenDatabaseSpawn
	})
	run, _, err := m.CreateTask(context.Background(), session.ID, AgentInput{RequestID: "sync-execfail", Content: "删除数据库容器", AuthorizationMode: AuthorizationOnDemand, PermissionMode: PermissionFull})
	if err != nil {
		t.Fatal(err)
	}
	finished := runtimeFinished(t, m, run.ID)
	if finished.Status != StateFailed {
		t.Fatalf("执行中失败应终止运行：%s %+v", finished.Status, finished.Error)
	}
	if finished.EndReason != "database-lifecycle-failed" || finished.Error == nil || finished.Error.Message != "数据库持久卷身份核对失败" {
		t.Fatalf("运行终态应保留精确原因：%s %+v", finished.EndReason, finished.Error)
	}
	calls, err := m.Calls(context.Background(), run.ID, "", 50)
	if err != nil || len(calls.Items) != 1 {
		t.Fatalf("调用记录不完整：%+v %v", calls, err)
	}
	call := calls.Items[0]
	if call.Status != StateFailed || call.Error == nil || call.Error.Code != "database-lifecycle-failed" || call.Error.Message != "数据库持久卷身份核对失败" {
		t.Fatalf("工具卡片应保留精确码与文案：%+v", call)
	}
}
