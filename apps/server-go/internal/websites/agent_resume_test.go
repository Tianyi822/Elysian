package websites

import (
	"archive/zip"
	"bytes"
	"context"
	"encoding/json"
	"path/filepath"
	"strings"
	"testing"
	"time"
)

// awaitingTask 造一个等待补充配置的任务：来源已就绪，已构建工作区带 .ready 标记。
func awaitingTask(t *testing.T, m *deploymentManager) deploymentTask {
	t.Helper()
	var upload bytes.Buffer
	zipper := zip.NewWriter(&upload)
	out, _ := zipper.Create("project/index.html")
	_, _ = out.Write([]byte("<h1>ok</h1>"))
	_ = zipper.Close()
	src, err := m.archive(context.Background(), "fixture.zip", "artifact", &upload)
	if err != nil || src.State != "ready" || len(src.Report.Candidates) != 1 {
		t.Fatalf("准备来源失败：%+v %v", src, err)
	}
	id, now := newDeploymentID(), time.Now().UTC().Format(time.RFC3339)
	cfg := buildConfig{CandidateID: src.Report.Candidates[0].ID, Target: "static"}
	task := deploymentTask{ID: id, SourceID: src.ID, Name: "fixture", Port: 18302, State: "awaiting-config", Stage: "未找到有效静态目录，请确认目录内包含 index.html", Config: cfg, CreatedAt: now, UpdatedAt: now, Input: deploymentInput{Config: cfg, RequestID: newDeploymentID()}, TestResult: "skipped"}
	m.tasks[id] = &task
	putFixture(t, filepath.Join(m.sourceRoot, id+"-output"), map[string]string{".ready": "ready"})
	return task
}

func TestAgentWebsiteAwaitingConfigIsTerminalWithResumeCode(t *testing.T) {
	facade, m := projectionFacade(t)
	task := awaitingTask(t, m)
	status, err := facade.InspectTask(context.Background(), task.ID)
	if err != nil || !status.Terminal || !status.Failed {
		t.Fatalf("等待补充配置应把控制权交还模型：%+v %v", status, err)
	}
	if status.Code != "website-task-awaiting-config" || !strings.Contains(status.Error, task.Stage) {
		t.Fatalf("回执未说明等待原因：%+v", status)
	}
	if !m.blocked("", "fixture") {
		t.Fatal("等待补充配置的任务在续跑或取消前必须继续占用项目")
	}
}

func TestAgentFacadeResumeContinuesAwaitingTaskForBoundRequest(t *testing.T) {
	ctx := context.Background()
	facade, m := projectionFacade(t)
	task := awaitingTask(t, m)
	body := func(project, requestID, config string) json.RawMessage {
		return json.RawMessage(`{"id":"` + project + `","taskId":"` + task.ID + `","requestId":"` + requestID + `","config":` + config + `}`)
	}
	for name, raw := range map[string]json.RawMessage{
		"项目不符":      body("other", task.Input.RequestID, `{"artifact":"."}`),
		"请求身份不符":    body("fixture", "foreign-request", `{"artifact":"."}`),
		"静态站借续跑改命令": body("fixture", task.Input.RequestID, `{"artifact":".","command":"npm start"}`),
	} {
		if _, err := facade.Call(ctx, "resume", raw); err == nil {
			t.Fatalf("%s应被拒绝", name)
		} else if _, ok := err.(*AgentPreflightError); !ok {
			t.Fatalf("%s 应在派发前拒绝：%v", name, err)
		}
	}
	current, err := m.getTask(task.ID)
	if err != nil || current.State != "awaiting-config" {
		t.Fatalf("被拒绝的续跑改变了任务：%+v %v", current, err)
	}
	value, err := facade.Call(ctx, "resume", body("fixture", task.Input.RequestID, `{"artifact":"."}`))
	if err != nil {
		t.Fatal(err)
	}
	receipt, ok := value.(map[string]any)
	if !ok || receipt["state"] != "queued" || receipt["error"] != "" {
		t.Fatalf("续跑回执不符：%v", value)
	}
	current, err = m.getTask(task.ID)
	current = waitStaticTask(t, m, current, err)
	// 夹具的工作区只有 .ready 标记，重新校验后应继续等待，而非丢失任务或重做构建。
	if current.State != "awaiting-config" || current.Input.Config.Artifact != "." || len(current.Phases) != 1 || current.Phases[0].Result != "awaiting-config" {
		t.Fatalf("续跑未仅校验补充的产物：%+v", current)
	}
}

// TestAgentStaticDeploymentReal 使用与网站页相同的隔离 Caddy，验证新项目从名称到项目 ID 的交接。
func TestAgentStaticDeploymentReal(t *testing.T) {
	s, _ := staticLifecycleService(t)
	m := newDeploymentManager(s, deploymentEngine{limits: defaultDeploymentLimits()}, t.TempDir(), t.TempDir(), t.TempDir())
	s.deployments = m
	defer m.Close(context.Background())
	facade := &AgentFacade{service: s, authorize: func(context.Context) error { return nil }}
	call := func(action string, req AgentRequest) any {
		t.Helper()
		body, err := json.Marshal(req)
		if err != nil {
			t.Fatal(err)
		}
		result, err := facade.Call(t.Context(), action, body)
		if err != nil {
			t.Fatalf("%s: %v", action, err)
		}
		return result
	}
	staticUpload(t, m, "agent-site")
	sources := call("sources", AgentRequest{}).([]agentSource)
	if len(sources) != 1 || sources[0].State != "ready" {
		t.Fatalf("来源未就绪：%+v", sources)
	}
	src := call("source", AgentRequest{SourceID: sources[0].ID}).(sourceRecord)
	in := deploymentInput{SourceID: src.ID, RequestID: newDeploymentID(), Name: "agent-site", Port: 18365, Access: accessInput{Mode: "direct"},
		Config: buildConfig{Target: "static", Artifact: "missing", CandidateID: src.Report.Candidates[0].ID}}
	receipt := call("deploy", AgentRequest{ID: in.Name, Deployment: &in}).(map[string]any)
	id := receipt["id"].(string)
	wait := func() deploymentTask {
		task, err := m.getTask(id)
		return waitStaticTask(t, m, task, err)
	}
	if task := wait(); task.State != "awaiting-config" {
		t.Fatal(task.State, task.Error)
	}
	status, err := facade.InspectTask(t.Context(), id)
	if err != nil || !status.Terminal || !status.Failed || status.Code != "website-task-awaiting-config" {
		t.Fatalf("等待状态未结清：%+v %v", status, err)
	}
	detail := status.Value.(map[string]any)
	continued := call("resume", AgentRequest{ID: detail["target"].(string), TaskID: id, RequestID: detail["requestId"].(string), Config: &buildConfig{Artifact: "."}}).(map[string]any)
	if continued["id"] != id || continued["requestId"] != in.RequestID {
		t.Fatalf("续跑改变了任务身份：%+v", continued)
	}
	task := wait()
	if task.State != "succeeded" || task.ProjectID == "" || len(m.taskRows("")) != 1 {
		t.Fatalf("原任务发布失败：%s %s", task.State, task.Error)
	}
	defer func() {
		if err := s.Remove(context.Background(), task.ProjectID); err != nil {
			t.Error(err)
		}
	}()
	for _, action := range []string{"stop", "start"} {
		power := call("power", AgentRequest{ID: task.ProjectID, Action: action}).(map[string]any)
		views, err := facade.Summaries(t.Context(), 1)
		if err != nil || len(views) != 1 || views[0].RunState != power["runState"] || views[0].Enabled != (action == "start") || views[0].ContainerID != nil || views[0].CurrentRelease != id {
			t.Fatalf("%s 后站点状态不符：%+v %v", action, views, err)
		}
	}
}
