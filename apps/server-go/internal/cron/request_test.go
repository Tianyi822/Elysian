package cron

import (
	"encoding/json"
	"errors"
	"fmt"
	"os"
	"path/filepath"
	"strings"
	"sync"
	"testing"
	"time"

	"elysian/server/internal/contract"
	"elysian/server/internal/shared"
)

func TestRequestIDInvalid(t *testing.T) {
	runner := newFakeRunner(nil)
	stack, _, _ := newTestStack(t, func(d *Deps) { d.runner = runner })
	job := newTestJob("aaaaaaaa", false, "allow", stack.service.now())
	if err := stack.service.store.CreateJob(job); err != nil {
		t.Fatal(err)
	}
	for i, key := range []any{"", " \t　", "\u0085", nil, "\rabc", "abc\n", "abc\x00", strings.Repeat("中", 42) + "ab "} {
		body := map[string]any{"requestId": key}
		if rec := doJSONRequest(stack.Router, "POST", "/jobs/"+job.ID+"/run", body); rec.Code != 400 {
			t.Errorf("无效请求 %d，HTTP 返回 %d", i, rec.Code)
		}
		body["id"] = job.ID
		args, _ := json.Marshal(body)
		if _, err := stack.Agent.PreparePlan(t.Context(), "cron_run_now", args); err == nil {
			t.Errorf("无效请求 %d 仍生成审批", i)
		}
	}
	if runs, err := stack.service.store.ListRuns(job.ID, 50); err != nil || len(runs) != 0 || len(runner.started) != 0 {
		t.Errorf("非法标识产生 %d 次执行，启动 %d 次，错误 %v", len(runs), len(runner.started), err)
	}
}

func TestRequestIDExact(t *testing.T) {
	stack, db, logs := newTestStack(t, nil)
	job := newTestJob("aaaaaaaa", false, "allow", stack.service.now())
	job.WorkingDir = t.TempDir()
	job.Payload.Content = "echo marker >> starts"
	if err := stack.service.store.CreateJob(job); err != nil {
		t.Fatal(err)
	}
	keys := make(map[string]string)
	for _, key := range []string{"request-1", " request-1 ", strings.Repeat("中", 42) + "ab"} {
		args, _ := json.Marshal(map[string]string{"id": job.ID, "requestId": key})
		plan, err := stack.Agent.PreparePlan(t.Context(), "cron_run_now", args)
		if err != nil {
			t.Fatal(err)
		}
		rec := doJSONRequest(stack.Router, "POST", "/jobs/"+job.ID+"/run", map[string]string{"requestId": key})
		var first contract.ScheduledRun
		if rec.Code != 202 || json.Unmarshal(rec.Body.Bytes(), &first) != nil || first.ID == "" {
			t.Fatalf("面板执行失败 %d", rec.Code)
		}
		replay, err := stack.Agent.RunNowIfUnchanged(t.Context(), job.ID, key, plan.ExpectedUpdatedAt)
		if err != nil || replay.ID != first.ID || replay.Trigger != "manual" || keys[first.ID] != "" {
			t.Errorf("不同标识应独立执行，同一标识应跨入口回放，错误 %v", err)
		}
		keys[first.ID] = key
	}
	waitForCondition(t, 3*time.Second, "进程结束", func() bool { return !stack.service.sched.IsRunning(job.ID) })
	if err := stack.Close(t.Context()); err != nil {
		t.Fatal(err)
	}
	reopened, err := OpenStore(db, logs, stack.service.now)
	if err != nil {
		t.Fatal(err)
	}
	defer reopened.Close()
	for id, key := range keys {
		got, replayed, err := reopened.CreateRun(StoredRun{JobID: job.ID, Trigger: "agent", Status: "running"}, key)
		if err != nil || !replayed || got.ID != id || got.Status != "succeeded" {
			t.Errorf("重启后标识或终态不符 %+v，错误 %v", got, err)
		}
	}
	runs, err := reopened.ListRuns(job.ID, 50)
	if err != nil || len(runs) != 3 {
		t.Errorf("预期 3 条执行，实际 %d，错误 %v", len(runs), err)
	}
	if data, err := os.ReadFile(filepath.Join(job.WorkingDir, "starts")); err != nil || string(data) != strings.Repeat("marker\n", 3) {
		t.Errorf("进程启动标记 %q，错误 %v", data, err)
	}
}

func TestRequestWindow(t *testing.T) {
	base := time.Date(2026, 12, 28, 10, 0, 0, 0, time.UTC)
	now := base
	clock := func() time.Time { return now }
	s, logs := openSchedulerTestStore(t, clock)
	a, b := newTestJob("aaaaaaaa", false, "allow", now), newTestJob("bbbbbbbb", false, "allow", now)
	for _, j := range []StoredJob{a, b} {
		if err := s.CreateJob(j); err != nil {
			t.Fatal(err)
		}
	}
	first := StoredRun{ID: "original", JobID: a.ID, Trigger: "manual", Status: "running"}
	if _, _, err := s.CreateRun(first, "original-key"); err != nil {
		t.Fatal(err)
	}
	logPath := filepath.Join(logs, a.ID, first.ID+".log")
	if err := os.MkdirAll(filepath.Dir(logPath), 0700); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(logPath, []byte("marker"), 0600); err != nil {
		t.Fatal(err)
	}
	// 模拟旧版数据库，保留已受理请求及尚未结算的执行。
	if _, err := s.db.Exec(`DROP TRIGGER IF EXISTS cron_forget_deleted_job;
 DROP TABLE cron_run_requests;
 CREATE TABLE cron_run_requests(request_id TEXT PRIMARY KEY, job_id TEXT NOT NULL REFERENCES cron_jobs(id) ON DELETE CASCADE,
 run_id TEXT NOT NULL REFERENCES cron_runs(id) ON DELETE CASCADE, created_at TEXT NOT NULL, expires_at TEXT NOT NULL);
 INSERT INTO cron_run_requests VALUES ('original-key','aaaaaaaa','original',?,?)`, formatTimestamp(base), formatTimestamp(base.Add(24*time.Hour))); err != nil {
		t.Fatal(err)
	}
	reopen := func() {
		if err := s.Close(); err != nil {
			t.Fatal(err)
		}
		var err error
		s, err = OpenStore(s.dbPath, logs, clock)
		if err != nil {
			t.Fatal(err)
		}
		opened := s
		t.Cleanup(func() { opened.Close() })
	}
	now = base.Add(time.Hour)
	reopen()
	if data, err := os.ReadFile(logPath); err != nil || string(data) != "marker" {
		t.Fatal("迁移丢失原日志", err)
	}
	if n, err := s.RecoverInterrupted(); err != nil || n != 1 {
		t.Fatalf("恢复 %d %v", n, err)
	}
	for i := 0; i < 50; i++ {
		if _, _, err := s.CreateRun(StoredRun{ID: fmt.Sprintf("later-%d", i), JobID: a.ID, Status: "succeeded", Trigger: "scheduled"}, ""); err != nil {
			t.Fatal(err)
		}
	}
	if err := s.PruneRuns(a.ID); err != nil {
		t.Fatal(err)
	}
	reopen()
	if _, ok, err := s.GetRun(a.ID, first.ID); ok || err != nil {
		t.Fatal("原历史未裁剪", err)
	}
	if got, ok, err := s.LookupRun(a.ID, "original-key"); err != nil || !ok || got.ID != first.ID || got.Status != "interrupted" {
		t.Fatalf("只读核实裁剪回执：%+v %v", got, err)
	}
	if _, _, err := s.LookupRun(b.ID, "original-key"); err == nil {
		t.Fatal("跨任务读取应冲突")
	}
	if _, ok, err := s.LookupRun(a.ID, "missing"); ok || err != nil {
		t.Fatal("未受理请求被错误命中", err)
	}
	now = base.Add(24 * time.Hour)
	if _, ok, err := s.LookupRun(a.ID, "original-key"); ok || err != nil {
		t.Fatal("过期请求被错误命中", err)
	}
	now = base.Add(time.Hour)
	runner := newFakeRunner(nil)
	sched := NewScheduler(s, runner, nil, SchedulerOptions{Now: clock})
	replay, err := sched.TriggerManual(t.Context(), a.ID, "manual", "original-key")
	sched.Close(nil)
	if err != nil || replay.ID != first.ID || replay.Status != "interrupted" || replay.FinishedAt == nil || len(runner.started) != 0 {
		t.Errorf("裁剪后重放 %+v，启动 %d 次，错误 %v", replay, len(runner.started), err)
	}
	if _, err := os.Stat(logPath); !os.IsNotExist(err) {
		t.Fatal("裁剪后不应恢复日志", err)
	}
	var count int
	if err := s.db.QueryRow("SELECT COUNT(*) FROM cron_runs WHERE job_id=?", a.ID).Scan(&count); err != nil || count != 50 {
		t.Fatalf("重放后历史数 %d，错误 %v", count, err)
	}
	if err := s.DeleteJob(a.ID); err != nil {
		t.Fatal(err)
	}
	var cleared bool
	if err := s.db.QueryRow(`SELECT job_id='' AND run_id='' AND created_at='' AND receipt IS NULL AND expires_at=?
		FROM cron_run_requests WHERE request_id='original-key'`, formatTimestamp(base.Add(24*time.Hour))).Scan(&cleared); err != nil || !cleared {
		t.Errorf("删除后应只留标识和原到期时间 %v", err)
	}
	reopen()
	sched = NewScheduler(s, runner, nil, SchedulerOptions{Now: clock})
	defer sched.Close(nil)
	now = base.Add(23*time.Hour + 59*time.Minute)
	if _, err := sched.TriggerManual(t.Context(), a.ID, "manual", "original-key"); !errors.Is(err, ErrNotFound) {
		t.Errorf("原任务应不存在 %v", err)
	}
	var conflict *shared.InvalidRequestError
	if _, err := sched.TriggerManual(t.Context(), b.ID, "agent", "original-key"); !errors.As(err, &conflict) || conflict.Status != 409 {
		t.Fatalf("删除后跨任务应冲突 %v", err)
	}
	if runs, err := s.ListRuns(b.ID, 1); err != nil || len(runs) != 0 || len(runner.started) != 0 {
		t.Fatal("冲突时不能产生运行或进程", err)
	}
	now = base.Add(24 * time.Hour)
	if run, err := sched.TriggerManual(t.Context(), b.ID, "agent", "original-key"); err != nil || run.JobID != b.ID {
		t.Errorf("到期未释放 %v", err)
	}
	sched.Close(nil)
	if len(runner.started) != 1 {
		t.Fatal("到期后应仅启动一次")
	}
}

func TestConcurrentRequest(t *testing.T) {
	now := time.Date(2026, 12, 28, 10, 0, 0, 0, time.UTC)
	s, _ := openSchedulerTestStore(t, func() time.Time { return now })
	work := t.TempDir()
	for _, id := range []string{"aaaaaaaa", "bbbbbbbb"} {
		job := newTestJob(id, false, "allow", now)
		job.WorkingDir = work
		job.Payload.Content = "echo marker >> starts"
		if err := s.CreateJob(job); err != nil {
			t.Fatal(err)
		}
	}
	sched := NewScheduler(s, NewHostRunner(nil, nil), nil, SchedulerOptions{Now: func() time.Time { return now }})
	defer sched.Close(nil)
	var group sync.WaitGroup
	ids := make(chan string, 12)
	for range 12 {
		group.Go(func() {
			run, err := sched.TriggerManual(t.Context(), "aaaaaaaa", "manual", "same")
			if err != nil {
				t.Error(err)
			}
			ids <- run.ID
		})
	}
	group.Wait()
	close(ids)
	if _, err := sched.TriggerManual(t.Context(), "bbbbbbbb", "manual", "same"); err == nil {
		t.Error("未拒绝跨任务请求")
	}
	waitForCondition(t, 3*time.Second, "执行结束", func() bool { return !sched.IsRunning("aaaaaaaa") })
	sched.Close(nil)
	runs, err := s.ListRuns("aaaaaaaa", 50)
	if err != nil || len(runs) != 1 || runs[0].Status != "succeeded" {
		t.Fatalf("同键并发执行记录 %+v，错误 %v", runs, err)
	}
	for id := range ids {
		if id != runs[0].ID {
			t.Fatal("并发返回的执行标识不一致")
		}
	}
	if data, err := os.ReadFile(filepath.Join(work, "starts")); err != nil || string(data) != "marker\n" {
		t.Fatalf("进程标记 %q，错误 %v", data, err)
	}
	now = now.Add(24 * time.Hour)
	if _, dup, err := s.CreateRun(StoredRun{JobID: "bbbbbbbb", Trigger: "manual", Status: "running"}, "same"); err != nil || dup {
		t.Fatalf("未清扫的过期请求阻止复用 %v %v", dup, err)
	}
}

func TestRequestAfterAgePrune(t *testing.T) {
	now := time.Date(2026, 12, 28, 10, 0, 0, 0, time.UTC)
	s, _ := openSchedulerTestStore(t, func() time.Time { return now })
	job := newTestJob("aaaaaaaa", false, "allow", now)
	if err := s.CreateJob(job); err != nil {
		t.Fatal(err)
	}
	// 区分执行时间与受理时间，单独覆盖未达到 50 条时的时间裁剪。
	old := formatTimestamp(now.Add(-31 * 24 * time.Hour))
	exit := 7
	run := StoredRun{JobID: job.ID, Trigger: "agent", StartedAt: old, FinishedAt: &old, Status: "failed", ExitCode: &exit}
	first, _, err := s.CreateRun(run, "age")
	if err != nil {
		t.Fatal(err)
	}
	if err := s.PruneRuns(job.ID); err != nil {
		t.Fatal(err)
	}
	if _, ok, err := s.GetRun(job.ID, first.ID); err != nil || ok {
		t.Fatal("超期执行未裁剪", err)
	}
	if got, dup, err := s.CreateRun(run, "age"); err != nil || !dup || got.ID != first.ID || got.Status != "failed" || got.ExitCode == nil || *got.ExitCode != exit {
		t.Fatalf("超期裁剪后回执不符 %+v，错误 %v", got, err)
	}
}
