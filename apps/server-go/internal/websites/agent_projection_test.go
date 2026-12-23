package websites

import (
	"context"
	"encoding/json"
	"strings"
	"testing"
)

func projectionFacade(t *testing.T) (*AgentFacade, *deploymentManager) {
	t.Helper()
	f := fixture(t, nil, nil, nil, nil)
	m := newDeploymentManager(f.service, deploymentEngine{limits: defaultDeploymentLimits()}, t.TempDir(), t.TempDir(), t.TempDir())
	t.Cleanup(func() { _ = m.Close(context.Background()) })
	f.service.deployments = m
	return &AgentFacade{service: f.service, authorize: func(context.Context) error { return nil }}, m
}

func diagnosedTask() deploymentTask {
	return deploymentTask{ID: newDeploymentID(), Name: "site", State: "failed", Stage: "部署停止", Error: "容器执行失败，退出码 1", TestResult: "failed",
		Phases:    []deploymentPhase{{Name: "安装依赖", Result: "passed", DurationMS: 1200}, {Name: "构建", Result: "failed", DurationMS: 3400}},
		Artifacts: []string{"dist"}, SuggestedCommand: "npm start",
		Config: buildConfig{Target: "service", CandidateID: "candidate-1", Artifact: "build", Command: "TOKEN=SECRET_RAW", Entry: "com.example.Main"},
		Input:  deploymentInput{RequestID: newDeploymentID()}}
}

func TestAgentWebsiteTaskDetailCarriesDiagnosisWithoutStartCommand(t *testing.T) {
	facade, m := projectionFacade(t)
	task := diagnosedTask()
	m.tasks[task.ID] = &task
	value, err := facade.Call(context.Background(), "task", json.RawMessage(`{"id":"site","taskId":"`+task.ID+`"}`))
	if err != nil {
		t.Fatal(err)
	}
	raw, _ := json.Marshal(value)
	for _, want := range []string{`"error":"容器执行失败，退出码 1"`, `"name":"构建","result":"failed"`, `"dist"`, `"suggestedCommand":"npm start"`, `"candidate-1"`, `"target":"service"`, `"entry":"com.example.Main"`} {
		if !strings.Contains(string(raw), want) {
			t.Fatalf("任务详情缺少 %s：%s", want, raw)
		}
	}
	if strings.Contains(string(raw), "SECRET_RAW") {
		t.Fatalf("启动命令可能内嵌凭据，不得进入模型上下文：%s", raw)
	}
}

func TestAgentWebsiteTaskListStaysCompact(t *testing.T) {
	facade, m := projectionFacade(t)
	task := diagnosedTask()
	m.tasks[task.ID] = &task
	value, err := facade.Call(context.Background(), "tasks", json.RawMessage(`{"id":"site"}`))
	if err != nil {
		t.Fatal(err)
	}
	raw, _ := json.Marshal(value)
	if !strings.Contains(string(raw), `"error":"容器执行失败，退出码 1"`) {
		t.Fatalf("任务列表应带失败原因：%s", raw)
	}
	for _, withheld := range []string{`"phases"`, `"artifacts"`, `"suggestedCommand"`} {
		if strings.Contains(string(raw), withheld) {
			t.Fatalf("任务列表不应展开 %s，请用 website_deployment_get 读取详情：%s", withheld, raw)
		}
	}
}

func TestAgentWebsiteTerminalFailureCarriesReasonForHarness(t *testing.T) {
	facade, m := projectionFacade(t)
	for _, tc := range []struct{ state, stage, taskError, want string }{
		{"failed", "部署停止", "容器执行失败，退出码 1", "容器执行失败，退出码 1"},
		{"cancelled", "已取消", "", "已取消"},
	} {
		task := diagnosedTask()
		task.ID, task.State, task.Stage, task.Error = newDeploymentID(), tc.state, tc.stage, tc.taskError
		m.tasks[task.ID] = &task
		status, err := facade.InspectTask(context.Background(), task.ID)
		if err != nil || !status.Terminal || !status.Failed {
			t.Fatalf("%s 应为失败的终态：%+v %v", tc.state, status, err)
		}
		if !strings.Contains(status.Error, tc.want) || strings.Contains(status.Error, "请在网站页查看详情") {
			t.Fatalf("%s 的失败文案未带原因：%q", tc.state, status.Error)
		}
		if _, ok := status.Value.(map[string]any)["phases"]; !ok {
			t.Fatalf("%s 的 Harness 回执缺少阶段：%v", tc.state, status.Value)
		}
	}
}

func TestAgentWebsiteTaskWithholdsEngineResponse(t *testing.T) {
	facade, m := projectionFacade(t)
	for message, want := range map[string]string{
		"构建失败：Docker 操作失败（500）：raw-engine-secret": "构建失败：Docker 操作失败（500）",
		"无法准备镜像 demo：镜像拉取失败：raw-engine-secret":    "镜像拉取失败",
		"创建站点容器失败：raw-engine-secret":              "创建站点容器失败",
		"无法传入构建工作区（HTTP 400）：raw-engine-secret":   "无法传入构建工作区（HTTP 400）",
		"raw-engine-secret":    "部署操作失败",
		"Caddy 拒绝配置（HTTP 400）": "Caddy 拒绝配置（HTTP 400）",
		"HTTP 就绪检查，期望 200，最后响应 503，耗时 5000 ms，检查未通过：raw-engine-secret": "最后响应 503",
	} {
		task := diagnosedTask()
		task.Error = message
		m.tasks[task.ID] = &task
		status, err := facade.InspectTask(t.Context(), task.ID)
		if err != nil {
			t.Fatal(err)
		}
		raw, _ := json.Marshal([]any{status, agentTask(task)})
		if strings.Contains(string(raw), "raw-engine-secret") || !strings.Contains(status.Error, want) {
			t.Fatalf("诊断应保留原因并移除引擎响应：%s", raw)
		}
	}
}

func TestAgentWebsiteLargeArtifactSetKeepsResumeEvidence(t *testing.T) {
	task := diagnosedTask()
	task.State, task.Error = "awaiting-config", ""
	task.Artifacts = make([]string, 4000)
	for i := range task.Artifacts {
		task.Artifacts[i] = strings.Repeat("目录", 20)
	}
	value := agentTaskDetail(task)
	raw, err := json.Marshal(value)
	if err != nil || len(raw) > 256<<10 || value["artifactsTruncated"] != true || value["artifactCount"] != 4000 || len(value["artifacts"].([]string)) == 0 || value["requestId"] != task.Input.RequestID || value["id"] != task.ID {
		t.Fatalf("候选过多时应保留可用回执：%d bytes, %v", len(raw), err)
	}
}
