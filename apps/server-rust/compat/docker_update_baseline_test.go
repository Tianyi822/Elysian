package docker

import (
	"context"
	"crypto/sha256"
	"encoding/hex"
	"encoding/json"
	"os"
	"path/filepath"
	"strings"
	"testing"

	"elysian/server/internal/config"
)

func TestRustAgentUpdateRecords(t *testing.T) {
	root := os.Getenv("ELYSIAN_GO_UPDATE_RECORDS")
	if root == "" {
		t.Skip("需要共享容器更新夹具目录")
	}
	identity := func(target, request string, pids int) (ContainerUpdateInput, string) {
		t.Helper()
		input := ContainerUpdateInput{ID: target, RequestID: request, PIDsLimit: &pids}
		raw, err := json.Marshal(ScopedContainerOperationInput("update/v1", input))
		if err != nil {
			t.Fatal(err)
		}
		hash := sha256.Sum256(raw)
		return input, hex.EncodeToString(hash[:])
	}
	switch os.Getenv("ELYSIAN_GO_UPDATE_PHASE") {
	case "write":
		input, digest := identity(strings.Repeat("b", 64), strings.Repeat("1", 64), 6)
		task := ContainerOperationTask{
			ID: operationID(input.RequestID), RequestID: input.RequestID, Target: input.ID,
			Digest: digest, State: "running", Stage: "dispatched",
			UpdatedAt: "2026-12-01T00:01:00Z", Result: json.RawMessage(`{"persisted":"Go"}`),
		}
		if err := config.AtomicJSON(filepath.Join(root, "go-running.json"), &task); err != nil {
			t.Fatal(err)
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
		for _, sample := range []struct {
			request, state, stage, code string
			pids                        int
		}{
			{"d", "succeeded", "completed", "", 0},
			{"e", "unknown", "dispatched", "docker-container-update-unknown", 20},
			{"f", "failed", "not-accepted", "docker-operation-not-accepted", 5},
		} {
			input, digest := identity(strings.Repeat("a", 64), strings.Repeat(sample.request, 64), sample.pids)
			task, err := facade.SubmitUpdate(t.Context(), input)
			if err != nil || task.Digest != digest || task.Target != input.ID ||
				task.ID != operationID(input.RequestID) || task.State != sample.state ||
				task.Stage != sample.stage || task.ErrorCode != sample.code {
				t.Fatalf("回读 Rust 更新回执 %s: %+v (%v)", sample.request, task, err)
			}
			if sample.state == "succeeded" {
				var receipt containerUpdateResult
				if json.Unmarshal(task.Result, &receipt) != nil || receipt.WarningCount != 1 ||
					receipt.Changes["pidsLimit"].To != float64(0) {
					t.Fatalf("PID 回执无效：%s", task.Result)
				}
			}
			if sample.state == "unknown" && (task.Resolution == nil ||
				task.Resolution.Decision != "confirmed-stopped") {
				t.Fatalf("管理员核实证据缺失：%+v", task)
			}
			changed := 13
			input.PIDsLimit = &changed
			if _, err := facade.SubmitUpdate(t.Context(), input); err == nil {
				t.Fatal("修改参数后复用了原请求编号")
			}
		}
	default:
		t.Fatal("缺少容器更新夹具方向")
	}
}
