package websites

import (
	"context"
	"encoding/json"
	"os"
	"path/filepath"
	"strings"
	"testing"
	"time"

	"elysian/server/internal/seam"
)

func TestAgentWebsiteTaskProjectionAndTargetIsolation(t *testing.T) {
	f := fixture(t, nil, nil, nil, nil)
	m := newDeploymentManager(f.service, deploymentEngine{limits: defaultDeploymentLimits()}, t.TempDir(), t.TempDir(), t.TempDir())
	t.Cleanup(func() { _ = m.Close(context.Background()) })
	f.service.deployments = m
	task := deploymentTask{ID: newDeploymentID(), Name: "new-site", ProjectID: "created-project", State: "failed", Error: "SECRET_RAW", CreatedAt: "created", UpdatedAt: "updated", Input: deploymentInput{RequestID: newDeploymentID()}, Config: buildConfig{Command: "TOKEN=SECRET_RAW"}}
	m.tasks[task.ID] = &task
	facade := &AgentFacade{service: f.service, authorize: func(context.Context) error { return nil }}
	args := json.RawMessage(`{"id":"new-site","taskId":"` + task.ID + `"}`)
	value, err := facade.Call(t.Context(), "task", args)
	if err != nil {
		t.Fatal(err)
	}
	raw, _ := json.Marshal(value)
	if strings.Contains(string(raw), "SECRET_RAW") || !strings.Contains(string(raw), `"phases"`) {
		t.Fatalf("unsafe projection %s", raw)
	}
	if _, err := facade.Call(t.Context(), "task_logs", args); err == nil {
		t.Fatal("Agent 不应读取面板部署日志")
	}
	if err := os.WriteFile(filepath.Join(m.logRoot, task.ID+".log"), []byte("test:panel log"), 0o600); err != nil {
		t.Fatal(err)
	}
	page, err := facade.Call(seam.WithPanelScope(t.Context(), "web"), "task_logs", json.RawMessage(`{"taskId":"`+task.ID+`","offset":5}`))
	if err != nil {
		t.Fatal(err)
	}
	body, _ := json.Marshal(page)
	if !strings.Contains(string(body), `"lines":["panel log"]`) {
		t.Fatalf("网站页未从指定偏移读取日志：%s", body)
	}
	if _, err = facade.Call(context.Background(), "task", json.RawMessage(`{"id":"other","taskId":"`+task.ID+`"}`)); err == nil {
		t.Fatal("foreign project task accepted")
	}
	if _, err = facade.Call(context.Background(), "deploy", json.RawMessage(`{"id":"ungranted","deployment":{"name":"new-site"}}`)); err == nil {
		t.Fatal("unmatched new project accepted")
	}
}

func TestAgentWebsiteCleanupUncertaintySurvivesRestart(t *testing.T) {
	f := fixture(t, nil, nil, nil, nil)
	root, sourceRoot, logs := t.TempDir(), t.TempDir(), t.TempDir()
	cleanupOK := false
	transport := &fakeTransport{response: func(request seam.EngineRequest) seam.EngineResponse {
		if request.Path == "/containers/json" {
			return seam.EngineResponse{Status: 200, Body: []byte("[]")}
		}
		if cleanupOK {
			if request.Method == "DELETE" {
				return seam.EngineResponse{Status: 204}
			}
			return seam.EngineResponse{Status: 404}
		}
		return seam.EngineResponse{Status: 500}
	}}
	engine := deploymentEngine{transport: transport, limits: defaultDeploymentLimits()}
	m := newDeploymentManager(f.service, engine, root, sourceRoot, logs)
	t.Cleanup(func() { _ = m.Close(context.Background()) })
	f.service.deployments = m
	task := deploymentTask{ID: newDeploymentID(), Name: "site", State: "building", BuildContainer: testContainerID, CreatedAt: time.Now().UTC().Format(time.RFC3339), Input: deploymentInput{RequestID: newDeploymentID()}}
	m.tasks[task.ID] = &task
	m.fail(task.ID, context.Canceled, true)
	facade := &AgentFacade{service: f.service}
	status, err := facade.InspectTask(context.Background(), task.ID)
	if err != nil || status.Terminal || status.State != "unknown" {
		t.Fatalf("cleanup uncertainty released task: %#v %v", status, err)
	}
	if !activeDeployment(status.State) {
		t.Fatal("unconfirmed task must block another deployment")
	}
	if _, err = os.Stat(filepath.Join(root, task.ID+".json")); err != nil {
		t.Fatal(err)
	}
	if err = m.Close(context.Background()); err != nil {
		t.Fatal(err)
	}
	restarted := newDeploymentManager(f.service, engine, root, sourceRoot, logs)
	t.Cleanup(func() { _ = restarted.Close(context.Background()) })
	f.service.deployments = restarted
	status, err = facade.InspectTask(context.Background(), task.ID)
	if err != nil || status.Terminal || status.State != "unknown" {
		t.Fatalf("restart released unconfirmed task: %#v %v", status, err)
	}
	if err = restarted.Close(context.Background()); err != nil {
		t.Fatal(err)
	}
	cleanupOK = true
	recovered := newDeploymentManager(f.service, engine, root, sourceRoot, logs)
	t.Cleanup(func() { _ = recovered.Close(context.Background()) })
	f.service.deployments = recovered
	status, err = facade.InspectTask(context.Background(), task.ID)
	if err != nil || !status.Terminal || status.State != "interrupted" {
		t.Fatalf("confirmed restart cleanup did not resolve task: %#v %v", status, err)
	}
}

func TestAgentWebsitePendingRecoveryNeverReportsTerminal(t *testing.T) {
	f := fixture(t, nil, nil, nil, nil)
	m := newDeploymentManager(f.service, deploymentEngine{limits: defaultDeploymentLimits()}, t.TempDir(), t.TempDir(), t.TempDir())
	t.Cleanup(func() { _ = m.Close(context.Background()) })
	f.service.deployments = m
	for _, state := range []string{"succeeded", "failed", "cancelled", "interrupted", "awaiting-config"} {
		task := deploymentTask{ID: newDeploymentID(), State: state, Pending: &WebsiteRecord{ID: "unconfirmed"}}
		m.tasks[task.ID] = &task
		status, err := (&AgentFacade{service: f.service}).InspectTask(context.Background(), task.ID)
		if err != nil || status.Terminal {
			t.Fatalf("%s with recovery pending is terminal: %#v %v", state, status, err)
		}
	}
}

func TestCancelOwnedWebsiteTaskMatchesIdentityAndStops(t *testing.T) {
	f := fixture(t, nil, nil, nil, nil)
	m := newDeploymentManager(f.service, deploymentEngine{limits: defaultDeploymentLimits()}, t.TempDir(), t.TempDir(), t.TempDir())
	t.Cleanup(func() { _ = m.Close(context.Background()) })
	f.service.deployments = m
	task := deploymentTask{ID: newDeploymentID(), Name: "site", State: "awaiting-config", Input: deploymentInput{RequestID: newDeploymentID()}}
	m.tasks[task.ID] = &task
	ctx, stop := context.WithCancel(context.Background())
	defer stop()
	m.cancel[task.ID] = stop
	facade := &AgentFacade{service: f.service}
	if err := facade.CancelOwnedTask(context.Background(), task.ID, "foreign-request"); err == nil || ctx.Err() != nil {
		t.Fatal("错误身份取消了任务")
	}
	if err := facade.CancelOwnedTask(context.Background(), task.ID, task.Input.RequestID); err != nil {
		t.Fatal(err)
	}
	if ctx.Err() == nil {
		t.Fatal("未停止任务")
	}
	got, err := m.getTask(task.ID)
	if err != nil || got.State != "cancelled" {
		t.Fatalf("待配置任务未终止：%+v %v", got, err)
	}
}
