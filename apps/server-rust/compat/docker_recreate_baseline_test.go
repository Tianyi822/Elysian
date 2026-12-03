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

func TestRustAgentRecreateRecords(t *testing.T) {
	root := os.Getenv("ELYSIAN_GO_RECREATE_RECORDS")
	if root == "" {
		t.Skip("需要共享容器重建夹具目录")
	}
	digest := func(input RecreateInput) string {
		t.Helper()
		raw, err := json.Marshal(RecreateOperationIdentity(input))
		if err != nil {
			t.Fatal(err)
		}
		sum := sha256.Sum256(raw)
		return hex.EncodeToString(sum[:])
	}
	switch os.Getenv("ELYSIAN_GO_RECREATE_PHASE") {
	case "write":
		input := RecreateInput{
			ID: strings.Repeat("e", 64), PlanID: strings.Repeat("1", 64),
			Revision: strings.Repeat("2", 64), RequestID: strings.Repeat("f", 64),
		}
		task := ContainerOperationTask{
			ID: operationID(input.RequestID), RequestID: input.RequestID, Target: input.ID,
			Digest: digest(input), State: "running", Stage: "recreate-switching",
			UpdatedAt: "2026-12-01T00:01:00Z",
			Recreate: &RecreateRecord{
				Name: "sample-go", CandidateName: "ely-recreate-" + input.PlanID[:24],
				BackupName: "ely-backup-" + input.PlanID[:24], Running: true,
				RestartPolicy: json.RawMessage(`{"Name":"no","MaximumRetryCount":0}`),
				Changes:       []RecreateChange{{Field: "环境变量 MODE", After: "修改"}},
			},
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
		var input RecreateInput
		raw, err := os.ReadFile(filepath.Join(root, "rust-input.json"))
		if err != nil {
			t.Fatal(err)
		}
		if err := json.Unmarshal(raw, &input); err != nil {
			t.Fatal(err)
		}
		task, err := facade.SubmitAgentRecreate(t.Context(), input, "rollback")
		if err != nil || task.ID != operationID(input.RequestID) || task.Target != input.ID ||
			task.Digest != digest(input) || task.State != "succeeded" || task.Stage != "completed" ||
			task.Recreate == nil || task.Recreate.CandidateID != strings.Repeat("b", 64) {
			t.Fatalf("回读 Rust 重建回执：%+v (%v)", task, err)
		}
		var receipt map[string]any
		if json.Unmarshal(task.Result, &receipt) != nil || receipt["containerId"] != task.Recreate.CandidateID {
			t.Fatalf("重建结果无效：%s", task.Result)
		}
		input.Revision = strings.Repeat("a", 64)
		if _, err := facade.SubmitAgentRecreate(t.Context(), input, "rollback"); err == nil {
			t.Fatal("修改预览版本后复用了原请求编号")
		}
	default:
		t.Fatal("缺少容器重建夹具方向")
	}
}
