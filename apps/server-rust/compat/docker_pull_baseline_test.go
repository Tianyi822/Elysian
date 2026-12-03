package docker

import (
	"context"
	"os"
	"path/filepath"
	"strings"
	"testing"

	"elysian/server/internal/config"
)

func TestRustAgentPullRecords(t *testing.T) {
	root := os.Getenv("ELYSIAN_GO_PULL_RECORDS")
	if root == "" {
		t.Skip("需要共享镜像任务夹具目录")
	}
	ctx := context.Background()
	switch os.Getenv("ELYSIAN_GO_PULL_PHASE") {
	case "write":
		request := strings.Repeat("e", 64)
		current, total := 1.0, 10.0
		task := AgentPullTask{
			ID: pullTaskID(request), RequestID: request, ImageRef: "go:1",
			State: "running", CreatedAt: "2026-12-01T00:00:00Z", UpdatedAt: "2026-12-01T00:01:00Z",
			Progress: &imagePullProgress{Phase: "downloading", LayerID: "layer", CurrentBytes: &current, TotalBytes: &total},
		}
		if err := config.AtomicJSON(filepath.Join(root, "go-running.json"), &task); err != nil {
			t.Fatal(err)
		}
	case "read":
		engine := newFakeEngine(func(engineCall) (int, string, bool) {
			t.Error("读取回滚记录时派发了 Docker 操作")
			return 500, "{}", true
		})
		facade := &AgentFacade{
			service: newService(engine, nil), taskRoot: filepath.Join(root, "rust-records"),
			authorize: func(context.Context) error { return nil },
		}
		for _, expected := range []struct{ requestChar, image, state, code string }{
			{"a", "rejected:1", "failed", "docker-pull-failed"},
			{"b", "alpine:3", "succeeded", ""},
			{"c", "slow:1", "unknown", "docker-pull-unknown"},
			{"e", "go:1", "unknown", "docker-pull-interrupted"},
		} {
			request := strings.Repeat(expected.requestChar, 64)
			task, err := facade.LookupPull(ctx, request)
			if err != nil || task.ID != pullTaskID(request) || task.ImageRef != expected.image ||
				task.State != expected.state || task.ErrorCode != expected.code {
				t.Fatalf("回读任务 %s: %+v (%v)", expected.image, task, err)
			}
			if task.State == "succeeded" && (task.Image == nil || task.Image.Name != "alpine" || task.Image.Tag != "3") {
				t.Fatalf("镜像终态回执无效: %+v", task.Image)
			}
			if expected.requestChar == "e" && (task.Progress == nil || task.Progress.CurrentBytes == nil ||
				*task.Progress.CurrentBytes != 1 || task.UpdatedAt != "2026-12-01T00:01:00Z") {
				t.Fatalf("历史进度被更改: %+v", task)
			}
		}
		if _, err := facade.Pull(ctx, "redis:7", strings.Repeat("f", 64)); err == nil {
			t.Fatal("回滚后的未知任务保护未生效")
		}
	default:
		t.Fatal("缺少镜像任务夹具方向")
	}
}
