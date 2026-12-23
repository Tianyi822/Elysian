package app

import (
	"context"
	"encoding/json"
	"strings"
	"testing"

	"elysian/server/internal/agent/tools"
	"elysian/server/internal/database"
	"elysian/server/internal/docker"
	"elysian/server/internal/websites"
)

func TestWebsiteTaskStatusPreservesActiveStagesAndEndEvidence(t *testing.T) {
	for _, tc := range []struct {
		state            string
		terminal, failed bool
		want             tools.TaskOutcome
	}{
		{"queued", false, false, tools.TaskRunning}, {"building", false, false, tools.TaskRunning},
		{"publishing", false, false, tools.TaskRunning}, {"awaiting-config", true, true, tools.TaskFailed},
		{"succeeded", true, false, tools.TaskSucceeded}, {"failed", true, true, tools.TaskFailed},
		{"unknown", false, false, tools.TaskUnknown}, {"failed", false, false, tools.TaskUnknown},
		{"interrupted", false, false, tools.TaskUnknown}, {"cancelled", false, false, tools.TaskUnknown},
		{"interrupted", true, true, tools.TaskFailed}, {"cancelled", true, true, tools.TaskFailed},
	} {
		t.Run(tc.state+"/"+string(tc.want), func(t *testing.T) {
			got := websiteTaskStatus(websites.AgentTaskStatus{State: tc.state, Terminal: tc.terminal, Failed: tc.failed, Value: "website-receipt", Stage: "网站受控阶段"})
			if got.EffectiveOutcome() != tc.want || got.Terminal != tc.terminal || got.Failed != tc.failed || got.Value != "website-receipt" || got.ErrorCode != "website-task-"+string(tc.want) {
				t.Fatalf("%+v: %+v", tc, got)
			}
			assertTaskStatusProgress(t, got)
		})
	}
}

// 等待补充配置不是部署失败：构建已完成、站点未变更、可续跑同一任务。
func TestWebsiteAwaitingConfigSettlesWithResumeEvidence(t *testing.T) {
	got := websiteTaskStatus(websites.AgentTaskStatus{State: "awaiting-config", Terminal: true, Failed: true, Code: "website-task-awaiting-config", Stage: "请选择唯一部署产物", Error: "网站部署等待补充配置：请选择唯一部署产物", Value: "website-receipt"})
	if got.EffectiveOutcome() != tools.TaskFailed || !got.Terminal || !got.Failed || got.Progress != nil || got.Value != "website-receipt" {
		t.Fatalf("等待补充配置应按失败终态结清：%+v", got)
	}
	if got.ErrorCode != "website-task-awaiting-config" || got.Error == "" {
		t.Fatalf("结清回执缺少专用原因：%+v", got)
	}
	if e := got.Evidence; e == nil || e.Execution != "finished" || e.Changes != "none" || e.Recovery != "correct" || e.Stage != "awaiting-config" || !strings.Contains(e.Suggestion, "website_deployment_resume") {
		t.Fatalf("等待补充配置应带可纠正证据并指向续跑：%+v", e)
	}
}

func assertTaskStatusProgress(t *testing.T, status tools.TaskStatus) {
	t.Helper()
	if status.Terminal {
		if status.Progress != nil {
			t.Fatal("已确认终态仍返回运行进度")
		}
		return
	}
	want := "running"
	if status.Outcome == tools.TaskUnknown {
		want = "unknown"
		if status.Error == "" {
			t.Fatal("未确认结果缺少核实提示")
		}
	}
	if status.Progress == nil || status.Progress.State != want {
		t.Fatalf("progress=%+v want=%s", status.Progress, want)
	}
}

func TestAgentPullProgressProjectsOnlyCurrentLayer(t *testing.T) {
	for _, fixture := range []struct {
		body           string
		state, message string
		bytes          bool
	}{
		{`{"state":"running"}`, "running", "正在准备镜像拉取", false},
		{`{"state":"running","progress":{"phase":"downloading","layerId":"layer","currentBytes":0,"totalBytes":100}}`, "running", "正在下载镜像层", true},
		{`{"state":"running","progress":{"phase":"extracting","layerId":"layer","currentBytes":50,"totalBytes":100}}`, "running", "正在解压镜像层", true},
		{`{"state":"running","progress":{"phase":"finalizing","layerId":"layer","currentBytes":50,"totalBytes":100}}`, "running", "正在确认镜像拉取结果", false},
		{`{"state":"running","progress":{"phase":"downloading","currentBytes":50,"totalBytes":100}}`, "running", "正在下载镜像层", false},
		{`{"state":"unknown","errorMessage":"达到安全上限，结果未确认","progress":{"phase":"downloading","layerId":"layer","currentBytes":50,"totalBytes":100}}`, "unknown", "达到安全上限，结果未确认", false},
	} {
		var task docker.AgentPullTask
		if err := json.Unmarshal([]byte(fixture.body), &task); err != nil {
			t.Fatal(err)
		}
		progress := agentPullProgress(task)
		if progress == nil || progress.State != fixture.state || progress.Message != fixture.message || (progress.TotalBytes != nil && progress.CurrentBytes != nil) != fixture.bytes {
			t.Fatalf("%s: %+v", fixture.body, progress)
		}
	}
	for _, state := range []string{"succeeded", "failed"} {
		if agentPullProgress(docker.AgentPullTask{State: state}) != nil {
			t.Fatal("已确认终态仍返回运行进度")
		}
	}
}

func TestAgentDomainProgressUsesSafeStagesAndStopsOnUncertainty(t *testing.T) {
	for _, stage := range []string{"安装依赖、测试与构建", "打包构建上下文", "后台任务已接受"} {
		progress := agentTaskProgress("running", false, stage, "2026-11-04T00:00:00Z", "正在执行任务")
		if progress.Message != stage || progress.State != "running" || progress.CurrentBytes != nil || progress.TotalBytes != nil {
			t.Fatal(progress)
		}
		if agentTaskProgress("succeeded", true, stage, "", "") != nil {
			t.Fatal("完成后仍返回进度")
		}
	}
	for _, state := range []string{"unknown", "interrupted", "failed", "cancelled"} {
		if progress := agentTaskProgress(state, false, "", "", "执行中"); progress.State != "unknown" || progress.Message == "执行中" {
			t.Fatal(progress)
		}
	}
}

func TestRemovedWorkspaceTaskDomainIsRejected(t *testing.T) {
	ctx := context.Background()
	ref := tools.TaskReference{Domain: "container-app-build", ID: "old-build", RequestID: "old-request"}
	if _, err := agentTaskInspector(nil, nil, database.LegacyTaskLedger{}, nil)(ctx, ref); err == nil {
		t.Fatal("退役工作区任务仍可查询")
	}
	lookup := agentTaskLookup(nil, nil, database.LegacyTaskLedger{}, nil)
	if _, err := lookup(ctx, ref); err == nil {
		t.Fatal("退役工作区任务仍可按任务 ID 恢复")
	}
	ref.ID = ""
	if _, err := lookup(ctx, ref); err == nil {
		t.Fatal("退役工作区任务仍可按请求 ID 恢复")
	}
	ref.ID = "old-build"
	if err := agentTaskCanceller(nil, nil, database.LegacyTaskLedger{}, nil)(ctx, ref); err == nil {
		t.Fatal("退役工作区任务仍有执行入口")
	}
}
