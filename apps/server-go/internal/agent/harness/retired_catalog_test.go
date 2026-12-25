package harness

import (
	"context"
	"encoding/json"
	"reflect"
	"sync/atomic"
	"testing"

	"elysian/server/internal/agent/harness/model"
	"elysian/server/internal/agent/tools"
)

func TestFilterSavedToolsDoesNotConvertRetiredNames(t *testing.T) {
	m := &Manager{deps: Deps{Tools: &dockerSelectionTools{schemas: []tools.PublicSchema{
		{Name: "platform_sample", Metadata: tools.Metadata{Exposure: "agent"}},
		{Name: "website_power", Metadata: tools.Metadata{Exposure: "agent"}},
		{Name: "website_start", Metadata: tools.Metadata{Exposure: "human"}},
	}}}}
	env := Environment{Tools: []string{"platform_metrics", "website_start", "database_create", "mcp_example", "skill_example", TaskWorkspaceRead}, TrustedReadOnly: []string{"platform_metrics", "mcp_example"}}
	m.filterSavedTools(&env)
	if !reflect.DeepEqual(env.Tools, []string{"mcp_example", "skill_example", TaskWorkspaceRead}) || !reflect.DeepEqual(env.TrustedReadOnly, []string{"mcp_example"}) {
		t.Fatalf("失效选择不应转换或影响其他能力：%+v", env)
	}
}

func TestSavedSelectionDropsRetiredNamesOnNewContinuedAndEditedRuns(t *testing.T) {
	legacy := []string{"platform_memory", "platform_metrics", "website_source_analysis", "website_deployment_logs"}
	current := []string{"platform_sample", "website_source_get", "website_deployment_get"}
	var schemas []tools.PublicSchema
	for _, name := range current {
		schemas = append(schemas, tools.PublicSchema{
			Name: name, Description: "读取平台状态", Parameters: map[string]any{"type": "object", "properties": map[string]any{}, "additionalProperties": false},
			Metadata: tools.Metadata{Exposure: "agent", ReadOnly: true, Version: "1"},
		})
	}
	invoker := &dockerSelectionTools{schemas: schemas}
	var step atomic.Int32
	m, session, _ := agentManager(t, func(_ context.Context, _ model.Profile, request model.Request) (model.Response, error) {
		if request.ToolChoice == "store_working_memory" {
			return memoryReply(request), nil
		}
		switch (step.Add(1) - 1) % 3 {
		case 0:
			return searchReply("platform_sample"), nil
		case 1:
			return toolReply("platform_sample"), nil
		default:
			return finalReply("已读取平台采样"), nil
		}
	}, func(d *Deps) { d.Tools = invoker })
	ctx := context.Background()
	env, err := m.GetEnvironment(ctx, session.ID)
	if err != nil {
		t.Fatal(err)
	}
	if !reflect.DeepEqual(env.Tools, current) {
		t.Fatalf("新环境应只选择现行工具：%v", env.Tools)
	}
	env.Tools, env.TrustedReadOnly = append(legacy, "platform_sample"), append([]string{}, legacy...)
	env, err = m.PutEnvironment(ctx, session.ID, env.Revision, env)
	if err != nil {
		t.Fatal(err)
	}
	oldSnapshot, err := m.snapshot(ctx, env)
	if err != nil {
		t.Fatal(err)
	}
	oldBytes, err := json.Marshal(oldSnapshot)
	if err != nil {
		t.Fatal(err)
	}
	catalog, err := m.ToolCatalog(ctx, session.ID, "", nil)
	if err != nil {
		t.Fatal(err)
	}
	selected := map[string]bool{}
	for _, entry := range catalog.Items {
		if contains(legacy, entry.Name) {
			t.Fatalf("目录仍包含退役工具：%s", entry.Name)
		}
		selected[entry.Name] = entry.Selected
	}
	for _, name := range current {
		if selected[name] != (name == "platform_sample") {
			t.Fatalf("目录选择不符：%s", name)
		}
	}
	first := submitAgentTest(t, m, session, "replacement-new", "读取平台采样")
	if got := runtimeFinished(t, m, first.ID); got.Status != StateSucceeded {
		t.Fatalf("新运行无法使用当前工具：%+v", got)
	}
	continued, _, err := m.ContinueTask(ctx, first.TaskID, AgentInput{RequestID: "replacement-continue", Content: "再读取一次"})
	if err != nil {
		t.Fatal(err)
	}
	if got := runtimeFinished(t, m, continued.ID); got.Status != StateSucceeded {
		t.Fatalf("续聊无法使用当前工具：%+v", got)
	}
	messages, err := m.Messages(ctx, session.ID, "", 100)
	if err != nil {
		t.Fatal(err)
	}
	var lastUser string
	for _, message := range messages.Items {
		if message.Role == "user" {
			lastUser = message.ID
		}
	}
	edited, _, err := m.ContinueTask(ctx, first.TaskID, AgentInput{RequestID: "replacement-edit", Content: "检查平台采样", ReplaceMessageID: lastUser})
	if err != nil {
		t.Fatal(err)
	}
	if got := runtimeFinished(t, m, edited.ID); got.Status != StateSucceeded {
		t.Fatalf("编辑重发无法使用当前工具：%+v", got)
	}
	for _, run := range []Run{first, continued, edited} {
		if !reflect.DeepEqual(run.Snapshot.Environment.Tools, []string{"platform_sample"}) || len(run.Snapshot.Environment.TrustedReadOnly) != 0 {
			t.Fatalf("运行有效选择或信任错误：%+v", run.Snapshot.Environment)
		}
		for _, name := range current {
			if _, ok := dockerSnapshotTool(*run.Snapshot, name); ok != (name == "platform_sample") {
				t.Fatalf("运行 %s 工具选择不符 %s", run.ID, name)
			}
		}
	}
	if got := invoker.count.Load(); got != 3 {
		t.Fatalf("三类运行应各执行一次当前工具，实际 %d 次", got)
	}
	saved, err := m.GetEnvironment(ctx, session.ID)
	if err != nil || !reflect.DeepEqual(saved.Tools, []string{"platform_sample"}) || len(saved.TrustedReadOnly) != 0 {
		t.Fatalf("会话过滤结果不符：%+v %v", saved, err)
	}
	var raw string
	if err := m.store.EnvironmentSnapshot(ctx, session.ID, &raw); err != nil {
		t.Fatal(err)
	}
	var original Environment
	if json.Unmarshal([]byte(raw), &original) != nil || !reflect.DeepEqual(original, env) {
		t.Fatal("改写了持久化的工具选择")
	}
	stillOld, err := json.Marshal(oldSnapshot)
	if err != nil || string(stillOld) != string(oldBytes) {
		t.Fatalf("已接受的旧快照被改写：%v", err)
	}
}
