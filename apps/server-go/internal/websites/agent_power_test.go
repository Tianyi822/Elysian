package websites

import (
	"context"
	"encoding/json"
	"path/filepath"
	"strings"
	"testing"

	"elysian/server/internal/seam"
)

// staticPowerRecord 造一条没有容器的静态站登记。版本目录指向不存在的路径：
// 夹具的挂载根是 /srv，测试不得在其下创建文件。
func staticPowerRecord(enabled bool) WebsiteRecord {
	id, release := newDeploymentID(), newDeploymentID()
	root := "/srv/wwwroot/www"
	return WebsiteRecord{ID: id, Name: "www", Kind: KindHTML, DeploymentTarget: "static", Port: 18300, AccessMode: AccessModeDirect, Enabled: enabled, RootDir: root,
		CurrentRelease: &releaseRecord{ID: release, Target: "static", Directory: filepath.Join(root, ".releases", release, "app")}}
}

func registeredRow(t *testing.T, registry Registry, id string) WebsiteRecord {
	t.Helper()
	rows, err := registry.List(context.Background())
	if err != nil {
		t.Fatal(err)
	}
	for _, row := range rows {
		if row.ID == id {
			return row
		}
	}
	t.Fatalf("登记 %s 不存在", id)
	return WebsiteRecord{}
}

func powerFacade(t *testing.T, registry Registry) (*fixtureOut, *AgentFacade) {
	t.Helper()
	f := fixture(t, registry, nil, nil, nil)
	return &f, &AgentFacade{service: f.service, authorize: func(context.Context) error { return nil }}
}

func TestAgentFacadePowerStopsStaticSiteByProjectID(t *testing.T) {
	ctx := context.Background()
	registry := NewMemoryWebsiteRegistry()
	f, facade := powerFacade(t, registry)
	f.service.deployments = newDeploymentManager(f.service, deploymentEngine{limits: defaultDeploymentLimits()}, t.TempDir(), t.TempDir(), t.TempDir())
	t.Cleanup(func() { _ = f.service.deployments.Close(context.Background()) })
	row := staticPowerRecord(true)
	if err := registry.Put(ctx, row); err != nil {
		t.Fatal(err)
	}
	value, err := facade.Call(ctx, "power", json.RawMessage(`{"id":"`+row.ID+`","action":"stop"}`))
	if err != nil {
		t.Fatal(err)
	}
	receipt, ok := value.(map[string]any)
	if !ok || receipt["id"] != row.ID || receipt["runState"] != RunStateStopped || receipt["enabled"] != false {
		t.Fatalf("启停回执不符：%v", value)
	}
	if current := registeredRow(t, registry, row.ID); current.Enabled {
		t.Fatal("静态站点未被停止")
	}
	if calls := f.docker.snapshotCalls(); len(calls) != 0 {
		t.Fatalf("静态站启停不得调用容器引擎：%v", calls)
	}
	// 「站点已停止」只由 staticPower 写入，证明请求进入了静态站生命周期。
	events, err := f.service.Logs(ctx, row.ID)
	if err != nil || len(events) == 0 || !strings.Contains(events[len(events)-1], "站点已停止") {
		t.Fatalf("静态站停止事件缺失：%v %v", events, err)
	}
}

func TestAgentFacadePowerStartsStaticSiteThroughStaticLifecycle(t *testing.T) {
	ctx := context.Background()
	registry := NewMemoryWebsiteRegistry()
	_, facade := powerFacade(t, registry)
	row := staticPowerRecord(false)
	if err := registry.Put(ctx, row); err != nil {
		t.Fatal(err)
	}
	// 版本目录不存在时静态发布在改动前失败；错误须来自静态发布路径，而非「能力不可用」。
	_, err := facade.Call(ctx, "power", json.RawMessage(`{"id":"`+row.ID+`","action":"start"}`))
	if err == nil || !strings.Contains(err.Error(), "静态目录包含链接或已丢失") {
		t.Fatalf("启动未进入静态站生命周期：%v", err)
	}
	if current := registeredRow(t, registry, row.ID); current.Enabled {
		t.Fatal("失败的启动改写了登记")
	}
}

func TestAgentFacadePowerRejectsStaticRestartBeforeAnyChange(t *testing.T) {
	ctx := context.Background()
	registry := NewMemoryWebsiteRegistry()
	f, facade := powerFacade(t, registry)
	row := staticPowerRecord(true)
	if err := registry.Put(ctx, row); err != nil {
		t.Fatal(err)
	}
	_, err := facade.Call(ctx, "power", json.RawMessage(`{"id":"`+row.ID+`","action":"restart"}`))
	if err == nil || !strings.Contains(err.Error(), "不支持重启") {
		t.Fatalf("静态站重启应被拒绝：%v", err)
	}
	if current := registeredRow(t, registry, row.ID); !current.Enabled {
		t.Fatal("被拒绝的重启停止了站点")
	}
	if len(*f.calls) != 0 {
		t.Fatalf("被拒绝的重载下发了 Caddy 配置：%v", *f.calls)
	}
}

func TestAgentFacadePowerDrivesContainerSite(t *testing.T) {
	ctx := context.Background()
	registry := NewMemoryWebsiteRegistry()
	f, facade := powerFacade(t, registry)
	container := strings.Repeat("a", 64)
	if err := registry.Put(ctx, WebsiteRecord{ID: "site", Name: "www", Kind: KindNode, DeploymentTarget: "service", Port: 18301, AccessMode: AccessModeDirect, Enabled: true, ContainerID: &container}); err != nil {
		t.Fatal(err)
	}
	for _, action := range []string{"stop", "start", "restart"} {
		value, err := facade.Call(ctx, "power", json.RawMessage(`{"id":"site","action":"`+action+`"}`))
		if err != nil {
			t.Fatalf("%s：%v", action, err)
		}
		if receipt, ok := value.(map[string]any); !ok || receipt["id"] != "site" {
			t.Fatalf("%s 回执不符：%v", action, value)
		}
	}
	want := []string{"stop:" + container, "start:" + container, "stop:" + container, "start:" + container}
	if calls := f.docker.snapshotCalls(); strings.Join(calls, ",") != strings.Join(want, ",") {
		t.Fatalf("引擎调用不符：%v", calls)
	}
}

func TestAgentFacadePowerRejectsUnknownAction(t *testing.T) {
	ctx := context.Background()
	registry := NewMemoryWebsiteRegistry()
	f, facade := powerFacade(t, registry)
	container := strings.Repeat("a", 64)
	if err := registry.Put(ctx, WebsiteRecord{ID: "site", Name: "www", Kind: KindNode, DeploymentTarget: "service", Port: 18301, AccessMode: AccessModeDirect, Enabled: true, ContainerID: &container}); err != nil {
		t.Fatal(err)
	}
	_, err := facade.Call(ctx, "power", json.RawMessage(`{"id":"site","action":"reboot"}`))
	if err == nil || !strings.Contains(err.Error(), "网站动作无效") {
		t.Fatalf("未知动作应被拒绝：%v", err)
	}
	if calls := f.docker.snapshotCalls(); len(calls) != 0 {
		t.Fatalf("未知动作触发了引擎调用：%v", calls)
	}
}

func TestWebsiteStartStopActionsArePanelOnly(t *testing.T) {
	registry := NewMemoryWebsiteRegistry()
	_, facade := powerFacade(t, registry)
	row := staticPowerRecord(true)
	if err := registry.Put(t.Context(), row); err != nil {
		t.Fatal(err)
	}
	args, _ := json.Marshal(AgentRequest{ID: row.ID})
	for _, action := range []string{"start", "stop"} {
		if _, err := facade.Call(t.Context(), action, args); err == nil || !registeredRow(t, registry, row.ID).Enabled {
			t.Fatalf("Agent 不能直接执行 %s：%v", action, err)
		}
	}
	value, err := facade.Call(seam.WithPanelScope(t.Context(), "web"), "stop", args)
	project, ok := value.(websiteProject)
	if err != nil || !ok || project.ID != row.ID || registeredRow(t, registry, row.ID).Enabled {
		t.Fatalf("网站页停止操作失败：%v %v", value, err)
	}
}
