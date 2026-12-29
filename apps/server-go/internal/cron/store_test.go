package cron

import (
	"errors"
	"fmt"
	"os"
	"path/filepath"
	"testing"
	"time"

	"elysian/server/internal/contract"
)

func openTestStore(t *testing.T, clock *time.Time) (*Store, string) {
	t.Helper()
	dir := t.TempDir()
	dbPath := filepath.Join(dir, "cron.sqlite")
	logsDir := filepath.Join(dir, "logs")
	nowFn := func() time.Time { return *clock }
	store, err := OpenStore(dbPath, logsDir, nowFn)
	if err != nil {
		t.Fatalf("OpenStore failed: %v", err)
	}
	t.Cleanup(func() { _ = store.Close() })
	return store, logsDir
}

func sampleStoredJob(id string, now time.Time) StoredJob {
	ts := formatTimestamp(now)
	return StoredJob{
		ID:             id,
		Name:           "测试任务",
		Description:    "备份检查",
		Enabled:        true,
		Schedule:       "0 3 * * *",
		Payload:        contract.CronPayload{Mode: "inline", Runtime: "bash", Content: "echo ok"},
		RunAs:          "root",
		WorkingDir:     "",
		TimeoutSeconds: 600,
		OverlapPolicy:  "skip",
		Env: []StoredEnv{
			{Key: "TOKEN", Value: "super-secret-123", Secret: true},
			{Key: "MODE", Value: "prod", Secret: false},
		},
		CreatedAt: ts,
		UpdatedAt: ts,
	}
}

func TestStoreCRUDAndOptimisticLock(t *testing.T) {
	now := time.Date(2026, 12, 28, 10, 0, 0, 0, time.UTC)
	store, _ := openTestStore(t, &now)

	dbInfo, err := os.Stat(store.dbPath)
	if err != nil {
		t.Fatalf("stat db: %v", err)
	}
	if perm := dbInfo.Mode().Perm(); perm != 0o600 {
		t.Fatalf("db perm = %o, want 0600", perm)
	}

	job := sampleStoredJob("11111111-1111-4111-8111-111111111111", now)
	if err := store.CreateJob(job); err != nil {
		t.Fatalf("CreateJob failed: %v", err)
	}

	got, ok, err := store.GetJob(job.ID)
	if err != nil || !ok {
		t.Fatalf("GetJob failed: ok=%v err=%v", ok, err)
	}
	if got.Name != job.Name || len(got.Env) != 2 || got.Env[0].Value != "super-secret-123" {
		t.Fatalf("unexpected stored job: %+v", got)
	}

	// Projection must redact secret values and set HasValue=true.
	nextAt := formatTimestamp(now.Add(time.Hour))
	proj := ToContractJob(got, &nextAt, nil)
	if proj.Env[0].Value != nil || !proj.Env[0].Secret || !proj.Env[0].HasValue {
		t.Fatalf("secret env not redacted properly: %+v", proj.Env[0])
	}
	if proj.Env[1].Value == nil || *proj.Env[1].Value != "prod" || proj.Env[1].Secret {
		t.Fatalf("plain env projection wrong: %+v", proj.Env[1])
	}

	// Optimistic lock mismatch must return conflict.
	now = now.Add(time.Minute)
	updated := got
	updated.Name = "已更新"
	updated.UpdatedAt = formatTimestamp(now)
	if err := store.UpdateJob(updated, "2000-01-01T00:00:00.000000Z"); !errors.Is(err, ErrConflict) {
		t.Fatalf("expected ErrConflict, got %v", err)
	}

	if err := store.UpdateJob(updated, got.UpdatedAt); err != nil {
		t.Fatalf("UpdateJob failed: %v", err)
	}

	// SetEnabled updates enabled flag and timestamp.
	now = now.Add(time.Minute)
	toggled, err := store.SetEnabled(job.ID, false, formatTimestamp(now))
	if err != nil {
		t.Fatalf("SetEnabled failed: %v", err)
	}
	if toggled.Enabled {
		t.Fatal("expected Enabled=false")
	}

	list, err := store.ListJobs()
	if err != nil || len(list) != 1 {
		t.Fatalf("ListJobs failed: len=%d err=%v", len(list), err)
	}

	if err := store.DeleteJob(job.ID); err != nil {
		t.Fatalf("DeleteJob failed: %v", err)
	}
	_, ok, err = store.GetJob(job.ID)
	if err != nil || ok {
		t.Fatalf("expected deleted job gone, ok=%v err=%v", ok, err)
	}
}

func TestStoreRecoverInterrupted(t *testing.T) {
	now := time.Date(2026, 12, 28, 10, 0, 0, 0, time.UTC)
	store, _ := openTestStore(t, &now)
	job := sampleStoredJob("22222222-2222-4222-8222-222222222222", now)
	if err := store.CreateJob(job); err != nil {
		t.Fatal(err)
	}

	run := StoredRun{
		ID:        "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa",
		JobID:     job.ID,
		Trigger:   "scheduled",
		Status:    "running",
		StartedAt: formatTimestamp(now),
	}
	if _, _, err := store.CreateRun(run, ""); err != nil {
		t.Fatal(err)
	}
	running, err := store.HasRunningRun(job.ID)
	if err != nil || !running {
		t.Fatalf("expected running=true, got %v err=%v", running, err)
	}

	now = now.Add(30 * time.Second)
	count, err := store.RecoverInterrupted()
	if err != nil || count != 1 {
		t.Fatalf("RecoverInterrupted count=%d err=%v, want 1", count, err)
	}

	got, ok, err := store.GetRun(job.ID, run.ID)
	if err != nil || !ok {
		t.Fatalf("GetRun failed: ok=%v err=%v", ok, err)
	}
	if got.Status != "interrupted" {
		t.Fatalf("status = %q, want interrupted", got.Status)
	}
	if got.ErrorSummary == nil || *got.ErrorSummary != "面板重启，执行中断" {
		t.Fatalf("errorSummary = %v, want 面板重启，执行中断", got.ErrorSummary)
	}
	if got.DurationMs == nil || *got.DurationMs != 30000 {
		t.Fatalf("durationMs = %v, want 30000", got.DurationMs)
	}
	running, err = store.HasRunningRun(job.ID)
	if err != nil || running {
		t.Fatalf("expected running=false after recovery, got %v err=%v", running, err)
	}
}

func TestStoreCreateRunIdempotency(t *testing.T) {
	now := time.Date(2026, 12, 28, 10, 0, 0, 0, time.UTC)
	store, _ := openTestStore(t, &now)
	job := sampleStoredJob("33333333-3333-4333-8333-333333333333", now)
	if err := store.CreateJob(job); err != nil {
		t.Fatal(err)
	}

	firstRun := StoredRun{
		ID:        "bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbbb",
		JobID:     job.ID,
		Trigger:   "agent",
		Status:    "running",
		StartedAt: formatTimestamp(now),
	}
	created, dedup, err := store.CreateRun(firstRun, "req-123")
	if err != nil || dedup {
		t.Fatalf("first CreateRun failed: dedup=%v err=%v", dedup, err)
	}
	if created.ID != firstRun.ID {
		t.Fatalf("created.ID = %q, want %q", created.ID, firstRun.ID)
	}

	// Same requestId within TTL must return the original run without inserting a duplicate row.
	secondAttempt := StoredRun{
		ID:        "cccccccc-cccc-4ccc-8ccc-cccccccccccc",
		JobID:     job.ID,
		Trigger:   "agent",
		Status:    "running",
		StartedAt: formatTimestamp(now.Add(5 * time.Second)),
	}
	replayed, dedup, err := store.CreateRun(secondAttempt, "req-123")
	if err != nil || !dedup {
		t.Fatalf("second CreateRun expected dedup=true, got dedup=%v err=%v", dedup, err)
	}
	if replayed.ID != firstRun.ID {
		t.Fatalf("replayed.ID = %q, want %q", replayed.ID, firstRun.ID)
	}

	runs, err := store.ListRuns(job.ID, 20)
	if err != nil || len(runs) != 1 {
		t.Fatalf("expected exactly 1 run row, got %d err=%v", len(runs), err)
	}
}

func TestStorePruneRunsAndLogFiles(t *testing.T) {
	base := time.Date(2026, 12, 28, 12, 0, 0, 0, time.UTC)
	now := base
	store, logsDir := openTestStore(t, &now)
	job := sampleStoredJob("44444444-4444-4444-8444-444444444444", now)
	if err := store.CreateJob(job); err != nil {
		t.Fatal(err)
	}

	jobLogDir := filepath.Join(logsDir, job.ID)
	if err := os.MkdirAll(jobLogDir, 0o700); err != nil {
		t.Fatal(err)
	}

	createFinishedRun := func(id string, started time.Time) {
		t.Helper()
		fin := formatTimestamp(started.Add(time.Second))
		dur := int64(1000)
		code := 0
		r := StoredRun{
			ID:           id,
			JobID:        job.ID,
			Trigger:      "scheduled",
			Status:       "succeeded",
			StartedAt:    formatTimestamp(started),
			FinishedAt:   &fin,
			DurationMs:   &dur,
			ExitCode:     &code,
			LogBytes:     4,
			LogTruncated: false,
		}
		if _, _, err := store.CreateRun(r, ""); err != nil {
			t.Fatal(err)
		}
		if err := os.WriteFile(filepath.Join(jobLogDir, id+".log"), []byte("ok\n"), 0o600); err != nil {
			t.Fatal(err)
		}
	}

	// Create 55 recent runs; newest 50 should remain.
	for i := 0; i < 55; i++ {
		id := fmt.Sprintf("run-%02d", i)
		createFinishedRun(id, base.Add(-time.Duration(55-i)*time.Minute))
	}
	// Also create 2 runs older than 30 days.
	createFinishedRun("old-01", base.Add(-31*24*time.Hour))
	createFinishedRun("old-02", base.Add(-35*24*time.Hour))

	if err := store.PruneRuns(job.ID); err != nil {
		t.Fatalf("PruneRuns failed: %v", err)
	}

	runs, err := store.ListRuns(job.ID, 50)
	if err != nil {
		t.Fatalf("ListRuns failed: %v", err)
	}
	if len(runs) != 50 {
		t.Fatalf("expected 50 runs after prune, got %d", len(runs))
	}
	// Verify oldest recent runs (run-00..run-04) and expired runs (old-01, old-02) are deleted from DB and disk.
	for _, removedID := range []string{"run-00", "run-04", "old-01", "old-02"} {
		if _, ok, _ := store.GetRun(job.ID, removedID); ok {
			t.Fatalf("expected %s pruned from DB", removedID)
		}
		if _, err := os.Stat(filepath.Join(jobLogDir, removedID+".log")); !os.IsNotExist(err) {
			t.Fatalf("expected %s.log removed, err=%v", removedID, err)
		}
	}
	// Verify newest run survives on DB and disk.
	if _, ok, _ := store.GetRun(job.ID, "run-54"); !ok {
		t.Fatal("expected run-54 kept")
	}
	if _, err := os.Stat(filepath.Join(jobLogDir, "run-54.log")); err != nil {
		t.Fatalf("expected run-54.log kept, err=%v", err)
	}
}

func TestDailyMaintenanceAfterLastJobDeleted(t *testing.T) {
	now := time.Date(2026, 12, 28, 10, 0, 0, 0, time.UTC)
	store, _ := openTestStore(t, &now)
	job := sampleStoredJob("job", now)
	if err := store.CreateJob(job); err != nil {
		t.Fatal(err)
	}
	if _, _, err := store.CreateRun(StoredRun{JobID: job.ID, ID: "one", Status: "succeeded", Trigger: "manual"}, "request"); err != nil {
		t.Fatal(err)
	}
	if err := store.DeleteJob(job.ID); err != nil {
		t.Fatal(err)
	}
	sched := NewScheduler(store, nil, nil, SchedulerOptions{})
	now = now.Add(RequestDedupTTL - time.Microsecond)
	for _, want := range []int{1, 0} {
		sched.pruneAllJobs()
		var n int
		if err := store.db.QueryRow("SELECT count(*) FROM cron_run_requests").Scan(&n); err != nil || n != want {
			t.Fatalf("有效标识应为 %d，实际 %d：%v", want, n, err)
		}
		now = now.Add(time.Microsecond)
	}
}

func TestLogCleanupCommitAndRetry(t *testing.T) {
	for _, deleting := range []bool{true, false} {
		t.Run(fmt.Sprintf("删除任务=%t", deleting), func(t *testing.T) {
			now := time.Date(2026, 12, 28, 10, 0, 0, 0, time.UTC)
			store, root := openTestStore(t, &now)
			job := sampleStoredJob("cleanup", now)
			if err := store.CreateJob(job); err != nil {
				t.Fatal(err)
			}
			dir := filepath.Join(root, job.ID)
			blocked := filepath.Join(dir, "one.log")
			if err := os.MkdirAll(blocked, 0700); err != nil {
				t.Fatal(err)
			}
			for _, name := range []string{"one.log/unknown", "two.log", "unowned.log"} {
				if err := os.WriteFile(filepath.Join(dir, name), []byte("abc"), 0600); err != nil {
					t.Fatal(err)
				}
			}
			for _, id := range []string{"one", "two"} {
				if _, _, err := store.CreateRun(StoredRun{JobID: job.ID, ID: id, Status: "succeeded", Trigger: "manual", StartedAt: formatTimestamp(now.Add(-31 * 24 * time.Hour))}, ""); err != nil {
					t.Fatal(err)
				}
			}
			mutate := func() error {
				if deleting {
					return store.DeleteJob(job.ID)
				}
				return store.PruneRuns(job.ID)
			}
			if _, err := store.db.Exec("CREATE TRIGGER abort_cleanup AFTER DELETE ON cron_runs BEGIN SELECT RAISE(ABORT,'rollback'); END"); err != nil {
				t.Fatal(err)
			}
			if err := mutate(); err == nil {
				t.Fatal("应当回滚")
			}
			if _, err := os.Stat(filepath.Join(dir, "two.log")); err != nil {
				t.Fatal("回滚不应删除日志", err)
			}
			if _, err := store.db.Exec("DROP TRIGGER abort_cleanup"); err != nil {
				t.Fatal(err)
			}
			if err := mutate(); err != nil {
				t.Fatal("已提交的操作被误报为失败", err)
			}
			if _, err := os.Stat(filepath.Join(dir, "unowned.log")); err != nil {
				t.Fatal("未登记文件不应被移除", err)
			}
			if _, err := os.Stat(filepath.Join(dir, "two.log")); !os.IsNotExist(err) {
				t.Fatal("其他登记日志应已移除", err)
			}
			if err := os.Rename(blocked, blocked+".bak"); err != nil {
				t.Fatal(err)
			}
			if err := os.WriteFile(blocked, []byte("abc"), 0600); err != nil {
				t.Fatal(err)
			}
			if err := store.Close(); err != nil {
				t.Fatal(err)
			}
			reopened, err := OpenStore(store.dbPath, root, store.now)
			if err != nil {
				t.Fatal(err)
			}
			defer reopened.Close()
			if _, err := os.Stat(blocked); !os.IsNotExist(err) {
				t.Fatal("重启未重试", err)
			}
			var n int
			if err := reopened.db.QueryRow("SELECT count(*) FROM cron_log_cleanup").Scan(&n); err != nil || n != 0 {
				t.Fatalf("遗留记录 %d：%v", n, err)
			}
		})
	}
}
