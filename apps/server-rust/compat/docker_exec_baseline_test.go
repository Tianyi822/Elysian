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

func TestRustAgentExecRecords(t *testing.T) {
	root := os.Getenv("ELYSIAN_GO_EXEC_RECORDS")
	if root == "" {
		t.Skip("需要共享容器执行夹具目录")
	}
	digest := func(input any) string {
		t.Helper()
		raw, err := json.Marshal(input)
		if err != nil {
			t.Fatal(err)
		}
		sum := sha256.Sum256(raw)
		return hex.EncodeToString(sum[:])
	}
	switch os.Getenv("ELYSIAN_GO_EXEC_PHASE") {
	case "write":
		type change struct {
			Action           string `json:"action"`
			Name             string `json:"name"`
			ExpectedRevision string `json:"expectedRevision"`
			Charset          string `json:"charset,omitempty"`
		}
		input := struct {
			ContainerExecInput
			DatabaseChange *change `json:"databaseChange,omitempty"`
		}{
			ContainerExecInput: ContainerExecInput{ID: strings.Repeat("c", 64), RequestID: strings.Repeat("3", 64)},
			DatabaseChange:     &change{"create", "fixture", "frozen", "utf8mb4"},
		}
		task := ContainerOperationTask{
			ID: operationID(input.RequestID), RequestID: input.RequestID, Target: input.ID,
			Digest: digest(input), State: "running", Stage: "exec-start-dispatched",
			UpdatedAt: "2026-12-01T00:01:00Z", ExecID: strings.Repeat("d", 64),
			ExecObservedRunning: true, Result: json.RawMessage(`{"persisted":"Go"}`),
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
		input := ContainerExecInput{
			ID: strings.Repeat("a", 64), RequestID: strings.Repeat("1", 64),
			Argv: []string{"printf", "<fixture>&"}, Workdir: "/srv",
		}
		task, err := facade.SubmitExec(t.Context(), input)
		if err != nil || task.Digest != digest(ScopedContainerOperationInput("exec/v4", input)) ||
			task.Target != input.ID || task.State != "succeeded" || task.ExecID != strings.Repeat("b", 64) {
			t.Fatalf("回读 Rust 容器执行回执：%+v (%v)", task, err)
		}
		var value map[string]any
		if json.Unmarshal(task.Result, &value) != nil || value["stdout"] != "[REDACTED]" || value["stderr"] != "notice" {
			t.Fatalf("回执格式错误：%s", task.Result)
		}
		input.RequestID = strings.Repeat("2", 64)
		task, err = facade.SubmitExec(t.Context(), input)
		if err != nil || !validContainerObservation(task) || task.Observation.ExitCode != 17 ||
			task.Resolution == nil || task.Resolution.Decision != "confirmed-stopped" || len(task.Result) != 0 {
			t.Fatalf("回读 Rust 容器执行核实证据：%+v (%v)", task, err)
		}
		input.Argv[1] = "changed"
		if _, err := facade.SubmitExec(t.Context(), input); err == nil {
			t.Fatal("修改参数后复用了原请求编号")
		}
		input.RequestID, input.Argv[1] = strings.Repeat("4", 64), "<fixture>&"
		task, err = facade.SubmitExec(t.Context(), input)
		if err != nil || !validContainerObservation(task) || task.Observation.ExitCode != 0 ||
			task.Resolution != nil || containerOperationBlocks(task) || len(task.Result) != 0 {
			t.Fatalf("回读 Rust 零退出状态证据：%+v (%v)", task, err)
		}
	default:
		t.Fatal("缺少容器执行夹具方向")
	}
}
