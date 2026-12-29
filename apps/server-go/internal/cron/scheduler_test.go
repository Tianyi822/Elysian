package cron

import (
	"context"
	"os"
	"path/filepath"
	"strings"
	"sync"
	"sync/atomic"
	"testing"
	"time"

	"elysian/server/internal/contract"
)

type fakeRunner struct {
	mu      sync.Mutex
	fn      func(ctx context.Context, job StoredJob, runID string, logPath string, onProgress func(int64, bool)) RunResult
	started chan string
}

func newFakeRunner(fn func(ctx context.Context, job StoredJob, runID string, logPath string, onProgress func(int64, bool)) RunResult) *fakeRunner {
	return &fakeRunner{
		fn:      fn,
		started: make(chan string, 32),
	}
}

func (f *fakeRunner) Execute(ctx context.Context, job StoredJob, runID string, logPath string, onProgress func(int64, bool)) RunResult {
	f.started <- runID
	f.mu.Lock()
	fn := f.fn
	f.mu.Unlock()
	if fn != nil {
		return fn(ctx, job, runID, logPath, onProgress)
	}
	code := 0
	return RunResult{Status: "succeeded", ExitCode: &code}
}

func openSchedulerTestStore(t *testing.T, nowFn func() time.Time) (*Store, string) {
	t.Helper()
	dir := t.TempDir()
	store, err := OpenStore(filepath.Join(dir, "cron.sqlite"), filepath.Join(dir, "logs"), nowFn)
	if err != nil {
		t.Fatalf("OpenStore failed: %v", err)
	}
	t.Cleanup(func() { _ = store.Close() })
	return store, filepath.Join(dir, "logs")
}

func newTestJob(id string, enabled bool, overlap string, now time.Time) StoredJob {
	ts := formatTimestamp(now)
	return StoredJob{
		ID:             id,
		Name:           "task-" + id[:8],
		Enabled:        enabled,
		Schedule:       "* * * * *",
		Payload:        contract.CronPayload{Mode: "inline", Runtime: "sh", Content: "echo ok"},
		RunAs:          "root",
		TimeoutSeconds: 30,
		OverlapPolicy:  overlap,
		Env:            []StoredEnv{},
		CreatedAt:      ts,
		UpdatedAt:      ts,
	}
}

func waitForCondition(t *testing.T, timeout time.Duration, desc string, cond func() bool) {
	t.Helper()
	deadline := time.Now().Add(timeout)
	for time.Now().Before(deadline) {
		if cond() {
			return
		}
		time.Sleep(10 * time.Millisecond)
	}
	t.Fatalf("timed out waiting for %s", desc)
}

func TestSchedulerTimerTriggerAndNotifyWake(t *testing.T) {
	base := time.Date(2026, 12, 28, 10, 0, 59, 800_000_000, time.UTC)
	startedAt := time.Now()
	nowFn := func() time.Time { return base.Add(time.Since(startedAt)) }

	store, _ := openSchedulerTestStore(t, nowFn)
	runner := newFakeRunner(nil)
	sched := NewScheduler(store, runner, nil, SchedulerOptions{Now: nowFn})
	sched.Start()
	t.Cleanup(func() {
		ctx, cancel := context.WithTimeout(context.Background(), 3*time.Second)
		defer cancel()
		_ = sched.Close(ctx)
	})

	// Create job after Start() — NotifyChanged must wake the sleeping timer immediately.
	job := newTestJob("11111111-1111-4111-8111-111111111111", true, "skip", nowFn())
	if err := store.CreateJob(job); err != nil {
		t.Fatalf("CreateJob failed: %v", err)
	}
	sched.NotifyChanged()

	select {
	case <-runner.started:
	case <-time.After(2 * time.Second):
		t.Fatal("scheduled job did not fire on timer after NotifyChanged")
	}

	waitForCondition(t, 2*time.Second, "run finished in store", func() bool {
		runs, err := store.ListRuns(job.ID, 10)
		return err == nil && len(runs) == 1 && runs[0].Status == "succeeded" && runs[0].Trigger == "scheduled"
	})
}

func TestSchedulerOverlapSkipPolicy(t *testing.T) {
	base := time.Date(2026, 12, 28, 10, 0, 59, 800_000_000, time.UTC)
	startedAt := time.Now()
	nowFn := func() time.Time { return base.Add(time.Since(startedAt)) }

	store, _ := openSchedulerTestStore(t, nowFn)
	job := newTestJob("22222222-2222-4222-8222-222222222222", true, "skip", nowFn())
	if err := store.CreateJob(job); err != nil {
		t.Fatalf("CreateJob failed: %v", err)
	}

	release := make(chan struct{})
	runner := newFakeRunner(func(ctx context.Context, _ StoredJob, _ string, _ string, _ func(int64, bool)) RunResult {
		select {
		case <-release:
			code := 0
			return RunResult{Status: "succeeded", ExitCode: &code}
		case <-ctx.Done():
			return RunResult{Status: "cancelled"}
		}
	})

	sched := NewScheduler(store, runner, nil, SchedulerOptions{Now: nowFn})
	t.Cleanup(func() {
		close(release)
		ctx, cancel := context.WithTimeout(context.Background(), 3*time.Second)
		defer cancel()
		_ = sched.Close(ctx)
	})

	// Hold a manual run active when the timer fires at 10:01:00.
	firstRun, err := sched.TriggerManual(context.Background(), job.ID, "manual", "req-1")
	if err != nil {
		t.Fatalf("TriggerManual failed: %v", err)
	}
	<-runner.started

	sched.Start()

	waitForCondition(t, 2*time.Second, "scheduled trigger recorded as skipped", func() bool {
		runs, err := store.ListRuns(job.ID, 10)
		if err != nil || len(runs) != 2 {
			return false
		}
		for _, r := range runs {
			if r.Trigger == "scheduled" && r.Status == "skipped" {
				return true
			}
		}
		return false
	})

	// Idempotent replay with same requestID returns original run without error.
	replayed, err := sched.TriggerManual(context.Background(), job.ID, "manual", "req-1")
	if err != nil || replayed.ID != firstRun.ID {
		t.Fatalf("expected idempotent replay %s, got %+v err=%v", firstRun.ID, replayed, err)
	}
}

func TestSchedulerGlobalMaxConcurrent(t *testing.T) {
	base := time.Date(2026, 12, 28, 10, 0, 59, 800_000_000, time.UTC)
	startedAt := time.Now()
	nowFn := func() time.Time { return base.Add(time.Since(startedAt)) }

	store, _ := openSchedulerTestStore(t, nowFn)
	job := newTestJob("33333333-3333-4333-8333-333333333333", true, "allow", nowFn())
	if err := store.CreateJob(job); err != nil {
		t.Fatalf("CreateJob failed: %v", err)
	}

	release := make(chan struct{})
	var releaseOnce sync.Once
	unlock := func() { releaseOnce.Do(func() { close(release) }) }

	runner := newFakeRunner(func(ctx context.Context, _ StoredJob, _ string, _ string, _ func(int64, bool)) RunResult {
		select {
		case <-release:
			code := 0
			return RunResult{Status: "succeeded", ExitCode: &code}
		case <-ctx.Done():
			return RunResult{Status: "cancelled"}
		}
	})

	sched := NewScheduler(store, runner, nil, SchedulerOptions{
		MaxConcurrent: 2,
		Now:           nowFn,
	})
	t.Cleanup(func() {
		unlock()
		ctx, cancel := context.WithTimeout(context.Background(), 3*time.Second)
		defer cancel()
		_ = sched.Close(ctx)
	})

	if _, err := sched.TriggerManual(context.Background(), job.ID, "manual", ""); err != nil {
		t.Fatalf("manual run 1 failed: %v", err)
	}
	if _, err := sched.TriggerManual(context.Background(), job.ID, "manual", ""); err != nil {
		t.Fatalf("manual run 2 failed: %v", err)
	}
	<-runner.started
	<-runner.started

	// Third manual trigger must return Chinese error when at global concurrency cap.
	if _, err := sched.TriggerManual(context.Background(), job.ID, "manual", ""); err == nil || !strings.Contains(err.Error(), "并发上限") {
		t.Fatalf("expected concurrency cap error, got %v", err)
	}

	// Scheduled trigger at 10:01:00 must be recorded as skipped.
	sched.Start()
	waitForCondition(t, 2*time.Second, "scheduled trigger skipped at maxConcurrent", func() bool {
		runs, err := store.ListRuns(job.ID, 10)
		if err != nil {
			return false
		}
		for _, r := range runs {
			if r.Trigger == "scheduled" && r.Status == "skipped" {
				return true
			}
		}
		return false
	})
}

func TestSchedulerDeleteJobSafeWhileRunning(t *testing.T) {
	now := time.Date(2026, 12, 28, 10, 0, 0, 0, time.UTC)
	store, logsDir := openSchedulerTestStore(t, func() time.Time { return now })
	job := newTestJob("44444444-4444-4444-8444-444444444444", false, "skip", now)
	if err := store.CreateJob(job); err != nil {
		t.Fatalf("CreateJob failed: %v", err)
	}

	release := make(chan struct{})
	runner := newFakeRunner(func(ctx context.Context, j StoredJob, runID string, logPath string, _ func(int64, bool)) RunResult {
		_ = os.MkdirAll(filepath.Dir(logPath), 0o700)
		_ = os.WriteFile(logPath, []byte("still running\n"), 0o600)
		select {
		case <-release:
			code := 0
			return RunResult{Status: "succeeded", ExitCode: &code, LogBytes: 14}
		case <-ctx.Done():
			return RunResult{Status: "cancelled"}
		}
	})

	sched := NewScheduler(store, runner, nil, SchedulerOptions{Now: func() time.Time { return now }})
	t.Cleanup(func() {
		ctx, cancel := context.WithTimeout(context.Background(), 3*time.Second)
		defer cancel()
		_ = sched.Close(ctx)
	})

	run, err := sched.TriggerManual(context.Background(), job.ID, "manual", "")
	if err != nil {
		t.Fatalf("TriggerManual failed: %v", err)
	}
	<-runner.started

	if !sched.IsRunning(job.ID) {
		t.Fatal("expected IsRunning == true")
	}

	logPath := filepath.Join(logsDir, job.ID, run.ID+".log")
	waitForCondition(t, time.Second, "log file written", func() bool {
		_, err := os.Stat(logPath)
		return err == nil
	})

	// DeleteJobSafe must atomically fail and keep log intact while running.
	if err := sched.DeleteJobSafe(job.ID); err == nil || !strings.Contains(err.Error(), "正在运行") {
		t.Fatalf("expected running conflict error, got %v", err)
	}
	if _, err := os.Stat(logPath); err != nil {
		t.Fatalf("log file was deleted while job was running: %v", err)
	}

	// Once run finishes, DeleteJobSafe succeeds and cleans logs.
	close(release)
	waitForCondition(t, 2*time.Second, "job finishes", func() bool {
		return !sched.IsRunning(job.ID)
	})

	if err := sched.DeleteJobSafe(job.ID); err != nil {
		t.Fatalf("DeleteJobSafe after finish failed: %v", err)
	}
	if _, ok, err := store.GetJob(job.ID); err != nil || ok {
		t.Fatalf("expected job deleted, ok=%v err=%v", ok, err)
	}
	if _, err := os.Stat(filepath.Join(logsDir, job.ID)); !os.IsNotExist(err) {
		t.Fatalf("expected job log dir removed, err=%v", err)
	}
}

func TestSchedulerCloseCancelsAndWaitsInFlightRuns(t *testing.T) {
	now := time.Date(2026, 12, 28, 10, 0, 0, 0, time.UTC)
	store, _ := openSchedulerTestStore(t, func() time.Time { return now })
	job := newTestJob("55555555-5555-4555-8555-555555555555", true, "skip", now)
	if err := store.CreateJob(job); err != nil {
		t.Fatalf("CreateJob failed: %v", err)
	}

	var cancelled atomic.Bool
	runner := newFakeRunner(func(ctx context.Context, _ StoredJob, _ string, _ string, _ func(int64, bool)) RunResult {
		<-ctx.Done()
		cancelled.Store(true)
		return RunResult{Status: "cancelled"}
	})

	sched := NewScheduler(store, runner, nil, SchedulerOptions{Now: func() time.Time { return now }})
	sched.Start()

	if _, err := sched.TriggerManual(context.Background(), job.ID, "manual", ""); err != nil {
		t.Fatalf("TriggerManual failed: %v", err)
	}
	<-runner.started

	ctx, cancel := context.WithTimeout(context.Background(), 3*time.Second)
	defer cancel()
	if err := sched.Close(ctx); err != nil {
		t.Fatalf("Close failed: %v", err)
	}
	if !cancelled.Load() {
		t.Fatal("expected in-flight run context to be cancelled on Close")
	}
	if _, err := sched.TriggerManual(context.Background(), job.ID, "manual", ""); err == nil {
		t.Fatal("expected TriggerManual rejected after Close")
	}
}

func TestSchedulerCancelRun(t *testing.T) {
	now := time.Date(2026, 12, 28, 10, 0, 0, 0, time.UTC)
	store, _ := openSchedulerTestStore(t, func() time.Time { return now })
	job := newTestJob("66666666-6666-4666-8666-666666666666", false, "skip", now)
	if err := store.CreateJob(job); err != nil {
		t.Fatalf("CreateJob failed: %v", err)
	}

	runner := newFakeRunner(func(ctx context.Context, _ StoredJob, _ string, _ string, _ func(int64, bool)) RunResult {
		<-ctx.Done()
		return RunResult{Status: "cancelled"}
	})
	sched := NewScheduler(store, runner, nil, SchedulerOptions{Now: func() time.Time { return now }})
	t.Cleanup(func() {
		ctx, cancel := context.WithTimeout(context.Background(), 3*time.Second)
		defer cancel()
		_ = sched.Close(ctx)
	})

	run, err := sched.TriggerManual(context.Background(), job.ID, "manual", "")
	if err != nil {
		t.Fatalf("TriggerManual failed: %v", err)
	}
	<-runner.started

	if err := sched.CancelRun(job.ID, run.ID); err != nil {
		t.Fatalf("CancelRun failed: %v", err)
	}
	waitForCondition(t, 2*time.Second, "run cancelled in store", func() bool {
		got, ok, err := store.GetRun(job.ID, run.ID)
		return err == nil && ok && got.Status == "cancelled"
	})
	if err := sched.CancelRun(job.ID, run.ID); err == nil {
		t.Fatal("expected error cancelling already-finished run")
	}
}

func TestSchedulerStartScheduledRunKeepsEntryWhileDeleting(t *testing.T) {
	now := time.Date(2026, 12, 28, 10, 0, 0, 0, time.UTC)
	store, _ := openSchedulerTestStore(t, func() time.Time { return now })
	job := newTestJob("77777777-7777-4777-8777-777777777777", true, "skip", now)
	if err := store.CreateJob(job); err != nil {
		t.Fatalf("CreateJob failed: %v", err)
	}

	runner := newFakeRunner(nil)
	sched := NewScheduler(store, runner, nil, SchedulerOptions{Now: func() time.Time { return now }})
	t.Cleanup(func() {
		ctx, cancel := context.WithTimeout(context.Background(), 3*time.Second)
		defer cancel()
		_ = sched.Close(ctx)
	})

	// 模拟 DeleteJobSafe 正在执行但尚未成功（例如随后 HasRunningRun/DeleteJob 失败未调用 NotifyChanged）。
	sched.mu.Lock()
	sched.deletingJobs[job.ID] = true
	sched.mu.Unlock()

	if keep := sched.startScheduledRun(scheduleEntry{jobID: job.ID, revision: job.UpdatedAt}, now); !keep {
		t.Fatal("expected startScheduledRun to return true while deleting so entry stays scheduled on failure")
	}
	runs, err := store.ListRuns(job.ID, 10)
	if err != nil || len(runs) != 0 {
		t.Fatalf("expected no run launched while deleting, len=%d err=%v", len(runs), err)
	}

	// 删除失败释放标记后，不依赖 NotifyChanged 仍可继续按原 entry 触发。
	sched.mu.Lock()
	delete(sched.deletingJobs, job.ID)
	sched.mu.Unlock()

	if keep := sched.startScheduledRun(scheduleEntry{jobID: job.ID, revision: job.UpdatedAt}, now.Add(time.Minute)); !keep {
		t.Fatal("expected startScheduledRun to keep enabled job after deleting flag cleared")
	}
	select {
	case <-runner.started:
	case <-time.After(2 * time.Second):
		t.Fatal("expected job to run once deleting flag cleared")
	}
}

func TestScheduledRevisionChangedBeforeAdmission(t *testing.T) {
	now := time.Now()
	store, _ := openSchedulerTestStore(t, nil)
	job := newTestJob("revision-test", true, "skip", now)
	if err := store.CreateJob(job); err != nil {
		t.Fatal(err)
	}
	s := NewScheduler(store, newFakeRunner(nil), nil, SchedulerOptions{})
	defer s.Close(context.Background())
	entries, _ := s.recomputeEntries(now, nil)
	old := entries[job.ID]
	before := job.UpdatedAt
	job.UpdatedAt = nextTimestamp(before, now)
	job.Schedule = "0 0 1 * *"
	job.Payload.Content = "echo changed"
	if err := store.UpdateJob(job, before); err != nil {
		t.Fatal(err)
	}
	s.startScheduledRun(old, old.next)
	if runs, err := store.ListRuns(job.ID, 1); err != nil || len(runs) != 0 {
		t.Fatalf("旧调度条目受理了更新后的任务: %+v %v", runs, err)
	}
}

func TestCronChangesAndActiveRuns(t *testing.T) {
	now := time.Now()
	s, _ := openSchedulerTestStore(t, nil)
	ch, leave := s.events.subscribe()
	defer leave()
	job := newTestJob("active-test", true, "allow", now)
	if err := s.CreateJob(job); err != nil {
		t.Fatal(err)
	}
	if err := s.CreateJob(job); err == nil {
		t.Fatal("重复创建没有失败")
	}
	r := StoredRun{ID: "old", JobID: job.ID, Trigger: "manual", StartedAt: formatTimestamp(now), Status: "running"}
	if _, _, err := s.CreateRun(r, "request"); err != nil {
		t.Fatal(err)
	}
	if _, replayed, err := s.CreateRun(r, "request"); err != nil || !replayed {
		t.Fatal("没有回放", err)
	}
	if len(ch) != 2 {
		t.Fatalf("失败或回放产生事件：%d", len(ch))
	}
	for range 2 {
		frame := <-ch
		if strings.Contains(frame, "echo") || !strings.Contains(frame, job.ID) {
			t.Fatal(frame)
		}
	}
	for i := 1; i <= 51; i++ {
		if _, _, err := s.CreateRun(StoredRun{JobID: job.ID, Trigger: "scheduled", Status: "skipped", StartedAt: formatTimestamp(now.Add(time.Duration(i) * time.Minute))}, ""); err != nil {
			t.Fatal(err)
		}
	}
	for len(ch) > 0 {
		<-ch
	}
	select {
	case _, ok := <-ch:
		if ok {
			t.Fatal("慢订阅未关闭")
		}
	default:
		t.Fatal("慢订阅未断开")
	}
	svc := &service{store: s, now: time.Now}
	v, err := svc.Get(t.Context(), job.ID)
	if err != nil || v.LastRun.Status != "skipped" || len(v.ActiveRuns) != 1 || v.ActiveRuns[0].ID != "old" {
		t.Fatal(v, err)
	}
	s.events.close()
	if ch, _ := s.events.subscribe(); ch != nil {
		t.Fatal("关闭后仍接受订阅")
	}
}

func TestScheduledAdmissionFreezesOriginalConfig(t *testing.T) {
	now := time.Now()
	store, _ := openSchedulerTestStore(t, nil)
	job := newTestJob("revision-first", true, "allow", now)
	if err := store.CreateJob(job); err != nil {
		t.Fatal(err)
	}
	entered, release := make(chan struct{}), make(chan struct{})
	observed := make(chan string, 1)
	runner := newFakeRunner(func(ctx context.Context, snapshot StoredJob, _ string, _ string, _ func(int64, bool)) RunResult {
		close(entered)
		select {
		case <-ctx.Done():
			return RunResult{Status: "cancelled"}
		case <-release:
		}
		observed <- snapshot.Payload.Content
		return RunResult{Status: "succeeded"}
	})
	sched := NewScheduler(store, runner, nil, SchedulerOptions{})
	defer sched.Close(t.Context())
	entries, _ := sched.recomputeEntries(now, nil)
	entry := entries[job.ID]
	if !sched.startScheduledRun(entry, entry.next) {
		t.Fatal("有效修订未受理")
	}
	select {
	case <-entered:
	case <-time.After(time.Second):
		t.Fatal("未启动")
	}
	svc := &service{store: store, sched: sched, now: func() time.Time { return now }, lookupBin: fakeLookupBin}
	input := baseInlineInput()
	input.Payload.Content = "echo updated"
	input.Schedule = "0 3 * * *"
	if _, err := svc.Update(t.Context(), job.ID, input, false); err != nil {
		t.Fatal(err)
	}
	if sched.startScheduledRun(entry, entry.next) {
		t.Fatal("旧修订不能再次受理")
	}
	close(release)
	select {
	case got := <-observed:
		if got != job.Payload.Content {
			t.Fatal("已受理的执行使用了变更后的脚本")
		}
	case <-time.After(time.Second):
		t.Fatal("运行未回读")
	}
}

func TestSchedulerClockJumpCoalescesAndKeepsWatermark(t *testing.T) {
	base := time.Date(2026, 12, 28, 12, 0, 0, 0, time.UTC)
	var minutes atomic.Int64
	var reads atomic.Int64
	clock := func() time.Time { n := minutes.Load(); reads.Add(1); return base.Add(time.Duration(n) * time.Minute) }
	store, _ := openSchedulerTestStore(t, time.Now)
	job := newTestJob("jump-job", true, "allow", base.Add(-time.Hour))
	if err := store.CreateJob(job); err != nil {
		t.Fatal(err)
	}
	runner := newFakeRunner(nil)
	sched := NewScheduler(store, runner, nil, SchedulerOptions{Now: clock})
	sched.Start()
	defer sched.Close(context.Background())
	waitForCondition(t, time.Second, "初始装载", func() bool { return reads.Load() >= 2 })
	if len(runner.started) != 0 {
		t.Fatal("启动时补跑了历史任务")
	}
	jump := func(m int64) {
		t.Helper()
		initial := reads.Load()
		minutes.Store(m)
		sched.NotifyChanged()
		waitForCondition(t, time.Second, "重算", func() bool { return reads.Load() >= initial+2 })
	}
	jump(35)
	waitForCondition(t, time.Second, "合并一次", func() bool { return len(runner.started) == 1 && !sched.IsRunning(job.ID) })
	jump(1)
	jump(35)
	if len(runner.started) != 1 {
		t.Fatal("回拨后重复触发")
	}
	jump(36)
	waitForCondition(t, time.Second, "下一次到点", func() bool { return len(runner.started) == 2 && !sched.IsRunning(job.ID) })
	job.UpdatedAt = formatTimestamp(base.Add(37 * time.Minute))
	if err := store.UpdateJob(job, formatTimestamp(base.Add(-time.Hour))); err != nil {
		t.Fatal(err)
	}
	jump(60)
	if len(runner.started) != 2 {
		t.Fatal("修改后的任务补跑了旧修订")
	}
}

func TestWallTimerRearmAndClose(t *testing.T) {
	timer, err := newWallTimer()
	if err != nil {
		t.Fatal(err)
	}
	defer timer.close()
	for _, d := range []time.Duration{time.Hour, 10 * time.Millisecond} {
		if err := timer.arm(time.Now().Add(d)); err != nil {
			t.Fatal(err)
		}
	}
	select {
	case _, ok := <-timer.tick:
		if !ok {
			t.Fatal("墙钟定时器意外停止")
		}
	case <-time.After(time.Second):
		t.Fatal("墙钟定时器未唤醒")
	}
}
