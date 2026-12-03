package docker

import (
	"context"
	"encoding/json"
	"os"
	"path/filepath"
	"strings"
	"testing"

	"elysian/server/internal/config"
)

func TestRustAgentServiceRecords(t *testing.T) {
	root := os.Getenv("ELYSIAN_GO_SERVICE_RECORDS")
	if root == "" {
		t.Skip("需要共享服务容器账本夹具目录")
	}
	inputFor := func(name, digit string) AgentServiceCreateInput {
		return AgentServiceCreateInput{
			Name: name, Image: "local/service:1@sha256:" + strings.Repeat("a", 64),
			RequestID: strings.Repeat(digit, 64), ResourceTier: "small", NetworkScope: "any-host",
			Port: 80, HostPort: 18080, Credentials: []string{"TOKEN"}, Volumes: []string{"/data"},
			Env: []string{"NOTE=<测试>&"},
		}
	}
	switch os.Getenv("ELYSIAN_GO_SERVICE_PHASE") {
	case "write":
		input := inputFor("old-service", "7")
		task := ContainerOperationTask{
			ID: operationID(input.RequestID), RequestID: input.RequestID, Target: "name:" + input.Name,
			Digest: serviceCreateDigest(input), State: "running", Stage: "dispatched",
			UpdatedAt: "2026-12-01T00:01:00Z", Result: json.RawMessage(`{"persisted":"Go"}`),
			AttemptedVolumes: []string{agentVolumePrefix + "0-" + input.RequestID},
		}
		for name, value := range map[string]any{"go-input.json": input, "go-task.json": task} {
			if err := config.AtomicJSON(filepath.Join(root, name), value); err != nil {
				t.Fatal(err)
			}
		}
	case "read":
		engine := newFakeEngine(func(engineCall) (int, string, bool) {
			t.Error("回滚读取账本时访问了 Docker")
			return 500, "{}", true
		})
		facade := &AgentFacade{
			service: newService(engine, nil), operationRoot: filepath.Join(root, "rust"),
			authorize: func(context.Context) error { return nil },
		}
		input := inputFor("service", "1")
		task, err := facade.SubmitService(t.Context(), input)
		if err != nil || task.Digest != serviceCreateDigest(input) || task.State != "succeeded" ||
			task.Target != "name:service" || len(task.AttemptedVolumes) != 1 ||
			len(AgentOperationReceipt(task).AttemptedVolumes) != 0 {
			t.Fatalf("读取 Rust 服务容器回执失败：%v", err)
		}
		record, err := newAgentCredentialStore(filepath.Join(root, "rust-credentials.json")).find("service")
		if err != nil || record == nil || record.ContainerID != strings.Repeat("a", 64) ||
			len(record.VolumeNames) != 1 || task.AttemptedVolumes[0] != record.VolumeNames[0] ||
			len(record.Credentials["TOKEN"]) != 48 || strings.Contains(string(task.Result), record.Credentials["TOKEN"]) {
			t.Fatal("读取 Rust 凭据登记失败，或原始回执包含凭据值")
		}
		input.Env = []string{}
		if _, err := facade.SubmitService(t.Context(), input); err == nil {
			t.Fatal("修改参数后复用了原请求编号")
		}
		for _, want := range []struct{ name, digit, state, stage, code string }{
			{"broken", "2", "failed", "dispatched", "docker-container-create-rolled-back"},
			{"foreign", "3", "unknown", "dispatched", "docker-container-operation-unknown"},
			{"ambiguous", "4", "unknown", "dispatched", "docker-container-operation-unknown"},
			{"ambiguous", "5", "failed", "not-accepted", "docker-operation-not-accepted"},
			{"old-service", "7", "unknown", "dispatched", "docker-container-operation-interrupted"},
			{"capacity", "8", "failed", "preflight-rejected", "docker-resource-insufficient"},
		} {
			input := inputFor(want.name, want.digit)
			got, err := facade.SubmitService(t.Context(), input)
			if err != nil || got.Digest != serviceCreateDigest(input) || got.State != want.state ||
				got.Stage != want.stage || got.ErrorCode != want.code {
				t.Fatalf("读取 %s 的 Rust 账本失败：state=%s stage=%s code=%s (%v)", want.name, got.State, got.Stage, got.ErrorCode, err)
			}
			if want.digit == "4" && (got.Resolution == nil || got.Resolution.Decision != "confirmed-stopped" || containerOperationBlocks(got)) {
				t.Fatal("冻结 Go 回滚未识别 Rust 写入的管理员核实")
			}
		}
	default:
		t.Fatal("缺少服务容器夹具方向")
	}
}
