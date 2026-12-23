package websites

import (
	"context"
	"encoding/json"
	"strings"
	"testing"
)

func TestAgentFacadeSummariesCarryRunStateAndReleasesWithoutSecrets(t *testing.T) {
	ctx := context.Background()
	registry := NewMemoryWebsiteRegistry()
	f, facade := powerFacade(t, registry)
	container, secret := strings.Repeat("a", 64), "https://deploy:ghp_secret@github.com/tianyi/demo.git"
	f.docker.mu.Lock()
	f.docker.states[container] = true
	f.docker.mu.Unlock()
	if err := registry.Put(ctx, WebsiteRecord{ID: "site", Name: "www", Kind: KindNode, DeploymentTarget: "service", Port: 18301, AccessMode: AccessModeDirect, Enabled: true,
		ContainerID: &container, GitURL: &secret, DeployCommand: &secret,
		CurrentRelease: &releaseRecord{ID: "release-current", Target: "service"}, PreviousRelease: &releaseRecord{ID: "release-previous", Target: "service"}}); err != nil {
		t.Fatal(err)
	}
	static := staticPowerRecord(false)
	if err := registry.Put(ctx, static); err != nil {
		t.Fatal(err)
	}
	views, err := facade.Summaries(ctx, 200)
	if err != nil {
		t.Fatal(err)
	}
	byID := map[string]WebsiteAgentView{}
	for _, view := range views {
		byID[view.ID] = view
	}
	running := byID["site"]
	if running.RunState != RunStateRunning || running.ContainerID == nil || *running.ContainerID != container || running.CurrentRelease != "release-current" || running.PreviousRelease != "release-previous" {
		t.Fatalf("容器站投影不符：%+v", running)
	}
	if stopped := byID[static.ID]; stopped.RunState != RunStateStopped || stopped.ContainerID != nil || stopped.PreviousRelease != "" {
		t.Fatalf("静态站投影不符：%+v", stopped)
	}
	raw, _ := json.Marshal(views)
	if strings.Contains(string(raw), "ghp_secret") {
		t.Fatalf("来源地址与启动命令不得进入模型上下文：%s", raw)
	}
}

func TestAgentFacadeTaskListWithoutProjectReadsAcrossProjects(t *testing.T) {
	ctx := context.Background()
	facade, m := projectionFacade(t)
	for i, project := range []string{"project-a", "project-b", ""} {
		task := deploymentTask{ID: newDeploymentID(), Name: "site-" + strings.Repeat("x", i+1), ProjectID: project, State: "succeeded", Input: deploymentInput{RequestID: newDeploymentID()}}
		m.tasks[task.ID] = &task
	}
	value, err := facade.Call(ctx, "tasks", json.RawMessage(`{}`))
	if err != nil {
		t.Fatal(err)
	}
	if rows := value.([]any); len(rows) != 3 {
		t.Fatalf("跨项目任务列表不符：%v", rows)
	}
	for i := 0; i < 120; i++ {
		task := deploymentTask{ID: newDeploymentID(), Name: "site-history", ProjectID: "project-a", State: "failed", Input: deploymentInput{RequestID: newDeploymentID()}}
		m.tasks[task.ID] = &task
	}
	value, err = facade.Call(ctx, "tasks", json.RawMessage(`{}`))
	if err != nil {
		t.Fatal(err)
	}
	if rows := value.([]any); len(rows) != 100 {
		t.Fatalf("跨项目任务列表应截断为 100 条：%d", len(rows))
	}
	if _, err := facade.Call(ctx, "tasks", json.RawMessage(`{"id":"project-b"}`)); err != nil {
		t.Fatalf("指定项目仍应只读该项目：%v", err)
	}
}
