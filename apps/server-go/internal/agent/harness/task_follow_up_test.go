package harness

import (
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"strings"
	"sync/atomic"
	"testing"
	"time"

	"elysian/server/internal/agent/harness/model"
	"elysian/server/internal/agent/tools"
)

// 域任务以「失败＋可纠正证据」结清后把控制权交还模型；模型对同一域任务发起后续
// 异步操作时，Harness 继续核实并在可信终态结清，全程不进入未知保护。
func TestDomainTaskFailureHandsControlBackForFollowUpOnSameTask(t *testing.T) {
	reference := tools.TaskReference{Domain: "test-domain", ID: "task-follow-up", RequestID: "request-follow-up"}
	var dispatches, finished atomic.Int32
	catalog := &operationCatalog{execute: func(context.Context, Operation) (CapabilityResult, error) {
		dispatches.Add(1)
		return CapabilityResult{Task: &reference}, nil
	}}
	m, session, _ := agentManager(t, func(_ context.Context, _ model.Profile, r model.Request) (model.Response, error) {
		if r.ToolChoice == "store_working_memory" {
			return memoryReply(r), nil
		}
		if missingOperationTools(r, "test_write") {
			return searchReply("test"), nil
		}
		results := 0
		for _, msg := range r.Messages {
			if businessToolResult(r, msg) {
				results++
				if results == 1 && (!strings.Contains(msg.Content, "website-task-awaiting-config") || !strings.Contains(msg.Content, `"artifacts":["dist"]`) || !strings.Contains(msg.Content, `"recovery":"correct"`)) {
					t.Errorf("模型回执未带回等待原因、候选产物与可纠正证据：%s", msg.Content)
				}
			}
		}
		if results < 2 {
			return model.Response{FinishReason: "tool_calls", ToolCalls: []model.ToolCall{{ID: fmt.Sprintf("call_%d", results), Name: "test_write", Arguments: json.RawMessage(`{}`)}}}, nil
		}
		return finalReply("已续跑完成"), nil
	}, func(d *Deps) {
		d.Catalog = catalog
		d.InspectTask = func(_ context.Context, ref tools.TaskReference) (tools.TaskStatus, error) {
			if ref != reference {
				return tools.TaskStatus{}, errors.New("任务身份不符")
			}
			switch dispatches.Load() {
			case 1:
				return tools.TaskStatus{Outcome: tools.TaskFailed, Terminal: true, Failed: true, State: "awaiting-config", ErrorCode: "website-task-awaiting-config", Error: "网站部署等待补充配置", Value: map[string]any{"artifacts": []string{"dist"}},
					Evidence: &tools.ExecutionEvidence{Execution: "finished", Changes: "none", Recovery: "correct", Stage: "awaiting-config"}}, nil
			case 2:
				if finished.Load() == 0 {
					return tools.TaskStatus{Outcome: tools.TaskRunning, State: "queued"}, nil
				}
				return tools.TaskStatus{Outcome: tools.TaskSucceeded, Terminal: true, Value: map[string]bool{"published": true}}, nil
			}
			return tools.TaskStatus{}, errors.New("意外的任务核实")
		}
	})
	run := submitAgentTest(t, m, session, "follow-up", "部署站点")
	if _, err := m.Decide(m.ctx, waitingApproval(t, m, run.ID).ID, "approved"); err != nil {
		t.Fatal(err)
	}
	// 第一段以失败终态结清，模型拿回控制权并再次提议写操作。
	pending := func() *Approval {
		list, err := m.Approvals(context.Background())
		if err != nil {
			t.Fatal(err)
		}
		for i := range list {
			if list[i].RunID == run.ID && list[i].Status == "pending" {
				return &list[i]
			}
		}
		return nil
	}
	writes := func() []Operation {
		t.Helper()
		ops, err := m.Operations(context.Background(), run.ID)
		if err != nil {
			t.Fatal(err)
		}
		var result []Operation
		for _, op := range ops {
			if op.Capability.Name == "test_write" {
				result = append(result, op)
			}
		}
		return result
	}
	deadline := time.Now().Add(10 * time.Second)
	for pending() == nil {
		if time.Now().After(deadline) {
			current, _ := m.Get(context.Background(), run.ID)
			t.Fatalf("失败结清后模型未再次提议写操作：run=%+v ops=%+v", current, writes())
		}
		time.Sleep(5 * time.Millisecond)
	}
	first := writes()
	if len(first) == 0 || first[0].Status != "completed" || first[0].Error == nil || first[0].Error.Code != "website-task-awaiting-config" || first[0].Error.Evidence == nil || first[0].Task == nil || *first[0].Task != reference {
		t.Fatalf("等待补充配置未按失败＋证据结清：%+v", first)
	}
	if _, err := m.Decide(m.ctx, pending().ID, "approved"); err != nil {
		t.Fatal(err)
	}
	runtimeEventually(t, func() bool { return dispatches.Load() == 2 })
	finished.Store(1)
	got := runtimeFinished(t, m, run.ID)
	second := writes()
	if len(second) != 2 || second[1].Status != "completed" || second[1].Error != nil || second[1].Task == nil || *second[1].Task != reference {
		t.Fatalf("续跑未在可信终态结清：%+v", second)
	}
	if got.Status != StateSucceeded || got.Recovery != nil {
		t.Fatalf("续跑后的运行状态不符：%+v", got)
	}
}
