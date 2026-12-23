package harness

import (
	"context"
	"encoding/json"
	"errors"
	"net/http"
	"os"
	"slices"
	"strings"
	"sync/atomic"
	"testing"
	"time"

	"elysian/server/internal/agent/harness/model"
	"elysian/server/internal/agent/harness/toolbridge"
	"elysian/server/internal/agent/harness/worker"
	"elysian/server/internal/agent/hostexec"
	"elysian/server/internal/agent/tools"
	toolhost "elysian/server/internal/agent/tools/hostexec"
	"elysian/server/internal/shared/randomid"
)

func TestUnavailableTerminalLeavesPanelToolsUsable(t *testing.T) {
	env := Environment{Tools: []string{"platform_sample", "host_exec", "host_process_output", "host_process_cancel"}, TrustedReadOnly: []string{"host_process_output"}}
	agent := &dockerSelectionTools{schemas: []tools.PublicSchema{{Name: "platform_sample", Metadata: tools.Metadata{Exposure: "agent", Domain: "platform"}}}}
	m := &Manager{deps: Deps{Tools: agent}}
	current := m.withCurrentAgentTools(env)
	if !slices.Equal(current.Tools, []string{"platform_sample"}) || len(current.TrustedReadOnly) != 0 {
		t.Fatal(current)
	}
	for _, name := range []string{"host_exec", "host_process_output", "host_process_cancel", "host_unregistered"} {
		agent.schemas = append(agent.schemas, tools.PublicSchema{Name: name, Metadata: tools.Metadata{Exposure: "agent", Domain: "host"}})
	}
	if restored := m.withCurrentAgentTools(current); !slices.Equal(restored.Tools, env.Tools) || len(restored.TrustedReadOnly) != 0 {
		t.Fatal(restored)
	}
}

// 在测试容器内不准备宿主机账号，直接验证实际注册表、
// 计划与派发门禁。
type testHostExecutor struct{ hostexec.Service }

func (*testHostExecutor) Execute(ctx context.Context, raw []byte, d hostexec.Dispatch) (any, error) {
	p, err := d.Resolve(ctx, raw)
	if err != nil {
		return nil, err
	}
	if err = d.Consume(); err != nil {
		return nil, err
	}
	if p.ReadOnly && p.Command == "ls /boot/grub" && p.User == hostexec.Account && d.Human == nil {
		return map[string]string{"status": "completed", "output": "grub.cfg\nfonts\n"}, nil
	}
	if p.Action != "replace" || p.Identity != "new" {
		return nil, errors.New("unexpected test plan")
	}
	return map[string]string{"status": "completed"}, os.WriteFile(p.Target, []byte(p.After), 0600)
}

func TestHostListCorrectsRejectedPlanWithoutApproval(t *testing.T) {
	bridge, err := toolbridge.NewWithPlugins(nil, toolhost.Plugin(&testHostExecutor{}, func(ctx context.Context) (*hostexec.Plan, *hostexec.Approval) {
		op := tools.Payload(ctx).(Operation)
		return op.HostPlan, op.Human
	}))
	if err != nil {
		t.Fatal(err)
	}
	defer bridge.Close(t.Context())
	var proposals atomic.Int32
	m, session, _ := agentManager(t, func(_ context.Context, _ model.Profile, request model.Request) (model.Response, error) {
		if request.ToolChoice == "store_working_memory" {
			return memoryReply(request), nil
		}
		if missingOperationTools(request, "host_exec") {
			return searchReply("host_exec"), nil
		}
		command := "ls -R /boot/grub"
		switch proposals.Add(1) {
		case 1:
		case 2:
			if !strings.Contains(allRequestText(request), "not-started") || !strings.Contains(allRequestText(request), "host-plan") {
				t.Error("missing preflight receipt")
			}
			command = "ls /boot/grub"
		default:
			if !strings.Contains(allRequestText(request), "grub.cfg") {
				t.Error("missing directory listing")
			}
			return finalReply("目录下有 grub.cfg 和 fonts。"), nil
		}
		args, _ := json.Marshal(map[string]string{"command": command})
		return model.Response{FinishReason: "tool_calls", ToolCalls: []model.ToolCall{{ID: "ls", Name: "host_exec", Arguments: args}}}, nil
	}, func(d *Deps) {
		continuousDeps(d)
		d.Tools, d.Catalog = bridge, &Extensions{}
	})
	run := agentHTTPJSON[Run](t, m.Router(), "POST", "/sessions/"+session.ID+"/tasks", AgentInput{RequestID: "host-list", Content: "看看 /boot/grub 下有什么", AuthorizationMode: "on-demand", ExtensionMode: "enabled"}, http.StatusAccepted)
	done := runtimeFinished(t, m, run.ID)
	if done.Status != StateSucceeded || proposals.Load() != 3 {
		t.Fatalf("status=%s err=%+v proposals=%d", done.Status, done.Error, proposals.Load())
	}
	page, err := m.Messages(t.Context(), session.ID, "", 10)
	if err != nil || len(page.Items) != 2 || page.Items[1].Content != "目录下有 grub.cfg 和 fonts。" {
		t.Fatalf("unexpected reply %+v %v", page, err)
	}
}

type scriptFailHostExecutor struct {
	hostexec.Service
	truncated bool
}

func (s *scriptFailHostExecutor) Execute(ctx context.Context, raw []byte, d hostexec.Dispatch) (any, error) {
	p, err := d.Resolve(ctx, raw)
	if err != nil {
		return nil, err
	}
	if err = d.Consume(); err != nil {
		return nil, err
	}
	if p.Action != "script" {
		return nil, errors.New("unexpected test plan")
	}
	return map[string]any{"status": "failed", "exitCode": 1, "stderr": "PermissionError: [Errno 13] Permission denied: '/boot/grub'", "truncated": s.truncated}, errors.New("exit status 1")
}

func TestHostScriptFailureIsReturnedToModelWithoutStoppingRun(t *testing.T) {
	for _, truncated := range []bool{false, true} {
		t.Run(map[bool]string{false: "complete", true: "truncated"}[truncated], func(t *testing.T) {
			if _, err := os.Stat("/usr/bin/python3"); err != nil {
				t.Skip(err)
			}
			bridge, err := toolbridge.NewWithPlugins(nil, toolhost.Plugin(&scriptFailHostExecutor{truncated: truncated}, func(ctx context.Context) (*hostexec.Plan, *hostexec.Approval) {
				op := tools.Payload(ctx).(Operation)
				return op.HostPlan, op.Human
			}))
			if err != nil {
				t.Fatal(err)
			}
			defer bridge.Close(t.Context())
			var proposals atomic.Int32
			m, session, _ := agentManager(t, func(_ context.Context, _ model.Profile, request model.Request) (model.Response, error) {
				if missingOperationTools(request, "host_exec") {
					return searchReply("host_exec"), nil
				}
				if proposals.Add(1) == 1 {
					args, _ := json.Marshal(map[string]any{"script": "import os\nprint(os.listdir('/boot/grub'))", "interpreter": "python"})
					return model.Response{FinishReason: "tool_calls", ToolCalls: []model.ToolCall{{ID: "script", Name: "host_exec", Arguments: args}}}, nil
				}
				text := allRequestText(request)
				if !strings.Contains(text, "host-script-failed") || !strings.Contains(text, "Permission denied") || truncated && !strings.Contains(text, `"truncated":true`) {
					t.Errorf("模型未收到脚本失败与错误输出：%s", text)
				}
				return finalReply("脚本无法读取该目录，未产生业务变更。"), nil
			}, func(d *Deps) {
				continuousDeps(d)
				d.Tools, d.Catalog = bridge, &Extensions{}
				d.Approver = func(context.Context) *hostexec.Approval {
					return &hostexec.Approval{User: "admin", Session: "session", Epoch: "epoch"}
				}
				d.ApprovalActive = func(a hostexec.Approval) bool { return a.Session == "session" && a.Epoch == "epoch" }
			})
			run := agentHTTPJSON[Run](t, m.Router(), "POST", "/sessions/"+session.ID+"/tasks", AgentInput{RequestID: "host-script-fail", Content: "看看 /boot/grub 下有什么", AuthorizationMode: "on-demand", ExtensionMode: "enabled", PermissionMode: PermissionAsk}, http.StatusAccepted)
			approval := waitingApproval(t, m, run.ID)
			if approval.Operation.HostPlan == nil || approval.Operation.HostPlan.Action != "script" {
				t.Fatalf("未生成脚本审批：%+v", approval.Operation.HostPlan)
			}
			if _, err := m.Decide(t.Context(), approval.ID, "approved"); err != nil {
				t.Fatal(err)
			}
			done := runtimeFinished(t, m, run.ID)
			if done.Status != StateSucceeded || proposals.Load() != 2 {
				t.Fatalf("脚本失败中断了运行：status=%s err=%+v proposals=%d", done.Status, done.Error, proposals.Load())
			}
			calls, err := m.Calls(t.Context(), run.ID, "", 50)
			if err != nil {
				t.Fatal(err)
			}
			var hostCall *Call
			for i := range calls.Items {
				if calls.Items[i].Tool == "host_exec" {
					hostCall = &calls.Items[i]
				}
			}
			if hostCall == nil || hostCall.Truncated != truncated || hostCall.Status != StateFailed || hostCall.Error == nil || hostCall.Error.Code != "host-script-failed" ||
				hostCall.Error.Evidence == nil || hostCall.Error.Evidence.Changes != "none" || !strings.Contains(string(hostCall.Result), "Permission denied") {
				t.Fatalf("脚本失败回执不完整：%+v", hostCall)
			}
			snapshot, err := m.ChatSnapshot(t.Context(), run.ID)
			if err != nil {
				t.Fatal(err)
			}
			matched := 0
			for _, entry := range snapshot.Timeline.Entries {
				if entry.Kind == "tool" && entry.CallID == hostCall.ID {
					matched++
					if entry.Truncated != truncated {
						t.Fatalf("时间线截断状态不一致：%+v", entry)
					}
				}
			}
			if matched != 1 {
				t.Fatalf("宿主调用时间线条目缺失或重复：%+v", snapshot.Timeline)
			}
			page, err := m.Messages(t.Context(), session.ID, "", 10)
			if err != nil || len(page.Items) != 2 || page.Items[1].Origin != "" || page.Items[1].Content != "脚本无法读取该目录，未产生业务变更。" {
				t.Fatalf("公开回复不是模型答复：%+v %v", page, err)
			}
		})
	}
}

func TestHostPipelinePermissionModes(t *testing.T) {
	plan, err := hostexec.Prepare(t.Context(), []byte(`{"command":"ls -1 /usr/bin | grep -F uname"}`))
	if err != nil {
		t.Fatal(err)
	}
	op := Operation{Capability: Capability{Name: "host_exec", Source: "builtin"}, HostPlan: &plan}
	for _, mode := range []PermissionMode{PermissionAsk, PermissionAssist, PermissionFull} {
		snapshot := CapabilitySnapshot{PermissionMode: mode, PolicyVersion: PermissionPolicyVersion}
		if direct, source := operationDecision(snapshot, op); !direct || source != "trusted-read-only" {
			t.Fatal(mode, source)
		}
	}
}

func TestHostRequiresHumanInFullMode(t *testing.T) {
	for _, scenario := range []string{"approve", "denied", "expired", "login-changed", "target-changed", "storage-failed", "no-user"} {
		t.Run(scenario, func(t *testing.T) { testHostApproval(t, scenario) })
	}
}
func testHostApproval(t *testing.T, scenario string) {
	if os.Geteuid() != 0 || os.Getenv("ELYSIAN_DOCKER") != "1" {
		t.Skip("isolated Linux test container")
	}
	path := "/var/lib/ely-agent/" + randomid.UUIDv4()
	if err := os.MkdirAll("/var/lib/ely-agent", 0755); err != nil {
		t.Fatal(err)
	}
	defer os.Remove(path)
	bridge, err := toolbridge.NewWithPlugins(nil, toolhost.Plugin(&testHostExecutor{}, func(ctx context.Context) (*hostexec.Plan, *hostexec.Approval) {
		op := tools.Payload(ctx).(Operation)
		return op.HostPlan, op.Human
	}))
	if err != nil {
		t.Fatal(err)
	}
	defer bridge.Close(context.Background())
	var count atomic.Int32
	var stopped atomic.Value
	var elapsed atomic.Int64
	m, s, _ := agentManager(t, func(_ context.Context, _ model.Profile, r model.Request) (model.Response, error) {
		if r.ToolChoice == "store_working_memory" {
			return memoryReply(r), nil
		}
		if missingOperationTools(r, "host_exec") {
			return searchReply("host_exec"), nil
		}
		if count.Add(1) == 1 {
			args, _ := json.Marshal(map[string]string{"command": "echo hello > " + path})
			return model.Response{FinishReason: "tool_calls", ToolCalls: []model.ToolCall{{ID: "host", Name: "host_exec", Arguments: args}}}, nil
		}
		if scenario == "target-changed" {
			text := allRequestText(r)
			if !strings.Contains(text, "host-exec-rejected") || !strings.Contains(text, "终端计划已变化") {
				t.Errorf("模型未收到计划变化的拒绝回执：%s", text)
			}
			return finalReply("目标已变化，本次未写入。继续操作需要重新审批。"), nil
		}
		return finalReply("done"), nil
	}, func(d *Deps) {
		d.Tools, d.Catalog = bridge, &Extensions{}
		d.Now = func() time.Time { return time.Now().Add(time.Duration(elapsed.Load())) }
		d.StopHostProcesses = func(id string) { stopped.Store(id) }
		if scenario == "storage-failed" {
			fixtureDeps(d).beforeWrite = func(op string) error {
				if op == "approval-decision" {
					return errors.New("approval storage fault")
				}
				return nil
			}
		}
		d.Approver = func(context.Context) *hostexec.Approval {
			if scenario == "no-user" {
				return nil
			}
			return &hostexec.Approval{User: "admin", Session: "session", Epoch: "epoch"}
		}
		d.ApprovalActive = func(a hostexec.Approval) bool {
			return scenario != "login-changed" && a.Session == "session" && a.Epoch == "epoch"
		}
		d.Spawn = func(ctx context.Context) (worker.Process, error) {
			return worker.Spawn(ctx, worker.Options{Path: os.Args[0], Args: []string{"-test.run=^TestRuntimeWorkerHelper$"}, Env: []string{"HOME=/tmp", "ELYSIAN_RUNTIME_TEST_CHILD=1"}})
		}
	})
	router := m.Router()
	run := agentHTTPJSON[Run](t, router, "POST", "/sessions/"+s.ID+"/tasks", AgentInput{RequestID: "host-human", Content: "写入测试文件", AuthorizationMode: "on-demand", ExtensionMode: "enabled", PermissionMode: PermissionFull}, http.StatusAccepted)
	defer func() {
		if t.Failed() {
			curr, _ := m.Get(context.Background(), run.ID)
			t.Logf("status=%s failure=%+v calls=%d", curr.Status, curr.Error, count.Load())
		}
	}()
	approval := waitingApproval(t, m, run.ID)
	if approval.Operation.HostPlan == nil || approval.Operation.HostPlan.Target != path || approval.Access != nil {
		t.Fatal("missing approved plan")
	}
	if _, err := os.Stat(path); !os.IsNotExist(err) {
		t.Fatal("changed before approval")
	}
	expires, err := time.Parse(time.RFC3339Nano, approval.ExpiresAt)
	if err != nil || time.Until(expires) > 5*time.Minute || time.Until(expires) < 4*time.Minute {
		t.Fatal(approval.ExpiresAt)
	}
	switch scenario {
	case "expired":
		elapsed.Store(int64(6 * time.Minute))
		if _, err := m.Decide(t.Context(), approval.ID, "approved"); err == nil || stopped.Load() != run.ID {
			t.Fatal("expired grant accepted or process not stopped", err)
		}
		if _, err := os.Stat(path); !os.IsNotExist(err) {
			t.Fatal("changed after expiry")
		}
		return
	case "denied":
		if _, err := m.Decide(t.Context(), approval.ID, "denied"); err != nil || stopped.Load() != run.ID {
			t.Fatal("denied run did not stop processes", err)
		}
		if _, err := os.Stat(path); !os.IsNotExist(err) {
			t.Fatal("changed after denial")
		}
		return
	case "target-changed":
		if err := os.WriteFile(path, []byte("new target"), 0600); err != nil {
			t.Fatal(err)
		}
	case "storage-failed", "no-user":
		if _, err := m.Decide(t.Context(), approval.ID, "approved"); err == nil {
			t.Fatal("accepted invalid approval")
		}
		if _, err := os.Stat(path); !os.IsNotExist(err) {
			t.Fatalf("changed without confirmed decision %v", err)
		}
		return
	}
	agentHTTPJSON[Approval](t, router, "POST", "/approvals/"+approval.ID+"/decision", map[string]string{"decision": "approved"}, 200)
	done := runtimeFinished(t, m, run.ID)
	if scenario == "target-changed" {
		if data, err := os.ReadFile(path); err != nil || string(data) != "new target" {
			t.Fatalf("目标被改写：%q %v", data, err)
		}
		// 旧计划必须在执行前被拒绝，模型仍可收到回执并正常结束对话。
		if done.Status != StateSucceeded || count.Load() != 2 {
			t.Fatalf("拒绝后未交回模型：status=%s err=%+v calls=%d", done.Status, done.Error, count.Load())
		}
		calls, err := m.Calls(t.Context(), run.ID, "", 50)
		if err != nil {
			t.Fatal(err)
		}
		matched := 0
		for _, call := range calls.Items {
			if call.Tool != "host_exec" {
				continue
			}
			matched++
			if call.Error == nil || call.Error.Code != "host-exec-rejected" {
				t.Fatalf("旧计划未被拒绝：%+v", call)
			}
			e := call.Error.Evidence
			if e == nil || e.Stage != "host-preflight" || e.Execution != "not-started" || e.Changes != "none" || e.Recovery != "correct" {
				t.Fatalf("旧计划拒绝证据异常：%+v", e)
			}
		}
		if matched != 1 {
			t.Fatalf("预期仅一次宿主调用，实际 %d 次", matched)
		}
		return
	}
	if scenario == "login-changed" {
		if done.Status == StateSucceeded {
			t.Fatal("stale approval succeeded")
		}
		if _, err := os.Stat(path); !os.IsNotExist(err) {
			t.Fatal("changed after login expired", err)
		}
		return
	}
	if done.Status != StateSucceeded {
		t.Fatalf("status %s: %+v", done.Status, done.Error)
	}
	if body, err := os.ReadFile(path); err != nil || string(body) != "hello\n" {
		t.Fatal(string(body), err)
	}
	if _, err := m.Decide(context.Background(), approval.ID, "approved"); err != nil {
		t.Fatal(err)
	}
	ops, err := m.Operations(context.Background(), run.ID)
	if err != nil || len(ops) != 1 || ops[0].Human == nil || ops[0].DispatchID == "" {
		t.Fatalf("unexpected dispatch %+v %v", ops, err)
	}
}

type queryFailHostExecutor struct{ hostexec.Service }

func (*queryFailHostExecutor) Execute(ctx context.Context, raw []byte, d hostexec.Dispatch) (any, error) {
	p, err := d.Resolve(ctx, raw)
	if err != nil {
		return nil, err
	}
	if err := d.Consume(); err != nil {
		return nil, err
	}
	if !p.ReadOnly || d.Human != nil {
		return nil, errors.New("unexpected query approval")
	}
	if strings.Contains(p.Command, "missing-query-fixture") {
		return map[string]any{"status": "failed", "exitCode": 2, "stderr": "ls: No such file or directory", "output": "", "truncated": false}, errors.New("ls: exit status 2")
	}
	return map[string]any{"status": "completed", "exitCode": 0, "output": "uname\n", "truncated": false}, nil
}

func TestHostQueryFailureLetsModelCorrectCommand(t *testing.T) {
	for _, mode := range []PermissionMode{PermissionAsk, PermissionAssist, PermissionFull} {
		t.Run(string(mode), func(t *testing.T) {
			bridge, err := toolbridge.NewWithPlugins(nil, toolhost.Plugin(&queryFailHostExecutor{}, func(ctx context.Context) (*hostexec.Plan, *hostexec.Approval) {
				op := tools.Payload(ctx).(Operation)
				return op.HostPlan, op.Human
			}))
			if err != nil {
				t.Fatal(err)
			}
			defer bridge.Close(t.Context())
			var proposals atomic.Int32
			m, session, _ := agentManager(t, func(_ context.Context, _ model.Profile, request model.Request) (model.Response, error) {
				if missingOperationTools(request, "host_exec") {
					return searchReply("host_exec"), nil
				}
				command, callID := "ls /usr/bin/missing-query-fixture", "missing"
				switch proposals.Add(1) {
				case 1:
				case 2:
					receipt := allRequestText(request)
					for _, fact := range []string{"host-query-failed", `"status":"failed"`, `"exitCode":2`, "No such file or directory"} {
						if !strings.Contains(receipt, fact) {
							t.Errorf("查询失败缺少事实 %s：%s", fact, receipt)
						}
					}
					command, callID = "ls /usr/bin", "corrected"
				default:
					if !strings.Contains(allRequestText(request), "uname") {
						t.Error("修正查询未返回模型")
					}
					return finalReply("首次查询的目标不存在，重新查询后找到了 uname。"), nil
				}
				args, _ := json.Marshal(map[string]string{"command": command})
				return model.Response{FinishReason: "tool_calls", ToolCalls: []model.ToolCall{{ID: callID, Name: "host_exec", Arguments: args}}}, nil
			}, func(d *Deps) { continuousDeps(d); d.Tools, d.Catalog = bridge, &Extensions{} })
			run := agentHTTPJSON[Run](t, m.Router(), "POST", "/sessions/"+session.ID+"/tasks", AgentInput{RequestID: "query-failure", Content: "查询系统程序目录", AuthorizationMode: "on-demand", ExtensionMode: "enabled", PermissionMode: mode}, http.StatusAccepted)
			done := runtimeFinished(t, m, run.ID)
			if done.Status != StateSucceeded || proposals.Load() != 3 {
				t.Fatalf("只读失败中断了模型纠正：%+v proposals=%d", done, proposals.Load())
			}
			calls, err := m.Calls(t.Context(), run.ID, "", 50)
			if err != nil {
				t.Fatal(err)
			}
			failed, corrected := 0, 0
			for _, call := range calls.Items {
				if call.Tool != "host_exec" {
					continue
				}
				if call.Status == StateFailed {
					failed++
					if call.Error == nil || call.Error.Code != "host-query-failed" || call.Error.Evidence == nil || call.Error.Evidence.Changes != "none" || !strings.Contains(string(call.Result), `"exitCode":2`) {
						t.Fatalf("查询失败记录不完整：%+v", call)
					}
				} else if call.Status == StateSucceeded {
					corrected++
				}
			}
			if failed != 1 || corrected != 1 {
				t.Fatalf("查询状态不正确：%+v", calls)
			}
			page, err := m.Messages(t.Context(), session.ID, "", 10)
			if err != nil || len(page.Items) != 2 || page.Items[1].Origin == "runtime" || !strings.Contains(page.Items[1].Content, "重新查询") {
				t.Fatalf("回复不是模型生成：%+v %v", page, err)
			}
		})
	}
}
