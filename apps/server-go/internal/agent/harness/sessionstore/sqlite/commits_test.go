package sqlite

import (
	"context"
	"errors"
	"path/filepath"
	"testing"

	"elysian/server/internal/agent/harness/sessionstore"
)

func TestCommitNotifier(t *testing.T) {
	ctx := context.Background()
	failure := errors.New("injected")
	s, err := Open(Options{Path: filepath.Join(t.TempDir(), "runs.db"), Fault: func(stage, op string) error {
		if stage == op {
			return failure
		}
		return nil
	}})
	if err != nil {
		t.Fatal(err)
	}
	defer s.Close(ctx)
	var notifier sessionstore.CommitNotifier = s
	commits := notifier.Commits()
	if cap(commits) != 1 || commits == s.Changes() {
		t.Fatal("监控通知必须独立且合并")
	}
	update := func(op string) sessionstore.CommitState {
		t.Helper()
		receipt, err := s.Update(ctx, op, func(sessionstore.Tx) error {
			if len(commits) != 0 {
				t.Fatal("提交前唤醒了监控")
			}
			if op == "abort" {
				return failure
			}
			return nil
		})
		if (err == nil) != (receipt.State == sessionstore.Committed) {
			t.Fatalf("%s: %v %v", op, receipt, err)
		}
		return receipt.State
	}
	if update("abort") != sessionstore.NotCommitted || len(commits) != 0 {
		t.Fatal("回滚产生了通知")
	}
	if update("confirmed") != sessionstore.Committed || len(commits) != 1 {
		t.Fatal("缺少提交通知")
	}
	for i := 0; i < 20; i++ {
		if _, err := s.Update(ctx, "coalesce", func(sessionstore.Tx) error { return nil }); err != nil {
			t.Fatal(err)
		}
	}
	<-commits
	for _, op := range []string{"commit", "acknowledge", "rollback"} {
		if update(op) != sessionstore.CommitUnknown || len(commits) != 0 {
			t.Fatalf("%s 提交未知时产生了通知", op)
		}
	}
}
