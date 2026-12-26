package sqlite

import (
	"elysian/server/internal/agent/harness/sessionstore"
	"errors"
	"path/filepath"
	"reflect"
	"testing"
	"time"
)

func TestCommitObserverOnlyPublishesConfirmedRuns(t *testing.T) {
	s, err := openStore(filepath.Join(t.TempDir(), "store.db"), time.Now)
	if err != nil {
		t.Fatal(err)
	}
	defer s.close()
	v := &Store{store: s, view: &view{store: s}}
	var events [][]string
	off := v.ObserveCommits(func(ids []string) { events = append(events, ids) })
	defer off()
	update := func(failure error) error {
		_, err := v.Update(t.Context(), "test", func(tx sessionstore.Tx) error {
			for _, id := range []string{"a", "b", "a"} {
				if err := tx.CancelUserInputs(t.Context(), id, "2026-12-26T00:00:00Z"); err != nil {
					return err
				}
			}
			return failure
		})
		return err
	}
	if err := update(nil); err != nil {
		t.Fatal(err)
	}
	select {
	case <-v.Commits():
	default:
		t.Fatal("任务监控未收到独立通知")
	}
	if update(errors.New("rollback")) == nil {
		t.Fatal("未回滚")
	}
	s.failAfterCommit = errors.New("unconfirmed")
	if update(nil) == nil {
		t.Fatal("提交未知应失败")
	}
	if !reflect.DeepEqual(events, [][]string{{"a", "b"}}) {
		t.Fatalf("观察者收到 %v", events)
	}
	select {
	case <-v.Commits():
		t.Fatal("回滚或未知提交不应通知")
	default:
	}
}
