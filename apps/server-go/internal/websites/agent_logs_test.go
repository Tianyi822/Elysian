package websites

import (
	"context"
	"encoding/json"
	"strings"
	"testing"
)

func logsFacade(t *testing.T) (*AgentFacade, WebsiteRecord) {
	t.Helper()
	registry := NewMemoryWebsiteRegistry()
	f, facade := powerFacade(t, registry)
	f.service.deployments = newDeploymentManager(f.service, deploymentEngine{limits: defaultDeploymentLimits()}, t.TempDir(), t.TempDir(), t.TempDir())
	t.Cleanup(func() { _ = f.service.deployments.Close(context.Background()) })
	container := strings.Repeat("a", 64)
	if err := registry.Put(context.Background(), WebsiteRecord{ID: "site", Name: "www", Kind: KindNode, DeploymentTarget: "service", Port: 18301, AccessMode: AccessModeDirect, Enabled: true, ContainerID: &container}); err != nil {
		t.Fatal(err)
	}
	static := staticPowerRecord(false)
	if err := registry.Put(context.Background(), static); err != nil {
		t.Fatal(err)
	}
	f.service.event(static.ID, "站点已停止")
	return facade, static
}

func TestAgentWebsiteLogsReturnsStaticEventsVerbatim(t *testing.T) {
	ctx := context.Background()
	facade, static := logsFacade(t)
	value, err := facade.Call(ctx, "logs", json.RawMessage(`{"id":"`+static.ID+`"}`))
	if err != nil {
		t.Fatal(err)
	}
	page, ok := value.(map[string]any)
	if !ok {
		t.Fatalf("日志回执不符：%v", value)
	}
	events, ok := page["events"].([]string)
	if !ok || len(events) != 1 || !strings.Contains(events[0], "站点已停止") {
		t.Fatalf("静态站的运行事件应原文返回：%v", page)
	}
	if page["rawWithheld"] == true {
		t.Fatal("静态站没有应用自由输出，不应声明原文被扣留")
	}
	value, err = facade.Call(ctx, "logs", json.RawMessage(`{"id":"site"}`))
	if err != nil {
		t.Fatal(err)
	}
	if page = value.(map[string]any); page["rawWithheld"] != true {
		t.Fatalf("容器站的应用日志原文不得进入模型上下文：%v", page)
	}
	if _, has := page["events"]; has {
		t.Fatalf("容器站不应返回日志原文：%v", page)
	}
}

func TestAgentWebsiteAccessLogsAreLimitedToStaticSites(t *testing.T) {
	ctx := context.Background()
	facade, static := logsFacade(t)
	if _, err := facade.Call(ctx, "access_logs", json.RawMessage(`{"id":"site"}`)); err == nil || !strings.Contains(err.Error(), "仅静态站点提供访问日志") {
		t.Fatalf("容器站没有访问日志：%v", err)
	}
	value, err := facade.Call(ctx, "access_logs", json.RawMessage(`{"id":"`+static.ID+`"}`))
	if err != nil {
		t.Fatal(err)
	}
	page, ok := value.(map[string]any)
	if !ok || page["id"] != static.ID || page["next"] != "" {
		t.Fatalf("访问日志回执不符：%v", value)
	}
	if entries, ok := page["entries"].([]accessEntry); !ok || len(entries) != 0 {
		t.Fatalf("没有访问记录时应返回空页：%v", page)
	}
}

func TestAgentStaticEventsHonorCursorAndLimit(t *testing.T) {
	facade, row := logsFacade(t)
	facade.service.event(row.ID, "站点已启动，首页检查通过")
	cursor := ""
	for _, want := range []string{"站点已停止", "站点已启动"} {
		raw, _ := json.Marshal(AgentRequest{ID: row.ID, Cursor: cursor, Limit: 1})
		value, err := facade.Call(context.Background(), "logs", raw)
		if err != nil {
			t.Fatal(err)
		}
		page := value.(map[string]any)
		events := page["events"].([]string)
		if len(events) != 1 || !strings.Contains(events[0], want) {
			t.Fatalf("事件分页不符：%v", page)
		}
		cursor = page["next"].(string)
	}
	if cursor != "" {
		t.Fatal("最后一页不应有后续游标")
	}
}

func TestAgentStaticLogsLegacySummaryWithholdsEvents(t *testing.T) {
	facade, row := logsFacade(t)
	raw, _ := json.Marshal(AgentRequest{ID: row.ID})
	value, err := facade.Call(t.Context(), "logs_summary", raw)
	if err != nil {
		t.Fatal(err)
	}
	page := value.(map[string]any)
	if page["rawWithheld"] != true || page["events"] != nil {
		t.Fatalf("冻结 v1 只允许返回统计：%v", page)
	}
}
