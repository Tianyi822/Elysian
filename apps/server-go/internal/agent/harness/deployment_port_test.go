package harness

import (
	"context"
	"encoding/json"
	"strconv"
	"strings"
	"sync/atomic"
	"testing"

	"elysian/server/internal/agent/harness/model"
)

type deploymentTestPorts struct {
	Port     int `json:"port"`
	HostPort int `json:"hostPort"`
}

func TestDeploymentPortAnswerResumesOriginalRunBeforeFirstWrite(t *testing.T) {
	ctx := context.Background()
	const question = `{"questions":[{"id":"host-port","header":"宿主端口","question":"应将服务映射到哪个宿主端口？","options":[{"id":"default","label":"3306","description":"使用惯用的宿主端口"},{"id":"delegate","label":"由 Agent 选择","description":"选择一个可用的宿主端口"}]}]}`
	want := deploymentTestPorts{Port: 3306, HostPort: 33060}
	var writes atomic.Int32
	catalog := &operationCatalog{execute: func(_ context.Context, op Operation) (CapabilityResult, error) {
		writes.Add(1)
		var ports deploymentTestPorts
		if err := json.Unmarshal([]byte(op.ArgumentsJSON), &ports); err != nil || ports != want {
			t.Errorf("派发端口 = %+v，期望 %+v，错误：%v", ports, want, err)
		}
		return CapabilityResult{Value: json.RawMessage(`{"deployed":true}`)}, nil
	}}
	var firstSystem string
	m, session, _ := agentManager(t, func(_ context.Context, _ model.Profile, r model.Request) (model.Response, error) {
		if r.ToolChoice == "store_working_memory" {
			return memoryReply(r), nil
		}
		system := r.Messages[0].Content
		if firstSystem == "" {
			firstSystem = system
			if !strings.Contains(system, "宿主端口仍待决定") || !contains(toolNames(r), userInputTool) {
				t.Error("首次模型请求缺少端口规则或澄清工具")
			}
			return userInputReply(question), nil
		}
		if system != firstSystem {
			t.Error("澄清恢复或工具加载改变了 system 前缀")
		}
		if missingOperationTools(r, "test_write") {
			return searchReply("test_write"), nil
		}
		var hostPort int
		for _, message := range r.Messages {
			if message.Role != "tool" {
				continue
			}
			var receipt struct {
				Result struct {
					Answers  map[string]UserInputAnswer `json:"answers"`
					Deployed bool                       `json:"deployed"`
				} `json:"result"`
			}
			if json.Unmarshal([]byte(message.Content), &receipt) != nil {
				continue
			}
			if receipt.Result.Deployed {
				return finalReply("已按确认的端口部署"), nil
			}
			if answer, ok := receipt.Result.Answers["host-port"]; ok {
				var err error
				if hostPort, err = strconv.Atoi(answer.Text); err != nil {
					return model.Response{}, err
				}
			}
		}
		if hostPort == 0 {
			t.Error("原 Run 恢复时未收到用户的宿主端口")
			return finalReply("缺少宿主端口"), nil
		}
		reply := toolReply("test_write")
		reply.ToolCalls[0].Arguments, _ = json.Marshal(deploymentTestPorts{Port: 3306, HostPort: hostPort})
		return reply, nil
	}, func(d *Deps) {
		d.Catalog = catalog
		d.LegacyAgentPolicies = false
	})
	approveEnvironment(t, m, session)
	run := submitAgentTest(t, m, session, "deployment-port", "部署服务，容器监听 3306，访问范围选 any-host")
	pending := waitUserInput(t, m, run.ID)
	if ops, err := m.Operations(ctx, run.ID); err != nil || len(ops) != 0 || writes.Load() != 0 {
		t.Fatalf("等待端口回答时已提议或派发业务操作：%+v %v", ops, err)
	}
	receipt, err := m.AnswerUserInput(ctx, run.ID, pending.ID, AnswerUserInput{
		RequestID: "deployment-port-answer",
		Answers:   map[string]UserInputAnswer{"host-port": {Text: "33060"}},
	})
	if err != nil || receipt.Run.ID != run.ID {
		t.Fatalf("原 Run 未收到回答：%+v %v", receipt, err)
	}
	approval := waitingApproval(t, m, run.ID)
	var ports deploymentTestPorts
	if err := json.Unmarshal([]byte(approval.Operation.ArgumentsJSON), &ports); err != nil || ports != want || writes.Load() != 0 {
		t.Fatalf("首次部署审批参数或顺序错误：ports=%+v writes=%d err=%v", ports, writes.Load(), err)
	}
	if _, err := m.Decide(ctx, approval.ID, "approved"); err != nil {
		t.Fatal(err)
	}
	if finished := runtimeFinished(t, m, run.ID); finished.Status != StateSucceeded || writes.Load() != 1 {
		t.Fatalf("原 Run 未完成一次部署：status=%s writes=%d error=%+v", finished.Status, writes.Load(), finished.Error)
	}
}

func TestWorkflowDeploymentWithoutHostPortStopsBeforeWrite(t *testing.T) {
	const blocked = `{"blocked":true}`
	input := `{"networkScope":"any-host","port":3306}`
	schema := `{"type":"object","required":["blocked"],"additionalProperties":false,"properties":{"blocked":{"type":"boolean"}}}`
	steps := []WorkflowStepDefinition{{ID: "deploy", Kind: "agent", Instruction: "按输入部署服务", Input: WorkflowBinding{LiteralJSON: &input}, OutputSchemaJSON: schema, Finish: &WorkflowBinding{Step: &WorkflowOutputBinding{StepID: "deploy", Pointer: ""}}}}
	var writes atomic.Int32
	m, session, _ := agentManager(t, func(_ context.Context, _ model.Profile, r model.Request) (model.Response, error) {
		switch r.ToolChoice {
		case "store_working_memory":
			return memoryReply(r), nil
		case "workflow_finish":
			if !strings.Contains(allRequestText(r), "缺少宿主端口") {
				t.Error("收尾请求未携带部署阻塞原因")
			}
			return workflowFinishReply(blocked), nil
		default:
			system := r.Messages[0].Content
			if !strings.Contains(system, "停在相关写入前") || strings.Contains(system, userInputTool) || contains(toolNames(r), userInputTool) {
				t.Errorf("工作流的非交互澄清提示有误：%s", system)
			}
			if missingOperationTools(r, "test_write") {
				return searchReply("test_write"), nil
			}
			return finalReply("缺少宿主端口，部署尚未提交"), nil
		}
	}, func(d *Deps) {
		d.Catalog = &operationCatalog{execute: func(_ context.Context, _ Operation) (CapabilityResult, error) {
			writes.Add(1)
			return CapabilityResult{Value: json.RawMessage(`{"deployed":true}`)}, nil
		}}
	})
	approveEnvironment(t, m, session)
	w := startWorkflowAgentTest(t, m, session, steps)
	if finished := workflowAgentSettled(t, m, w.ID); finished.Status != StateSucceeded || finished.OutputJSON != blocked || writes.Load() != 0 {
		t.Fatalf("工作流未返回阻塞结果或执行了写入：status=%s output=%s writes=%d", finished.Status, finished.OutputJSON, writes.Load())
	}
}
