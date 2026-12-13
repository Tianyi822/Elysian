package harness

import (
	"context"
	"errors"
	"fmt"
	"slices"
	"sync"
	"sync/atomic"
	"testing"
	"testing/synctest"
	"time"

	"elysian/server/internal/agent/harness/sessionstore"
	"elysian/server/internal/agent/tools"
)

type scheduleStore struct {
	sessionstore.SessionStore
	commits, changes          chan struct{}
	checks, waits, reconciles atomic.Int32
	active                    atomic.Bool
	failed, blocked           atomic.Bool
	waiting                   []Run
	resumed                   chan string
}

func (s *scheduleStore) Commits() <-chan struct{} { return s.commits }
func (s *scheduleStore) Changes() <-chan struct{} { return s.changes }
func (s *scheduleStore) DispatchError() error {
	if s.blocked.Load() {
		return errors.New("replica unavailable")
	}
	return nil
}
func (s *scheduleStore) ContinuousWaiters(context.Context) ([]Run, error) {
	s.waits.Add(1)
	return s.waiting, nil
}
func (s *scheduleStore) MonitoredOperations(context.Context) ([]Operation, error) {
	s.checks.Add(1)
	if s.active.Load() {
		return []Operation{{ID: "active"}}, nil
	}
	if s.failed.Load() {
		return nil, errors.New("temporary read failure")
	}
	return nil, nil
}
func (s *scheduleStore) PendingReconciliations(context.Context) ([]ExecutionBarrier, error) {
	s.reconciles.Add(1)
	return nil, nil
}
func (s *scheduleStore) ChangeRun(_ context.Context, id, _ string, _ func(sessionstore.Tx, *Run) error) (Run, error) {
	s.resumed <- id
	s.waiting = nil
	s.commits <- struct{}{}
	return Run{}, nil
}

func monitorFixture(s sessionstore.SessionStore) *Manager {
	ctx, cancel := context.WithCancel(context.Background())
	return &Manager{
		store: s, ctx: ctx, cancel: cancel, deps: Deps{Now: time.Now},
		wake: make(chan struct{}, 1), taskDone: make(chan struct{}),
		storageRestored: make(chan struct{}, 1), storageDone: make(chan struct{}),
	}
}

func TestTaskSchedule(t *testing.T) {
	synctest.Test(t, func(t *testing.T) {
		s := &scheduleStore{commits: make(chan struct{}, 1), changes: make(chan struct{}, 1)}
		m := monitorFixture(s)
		defer m.cancel()
		go m.observeStorage()
		go m.taskMonitorLoop()
		expect := func(after time.Duration, checks int32) {
			t.Helper()
			time.Sleep(after)
			synctest.Wait()
			if s.checks.Load() != checks {
				t.Fatalf("监控轮次 %d, 预期 %d", s.checks.Load(), checks)
			}
		}
		expect(0, 1)
		s.changes <- struct{}{}
		expect(4999*time.Millisecond, 1)
		if len(m.wake) != 1 {
			t.Fatal("副本通知未交给 Worker")
		}
		s.active.Store(true) // 漏通知后由下一轮兜底发现。
		expect(time.Millisecond, 2)
		if s.reconciles.Load() != 2 {
			t.Fatal("核实周期改变")
		}
		s.commits <- struct{}{}
		expect(249*time.Millisecond, 2)
		expect(time.Millisecond, 3)
		s.active.Store(false)
		s.failed.Store(true)
		expect(250*time.Millisecond, 4)
		s.failed.Store(false)
		expect(250*time.Millisecond, 5)
		s.commits <- struct{}{}
		expect(0, 6)
		s.blocked.Store(true)
		s.changes <- struct{}{}
		expect(0, 6)
		s.blocked.Store(false)
		s.changes <- struct{}{}
		expect(0, 7)
		expect(4250*time.Millisecond, 8)
		if s.reconciles.Load() != 3 {
			t.Fatal("事件推迟了到期核实")
		}
		m.cancel()
		<-m.taskDone
		<-m.storageDone
	})
}

func TestTaskScheduleWaitDeadline(t *testing.T) {
	synctest.Test(t, func(t *testing.T) {
		s := &scheduleStore{commits: make(chan struct{}, 1), resumed: make(chan string, 1)}
		for i, d := range []time.Duration{3 * time.Second, 400 * time.Millisecond} {
			status := []string{StateWaitingStorage, StateWaitingModel}[i]
			s.waiting = append(s.waiting, Run{ID: status, Status: status, SessionID: "session", DriverVersion: "v2", BudgetPolicy: continuousBudgetPolicy, Wait: &RunWait{NextAt: stamp(time.Now().Add(d))}})
		}
		m := monitorFixture(s)
		defer m.cancel()
		go m.taskMonitorLoop()
		time.Sleep(399 * time.Millisecond)
		synctest.Wait()
		if len(s.resumed) != 0 || s.waits.Load() != 1 {
			t.Fatal("提前恢复或重复查询等待记录")
		}
		time.Sleep(time.Millisecond)
		synctest.Wait()
		if len(s.resumed) != 1 || <-s.resumed != StateWaitingModel || s.waits.Load() != 2 {
			t.Fatalf("未按最早时间恢复或自身唤醒，查询 %d 次", s.waits.Load())
		}
	})
}

// 只暴露旧版存储契约。
type pollingStore struct{ sessionstore.SessionStore }

func TestTaskSchedulePollingFallback(t *testing.T) {
	synctest.Test(t, func(t *testing.T) {
		s := &scheduleStore{}
		m := monitorFixture(pollingStore{s})
		defer m.cancel()
		go m.taskMonitorLoop()
		time.Sleep(time.Second)
		synctest.Wait()
		if s.checks.Load() != 5 {
			t.Fatalf("旧存储轮询次数 %d", s.checks.Load())
		}
	})
}

func TestTaskProgressPruning(t *testing.T) {
	m := Manager{taskProgress: map[string]taskProgressObservation{"finished": {}, "active": {}}}
	m.trimTaskProgress([]Operation{{ID: "active"}})
	if _, ok := m.taskProgress["active"]; !ok || len(m.taskProgress) != 1 {
		t.Fatal("必须只保留在途任务进度")
	}
	m.trimTaskProgress(nil)
	if m.taskProgress != nil {
		t.Fatal("仍持有已完成任务的进度表")
	}
}

// 使用真实 SQLite 提交和异步任务结算。每轮先确认监控已读到空列表，
// 避免把启动扫描或前一次提交的通知计入延迟。
type observedStore struct {
	sessionstore.SessionStore
	sessionstore.CommitNotifier
	idle chan struct{}
}

func (s observedStore) MonitoredOperations(ctx context.Context) ([]Operation, error) {
	ops, err := s.SessionStore.MonitoredOperations(ctx)
	if err == nil && len(ops) == 0 {
		select {
		case s.idle <- struct{}{}:
		default:
		}
	}
	return ops, err
}

func TestTaskScheduleCommitLatency(t *testing.T) {
	var wake, finish []time.Duration
	for i := 0; i < 50; i++ {
		t.Run(fmt.Sprint(i), func(t *testing.T) {
			base, op, _ := domainOutcomeFixture(t, "latency")
			s := fixture(base)
			observed := observedStore{s, s, make(chan struct{}, 1)}
			m := monitorFixture(observed)
			save := func(status string) {
				op.Status = status
				if err := writeStore(s, m.ctx, "latency", func(tx sessionstore.Tx) error { return saveOperation(m.ctx, tx, op) }); err != nil {
					t.Fatal(err)
				}
			}
			save("dispatched")
			inspected := make(chan time.Time, 1)
			m.deps.InspectTask = func(ctx context.Context, ref tools.TaskReference) (tools.TaskStatus, error) {
				inspected <- time.Now()
				return tools.TaskStatus{Outcome: tools.TaskSucceeded, Value: true}, nil
			}
			go m.taskMonitorLoop()
			defer func() { m.cancel(); <-m.taskDone }()
			select {
			case <-observed.idle:
			case <-time.After(2 * time.Second):
				t.Fatal("未启动检查")
			}
			var start time.Time
			func() {
				m.mu.Lock()
				defer m.mu.Unlock()
				save(StateWaitingTask)
				start = time.Now()
			}()
			select {
			case now := <-inspected:
				wake = append(wake, now.Sub(start))
			case <-time.After(2 * time.Second):
				t.Fatal("提交未唤醒监控")
			}
			select {
			case <-m.wake:
				finish = append(finish, time.Since(start))
			case <-time.After(2 * time.Second):
				t.Fatal("任务未结算")
			}
			current, err := s.ReadOperation(m.ctx, op.ID)
			if err != nil || current.Status != "completed" {
				t.Fatalf("结算失败 %s %v", current.Status, err)
			}
		})
	}
	if t.Failed() {
		return
	}
	slices.Sort(wake)
	slices.Sort(finish)
	i := (len(wake)*95+99)/100 - 1
	t.Logf("n=%d wake P95=%v completion P95=%v", len(wake), wake[i], finish[i])
	if wake[i] > taskPollInterval {
		t.Error("正常提交唤醒 P95 超过 250ms")
	}
}

func TestTaskScheduleConcurrentClose(t *testing.T) {
	s := &scheduleStore{commits: make(chan struct{}, 1), changes: make(chan struct{}, 1)}
	m := monitorFixture(s)
	m.done, m.taskCleanupDone, m.maintenanceDone, m.closeDone = make(chan struct{}), make(chan struct{}), make(chan struct{}), make(chan struct{})
	close(m.done)
	close(m.taskCleanupDone)
	close(m.maintenanceDone)
	go m.taskMonitorLoop()
	go m.observeStorage()
	var group sync.WaitGroup
	for i := 0; i < 8; i++ {
		group.Go(func() {
			select {
			case s.commits <- struct{}{}:
			default:
			}
			select {
			case s.changes <- struct{}{}:
			default:
			}
			if err := m.Close(context.Background()); err != nil {
				t.Error(err)
			}
		})
	}
	group.Wait()
	select {
	case <-m.taskDone:
	default:
		t.Fatal("关闭未等待监控退出")
	}
}
