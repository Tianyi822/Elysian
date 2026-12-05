package harness

import (
	"context"
	"encoding/json"
	"strings"
	"sync/atomic"
	"testing"

	"elysian/server/internal/agent/harness/model"
	hstate "elysian/server/internal/agent/harness/state"
	"elysian/server/internal/agent/harness/toolbridge"
	"elysian/server/internal/agent/kardia"
	"elysian/server/internal/agent/tools"
)

func TestNativeDockerSearchFailureCanDiscoverOtherRegistries(t *testing.T) {
	bridge, _ := dockerCatalogBridge(t)
	var step atomic.Int32
	m, session, _ := agentManager(t, func(_ context.Context, _ model.Profile, request model.Request) (model.Response, error) {
		if request.ToolChoice == "store_working_memory" {
			return memoryReply(request), nil
		}
		switch step.Add(1) {
		case 1:
			return searchReply("docker_image_search"), nil
		case 2:
			reply := toolReply("docker_image_search")
			reply.ToolCalls[0].Arguments = json.RawMessage(`{"term":"mysql"}`)
			return reply, nil
		case 3:
			if !strings.Contains(allRequestText(request), "docker-registry-query-failed") {
				t.Error("搜索失败未返回模型")
			}
			return searchReply("docker_registry_list"), nil
		case 4:
			return toolReply("docker_registry_list"), nil
		default:
			if !strings.Contains(allRequestText(request), "https://dockerproxy.net") {
				t.Error("预设源未返回模型")
			}
			return finalReply("已找到其他镜像源，可直接查询 MySQL 版本"), nil
		}
	}, func(d *Deps) { d.Tools, d.Catalog = bridge, &Extensions{MountRoot: "/srv"} })
	run, _, err := m.CreateTask(context.Background(), session.ID, AgentInput{RequestID: "docker-registry-recovery", Content: "查询 MySQL 镜像", AuthorizationMode: AuthorizationOnDemand})
	if err != nil {
		t.Fatal(err)
	}
	finished := runtimeFinished(t, m, run.ID)
	if finished.Status != StateSucceeded {
		t.Fatalf("搜索失败中断整轮：%+v", finished.Error)
	}
	calls, err := m.Calls(context.Background(), run.ID, "", 50)
	if err != nil || len(calls.Items) != 4 {
		t.Fatalf("%+v %v", calls, err)
	}
	if calls.Items[1].Status != StateFailed || calls.Items[3].Status != StateSucceeded {
		t.Fatal(calls.Items)
	}
	approvals, _ := m.ApprovalsByRun(context.Background(), "", run.ID)
	if len(approvals) != 0 {
		t.Fatal("只读源发现触发了审批")
	}
	_, raw := readRecordLines(t, fixture(m), recordOwner{"session", session.ID})
	if strings.Contains(string(raw), "404 page not found") {
		t.Fatal("原始上游响应进入记录")
	}
}

// 状态由模拟域 Inspector 给出，原生运行内核负责审批、等待、失败回执和下一次派发。
func TestDockerConfirmedFailureResumesAndReauthorizesNextRegistry(t *testing.T) {
	for _, mode := range []PermissionMode{PermissionAsk, PermissionAssist, PermissionFull} {
		t.Run(string(mode), func(t *testing.T) {
			var submitted atomic.Int32
			plugin := &kardia.Plugin{Name: "registry-pull-fixture", Inject: kardia.InjectMap{tools.ServiceName: nil}, Apply: func(c *kardia.Context, _ any) (kardia.Disposable, error) {
				return nil, tools.RegisterAll(c, tools.Descriptor{Name: "docker_image_pull", Description: "拉取镜像", Parameters: tools.Schema{Type: tools.SchemaObject, Required: []string{"id", "requestId"}, Properties: map[string]tools.Schema{"id": {Type: tools.SchemaString}, "requestId": {Type: tools.SchemaString}, "registry": {Type: tools.SchemaString}}}, Metadata: tools.Metadata{Domain: "docker", Action: "pull", Effect: "write", Exposure: "agent", ResourceType: "docker-image", ResourceKeyArgument: "id", Async: true, TaskDomain: "docker-image-pull", TaskRequestArgument: "requestId", Version: "2"}, Handler: func(c *kardia.Context, args tools.Arguments) (any, error) {
					ctx := tools.Lifetime(c)
					if err := tools.ConsumeBackend(ctx, tools.DispatchID(ctx)); err != nil {
						return nil, err
					}
					requestID, _ := tools.StringArg(args, "requestId")
					submitted.Add(1)
					return tools.Submission{Value: map[string]string{"state": "running"}, Task: tools.TaskReference{Domain: "docker-image-pull", ID: requestID, RequestID: requestID}}, nil
				}})
			}}
			bridge, err := toolbridge.NewWithPlugins(nil, plugin)
			if err != nil {
				t.Fatal(err)
			}
			t.Cleanup(func() { _ = bridge.Close(context.Background()) })
			var step atomic.Int32
			m, session, _ := agentManager(t, func(_ context.Context, _ model.Profile, request model.Request) (model.Response, error) {
				if request.ToolChoice == "store_working_memory" {
					return memoryReply(request), nil
				}
				switch step.Add(1) {
				case 1:
					return searchReply("docker_image_pull"), nil
				case 2:
					reply := toolReply("docker_image_pull")
					reply.ToolCalls[0].Arguments = json.RawMessage(`{"id":"mysql:8.4","requestId":"first"}`)
					return reply, nil
				case 3:
					if !strings.Contains(allRequestText(request), "failed") {
						t.Error("失败任务没有返回模型")
					}
					reply := toolReply("docker_image_pull")
					reply.ToolCalls[0].Arguments = json.RawMessage(`{"id":"mysql:8.4","requestId":"second","registry":"https://dockerproxy.net"}`)
					return reply, nil
				default:
					if !strings.Contains(allRequestText(request), "succeeded") {
						t.Error("换源成功没有返回模型")
					}
					return finalReply("换源后拉取成功"), nil
				}
			}, func(d *Deps) {
				d.Tools, d.Catalog = bridge, &Extensions{MountRoot: "/srv"}
				d.InspectTask = func(_ context.Context, ref tools.TaskReference) (tools.TaskStatus, error) {
					state := "succeeded"
					if ref.RequestID == "first" {
						state = "failed"
					}
					return tools.TaskStatus{State: state, Terminal: true, Failed: state == "failed", Value: map[string]string{"state": state}}, nil
				}
			})
			run, _, err := m.CreateTask(context.Background(), session.ID, AgentInput{RequestID: "pull-switch", Content: "拉取 MySQL", AuthorizationMode: AuthorizationOnDemand, PermissionMode: mode})
			if err != nil {
				t.Fatal(err)
			}
			if mode != PermissionFull {
				first := waitingApproval(t, m, run.ID)
				if submitted.Load() != 0 {
					t.Fatal("批准前已经派发")
				}
				if _, err = m.DecideAccess(context.Background(), first.ID, accessInput(first, "once", "first-registry")); err != nil {
					t.Fatal(err)
				}
				second := waitingApproval(t, m, run.ID)
				if first.ID == second.ID || !strings.Contains(second.Operation.ArgumentsJSON, "dockerproxy.net") || submitted.Load() != 1 {
					t.Fatalf("换源未重新确认：%+v", second)
				}
				original := second.Operation
				changed := original
				changed.ArgumentsJSON = strings.ReplaceAll(changed.ArgumentsJSON, "dockerproxy.net", "docker.1ms.run")
				if hstate.AccessDigest(original) == hstate.AccessDigest(changed) {
					t.Fatal("镜像源未绑定授权摘要")
				}
				if _, err = m.DecideAccess(context.Background(), second.ID, accessInput(second, "once", "second-registry")); err != nil {
					t.Fatal(err)
				}
			}
			finished := runtimeFinished(t, m, run.ID)
			if finished.Status != StateSucceeded || submitted.Load() != 2 {
				t.Fatalf("%+v calls=%d", finished.Error, submitted.Load())
			}
			leases, err := m.ResourceLeases(context.Background())
			if err != nil {
				t.Fatal(err)
			}
			for _, lease := range leases {
				if lease.RunID == run.ID && (lease.State == "held" || lease.State == "unknown") {
					t.Fatal("终态仍占租约")
				}
			}
		})
	}
}

func TestDatabaseMissingImageUsesApprovedPullBeforeProvision(t *testing.T) {
	for _, tc := range []struct {
		name      string
		decision  string
		outcome   tools.TaskOutcome
		wantPulls int32
		wantReads int32
		wantDBs   int32
	}{
		{"success", "once", tools.TaskSucceeded, 1, 2, 1},
		{"denied", "denied", "", 0, 1, 0},
		{"unknown", "once", tools.TaskUnknown, 1, 1, 0},
	} {
		t.Run(tc.name, func(t *testing.T) {
			ctx := context.Background()
			pullRequest, provisionRequest := strings.Repeat("a", 64), strings.Repeat("b", 64)
			pullTask := tools.TaskReference{Domain: "docker-image-pull", ID: "pull-task", RequestID: pullRequest}
			provisionTask := tools.TaskReference{Domain: "database-provision", ID: "provision-task", RequestID: provisionRequest}
			var pulls, reads, provisions, step atomic.Int32
			var imageReady atomic.Bool
			plugin := &kardia.Plugin{Name: "database-image-pull-fixture", Inject: kardia.InjectMap{tools.ServiceName: nil}, Apply: func(c *kardia.Context, _ any) (kardia.Disposable, error) {
				text := tools.Schema{Type: tools.SchemaString}
				return nil, tools.RegisterAll(c,
					tools.Descriptor{Name: "database_instances", Description: "发现数据库实例", Parameters: tools.Schema{Type: tools.SchemaObject, Properties: map[string]tools.Schema{"engine": text, "version": text}},
						Metadata: tools.Metadata{Domain: "database", Effect: "read", Exposure: "agent", ReadOnly: true},
						Handler: func(_ *kardia.Context, args tools.Arguments) (any, error) {
							reads.Add(1)
							if args["engine"] != "MySQL" || args["version"] != "8.0" {
								t.Errorf("回读目标版本不符：%v", args)
							}
							plan := map[string]string{"action": "pull-image-first", "reason": "先拉取 mysql:8.0"}
							if imageReady.Load() {
								plan = map[string]string{"action": "create", "reason": "镜像已就绪"}
							}
							return map[string]any{"plan": plan}, nil
						}},
					tools.Descriptor{Name: "docker_image_pull", Description: "提交镜像拉取", Parameters: tools.Schema{Type: tools.SchemaObject, Required: []string{"id", "requestId"}, Properties: map[string]tools.Schema{"id": text, "requestId": text}},
						Metadata: tools.Metadata{Domain: "docker", Action: "pull", Effect: "write", Exposure: "agent", ResourceType: "docker-image", ResourceKeyArgument: "id", Version: "2", Async: true, TaskDomain: pullTask.Domain, TaskRequestArgument: "requestId"},
						Handler: func(c *kardia.Context, args tools.Arguments) (any, error) {
							ctx := tools.Lifetime(c)
							if err := tools.ConsumeBackend(ctx, tools.DispatchID(ctx)); err != nil {
								return nil, err
							}
							pulls.Add(1)
							if args["id"] != "mysql:8.0" || args["requestId"] != pullRequest {
								t.Errorf("拉取目标或请求标识不符：%v", args)
							}
							return tools.Submission{Task: pullTask}, nil
						}},
					tools.Descriptor{Name: "database_provision", Description: "部署数据库", Parameters: tools.Schema{Type: tools.SchemaObject, Required: []string{"database", "requestId"}, Properties: map[string]tools.Schema{"database": text, "requestId": text}},
						Metadata: tools.Metadata{Domain: "database", Action: "provision", Effect: "write", Exposure: "agent", ResourceType: "database", ResourceKeyArgument: "database", Async: true, TaskDomain: provisionTask.Domain, TaskRequestArgument: "requestId"},
						Handler: func(c *kardia.Context, _ tools.Arguments) (any, error) {
							ctx := tools.Lifetime(c)
							if err := tools.ConsumeBackend(ctx, tools.DispatchID(ctx)); err != nil {
								return nil, err
							}
							provisions.Add(1)
							return tools.Submission{Task: provisionTask}, nil
						}})
			}}
			bridge, err := toolbridge.NewWithPlugins(nil, plugin)
			if err != nil {
				t.Fatal(err)
			}
			t.Cleanup(func() { _ = bridge.Close(ctx) })
			m, session, _ := agentManager(t, func(_ context.Context, _ model.Profile, r model.Request) (model.Response, error) {
				if r.ToolChoice == "store_working_memory" {
					return memoryReply(r), nil
				}
				stage := step.Add(1)
				switch stage {
				case 1:
					if !strings.Contains(r.Messages[0].Content, "拉取确认成功后重新调用 database_instances") {
						t.Error("缺少镜像拉取成功后的数据库回读指引")
					}
					return searchReply("database_instances"), nil
				case 2, 5:
					if stage == 5 {
						text := allRequestText(r)
						if tc.decision == "denied" {
							if !strings.Contains(text, "access-denied") {
								t.Error("审批拒绝未返回模型")
							}
							return finalReply("操作者拒绝拉取镜像，数据库尚未部署"), nil
						}
						if !strings.Contains(text, "mysql:8.0 已确认拉取成功") {
							t.Error("确认拉取成功的回执未返回模型")
						}
					}
					reply := toolReply("database_instances")
					reply.ToolCalls[0].Arguments = json.RawMessage(`{"engine":"MySQL","version":"8.0"}`)
					return reply, nil
				case 3:
					if !strings.Contains(allRequestText(r), "先拉取 mysql:8.0") {
						t.Error("缺镜像回执未给出精确拉取目标")
					}
					return searchReply("docker_image_pull"), nil
				case 4:
					reply := toolReply("docker_image_pull")
					reply.ToolCalls[0].Arguments = json.RawMessage(`{"id":"mysql:8.0","requestId":"` + pullRequest + `"}`)
					return reply, nil
				case 6:
					if !strings.Contains(allRequestText(r), "镜像已就绪") {
						t.Error("部署前未取得新的数据库部署决策")
					}
					return searchReply("database_provision"), nil
				case 7:
					reply := toolReply("database_provision")
					reply.ToolCalls[0].Arguments = json.RawMessage(`{"database":"app","requestId":"` + provisionRequest + `"}`)
					return reply, nil
				default:
					return finalReply("数据库已部署"), nil
				}
			}, func(d *Deps) {
				d.LegacyAgentPolicies = false
				d.Tools, d.Catalog = bridge, &Extensions{MountRoot: "/srv"}
				d.InspectTask = func(_ context.Context, ref tools.TaskReference) (tools.TaskStatus, error) {
					if ref == pullTask {
						if tc.outcome == tools.TaskSucceeded {
							imageReady.Store(true)
							return tools.TaskStatus{Outcome: tools.TaskSucceeded, State: "succeeded", Value: "mysql:8.0 已确认拉取成功"}, nil
						}
						return tools.TaskStatus{Outcome: tc.outcome, State: string(tc.outcome)}, nil
					}
					if ref != provisionTask || !imageReady.Load() || reads.Load() != 2 {
						t.Errorf("未回读确认镜像就绪就提交部署，或任务身份不符：%+v", ref)
					}
					return tools.TaskStatus{Outcome: tools.TaskSucceeded, State: "succeeded"}, nil
				}
			})
			run, _, err := m.CreateTask(ctx, session.ID, AgentInput{RequestID: "missing-image", Content: "部署 MySQL 8.0，small 档，仅容器网络，库名 app", AuthorizationMode: AuthorizationOnDemand})
			if err != nil {
				t.Fatal(err)
			}
			pullApproval := waitingApproval(t, m, run.ID)
			if pullApproval.Operation.Capability.Name != "docker_image_pull" || !strings.Contains(pullApproval.Operation.ArgumentsJSON, `"id":"mysql:8.0"`) || pulls.Load() != 0 {
				t.Fatalf("待审批的拉取身份不符或审批前已派发：%+v", pullApproval.Operation)
			}
			if _, err := m.DecideAccess(ctx, pullApproval.ID, accessInput(pullApproval, tc.decision, "pull-decision")); err != nil {
				t.Fatal(err)
			}
			switch tc.outcome {
			case tools.TaskSucceeded:
				dbApproval := waitingApproval(t, m, run.ID)
				if dbApproval.Operation.Capability.Name != "database_provision" || reads.Load() != 2 || provisions.Load() != 0 {
					t.Fatalf("数据库部署审批顺序错误：%+v", dbApproval.Operation)
				}
				if _, err := m.DecideAccess(ctx, dbApproval.ID, accessInput(dbApproval, "once", "provision-decision")); err != nil {
					t.Fatal(err)
				}
				if done := runtimeFinished(t, m, run.ID); done.Status != StateSucceeded {
					t.Fatalf("拉取后部署未完成：%+v", done.Error)
				}
			case tools.TaskUnknown:
				runtimeEventually(t, func() bool {
					current, err := m.Get(ctx, run.ID)
					return err == nil && current.Status == StateWaitingRecovery
				})
				if _, err := m.Cancel(ctx, run.ID); err != nil {
					t.Fatal(err)
				}
			default:
				runtimeFinished(t, m, run.ID)
			}
			if pulls.Load() != tc.wantPulls || reads.Load() != tc.wantReads || provisions.Load() != tc.wantDBs {
				t.Fatalf("执行次数不符：拉取 %d，数据库发现 %d，部署 %d", pulls.Load(), reads.Load(), provisions.Load())
			}
		})
	}
}
