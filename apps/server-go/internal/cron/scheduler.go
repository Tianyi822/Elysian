package cron

import (
	"context"
	"fmt"
	"path/filepath"
	"sync"
	"time"

	"elysian/server/internal/seam"
	"elysian/server/internal/shared"
)

const (
	// DefaultMaxConcurrent 调度器默认的全局最大并发子进程数。
	DefaultMaxConcurrent = 16

	dailyPruneInterval   = 24 * time.Hour
	scheduleErrorBackoff = time.Minute
)

// SchedulerOptions 配置单循环调度器的并发上限与时钟。
type SchedulerOptions struct {
	MaxConcurrent int
	Now           func() time.Time
}

type activeRun struct {
	jobID  string
	runID  string
	cancel context.CancelFunc
}

type scheduleEntry struct {
	jobID    string
	revision string
	sched    *Schedule
	next     time.Time
}

// Scheduler 维护零轮询的单 Timer 调度循环、防重叠策略、并发上限与优雅排空。
type Scheduler struct {
	store         *Store
	runner        Runner
	logs          seam.Logs
	maxConcurrent int
	now           func() time.Time
	useWallTimer  bool

	mu           sync.Mutex
	started      bool
	closed       bool
	activeRuns   map[string]*activeRun
	runningByJob map[string]int
	deletingJobs map[string]bool

	wakeCh    chan struct{}
	stopCh    chan struct{}
	wg        sync.WaitGroup
	retryOnce sync.Once
	retryWake chan struct{}
	done      chan struct{}
	closeErr  error
}

// NewScheduler 构造定时任务调度器；调用 Start 后进入事件驱动休眠调度。
func NewScheduler(store *Store, runner Runner, logs seam.Logs, opts SchedulerOptions) *Scheduler {
	maxConc := opts.MaxConcurrent
	if maxConc <= 0 {
		maxConc = DefaultMaxConcurrent
	}
	nowFn := opts.Now
	if nowFn == nil {
		nowFn = time.Now
	}
	return &Scheduler{
		store:         store,
		runner:        runner,
		logs:          logs,
		maxConcurrent: maxConc,
		now:           nowFn,
		useWallTimer:  opts.Now == nil,
		activeRuns:    make(map[string]*activeRun),
		runningByJob:  make(map[string]int),
		deletingJobs:  make(map[string]bool),
		wakeCh:        make(chan struct{}, 1),
		retryWake:     make(chan struct{}, 1),
		done:          make(chan struct{}),
		stopCh:        make(chan struct{}),
	}
}

// Start 启动单 goroutine 调度循环；重复调用或在 Close 后调用均安全无副作用。
func (s *Scheduler) Start() {
	s.mu.Lock()
	if s.started || s.closed {
		s.mu.Unlock()
		return
	}
	s.started = true
	s.wg.Add(1)
	s.mu.Unlock()

	go s.loop()
}

// NotifyChanged 唤醒调度循环重算下次触发时间（任务增删改启停后调用）。
func (s *Scheduler) NotifyChanged() {
	select {
	case s.wakeCh <- struct{}{}:
	default:
	}
}

// TriggerManual 立即触发一次手动或 Agent 审批执行，支持基于 requestID 的幂等去重。
func (s *Scheduler) TriggerManual(ctx context.Context, jobID, trigger, requestID string) (StoredRun, error) {
	if ctx != nil && ctx.Err() != nil {
		return StoredRun{}, ctx.Err()
	}
	if trigger == "" {
		trigger = "manual"
	}

	s.mu.Lock()
	defer s.mu.Unlock()

	if s.closed {
		return StoredRun{}, shared.Unavailable("调度器正在关闭，无法触发任务")
	}
	if s.deletingJobs[jobID] {
		return StoredRun{}, shared.Conflict("该任务正在删除中，无法触发执行")
	}

	job, ok, err := s.store.GetJob(jobID)
	if err != nil {
		return StoredRun{}, err
	}
	if !ok {
		return StoredRun{}, ErrNotFound
	}

	admit := func() error {
		if len(s.activeRuns) >= s.maxConcurrent {
			return shared.Conflict("已达到定时任务全局并发上限，请稍后重试")
		}
		if job.OverlapPolicy == "skip" && s.runningByJob[jobID] > 0 {
			return shared.Conflict("该任务前一次执行尚未结束，请先停止或等待完成后重试")
		}

		return nil
	}
	return s.launchRunLocked(job, trigger, requestID, s.now().UTC(), admit)
}

// CancelRun 中止指定的运行中执行实例及其进程组。
func (s *Scheduler) CancelRun(jobID, runID string) error {
	s.mu.Lock()
	ar, ok := s.activeRuns[runID]
	if !ok || ar.jobID != jobID {
		s.mu.Unlock()
		return shared.NotFound("未找到正在运行的执行实例")
	}
	cancel := ar.cancel
	s.mu.Unlock()

	cancel()
	return nil
}

// DeleteJobSafe 原子校验任务未在运行且与启动互斥后删除任务与日志目录。
func (s *Scheduler) DeleteJobSafe(jobID string) error {
	s.mu.Lock()
	if s.store.hasPending(jobID) {
		s.mu.Unlock()
		return shared.Conflict(pendingMessage)
	}
	if s.runningByJob[jobID] > 0 {
		s.mu.Unlock()
		return shared.Conflict("该任务正在运行中，请先停止后再删除")
	}
	if s.deletingJobs[jobID] {
		s.mu.Unlock()
		return shared.Conflict("该任务正在删除中，请稍后重试")
	}
	s.deletingJobs[jobID] = true
	s.mu.Unlock()

	defer func() {
		s.mu.Lock()
		delete(s.deletingJobs, jobID)
		s.mu.Unlock()
	}()

	hasRunning, err := s.store.HasRunningRun(jobID)
	if err != nil {
		return err
	}
	if hasRunning {
		return shared.Conflict("该任务正在运行中，请先停止后再删除")
	}
	if err := s.store.DeleteJob(jobID); err != nil {
		return err
	}
	s.NotifyChanged()
	return nil
}

// IsRunning 返回指定任务当前是否存在运行中的执行实例。
func (s *Scheduler) IsRunning(jobID string) bool {
	s.mu.Lock()
	defer s.mu.Unlock()
	return s.runningByJob[jobID] > 0
}

// Close 停止接收新触发、取消全部在途进程组并等待退出（受 ctx 约束）。
func (s *Scheduler) Close(ctx context.Context) error {
	s.stop()
	if ctx == nil {
		<-s.done
		return s.closeErr
	}
	select {
	case <-s.done:
		return s.closeErr
	case <-ctx.Done():
		return fmt.Errorf("等待定时任务排空超时：%w", ctx.Err())
	}
}

func (s *Scheduler) stop() {
	s.mu.Lock()
	defer s.mu.Unlock()
	if s.closed {
		return
	}
	s.closed = true
	close(s.stopCh)
	for _, ar := range s.activeRuns {
		ar.cancel()
	}
	go func() {
		defer close(s.done)
		s.wg.Wait()
		s.closeErr = s.retryPending(true)
	}()
}

func (s *Scheduler) loop() {
	defer s.wg.Done()

	var wall *wallTimer
	if s.useWallTimer {
		var err error
		wall, err = newWallTimer()
		if err != nil {
			s.logRuntime("warning", "无法监听系统改钟，使用相对定时器")
		}
		defer func() {
			if wall != nil {
				wall.close()
			}
		}()
	}
	lastPrune := s.now().Round(0)
	entries, retryAt := s.recomputeEntries(lastPrune, nil)
	for {
		now := s.now()
		wakeAt := lastPrune.Add(dailyPruneInterval)
		if !retryAt.IsZero() && retryAt.Before(wakeAt) {
			wakeAt = retryAt
		}
		for _, entry := range entries {
			if entry.next.Before(wakeAt) {
				wakeAt = entry.next
			}
		}

		var tick <-chan time.Time
		if wall != nil {
			if err := wall.arm(wakeAt); err != nil {
				wall.close()
				wall = nil
				s.logRuntime("warning", "墙钟定时器设置失败，使用相对定时器")
			} else {
				tick = wall.tick
			}
		}
		if tick == nil {
			tick = time.After(wakeAt.Sub(now))
		}
		changed := false
		select {
		case <-s.stopCh:
			return
		case <-s.wakeCh:
			changed = true
		case _, ok := <-tick:
			if !ok {
				wall.close()
				wall = nil
				s.logRuntime("warning", "墙钟定时器读取失败，使用相对定时器")
			}
		}
		// 即使配置通知和到点同时发生，也先按原修订核实到点任务。多个错过的时刻合并为一次。
		fireNow := s.now().Round(0)
		for id, entry := range entries {
			if entry.next.After(fireNow) {
				continue
			}
			if keep := s.startScheduledRun(entry, fireNow); !keep {
				delete(entries, id)
				continue
			}
			next, err := entry.sched.NextAfter(fireNow)
			if err != nil {
				s.logRuntime("warning", fmt.Sprintf("定时任务 %s 无后续有效触发时间，已移出调度", id))
				delete(entries, id)
				continue
			}
			entry.next = next
			entries[id] = entry
		}
		if !fireNow.Before(lastPrune.Add(dailyPruneInterval)) {
			s.pruneAllJobs()
			lastPrune = fireNow
		}
		if changed || (!retryAt.IsZero() && !retryAt.After(fireNow)) {
			entries, retryAt = s.recomputeEntries(fireNow, entries)
		}
	}
}

func (s *Scheduler) recomputeEntries(now time.Time, previous map[string]scheduleEntry) (map[string]scheduleEntry, time.Time) {
	jobs, err := s.store.ListJobs()
	if err != nil {
		s.logRuntime("error", "读取定时任务列表失败，将在退避后重试")
		return previous, now.Add(scheduleErrorBackoff)
	}
	entries := make(map[string]scheduleEntry, len(jobs))
	for _, job := range jobs {
		if !job.Enabled {
			continue
		}
		// 保留原修订的下一触发时刻，回拨后不再执行已处理过的分钟。
		if prior, ok := previous[job.ID]; ok && prior.revision == job.UpdatedAt {
			entries[job.ID] = prior
			continue
		}
		sched, parseErr := ParseSchedule(job.Schedule)
		if parseErr != nil {
			s.logRuntime("error", fmt.Sprintf("跳过无效 Cron 规则的任务 %s", job.ID))
			continue
		}
		next, nextErr := sched.NextAfter(now)
		if nextErr != nil {
			s.logRuntime("warning", fmt.Sprintf("定时任务 %s 在未来 5 年内无有效触发时间", job.ID))
			continue
		}
		entries[job.ID] = scheduleEntry{
			jobID:    job.ID,
			revision: job.UpdatedAt,
			sched:    sched,
			next:     next,
		}
	}
	return entries, time.Time{}
}

func (s *Scheduler) startScheduledRun(entry scheduleEntry, now time.Time) bool {
	jobID := entry.jobID
	s.mu.Lock()
	if s.closed {
		s.mu.Unlock()
		return false
	}
	if s.deletingJobs[jobID] {
		s.mu.Unlock()
		// 删除流程仍未落定：保留调度项等待下一周期；若删除成功，随后的 NotifyChanged 会移出。
		return true
	}

	job, ok, err := s.store.GetJob(jobID)
	if err != nil {
		s.mu.Unlock()
		s.logRuntime("error", fmt.Sprintf("读取定时任务 %s 失败，跳过本次触发", jobID))
		return true
	}
	if !ok || !job.Enabled || job.UpdatedAt != entry.revision {
		s.mu.Unlock()
		return false
	}

	if s.store.hasPending(jobID) {
		s.recordSkipped(job.ID, now, pendingMessage)
		s.mu.Unlock()
		return true
	}
	if len(s.activeRuns) >= s.maxConcurrent {
		s.recordSkipped(job.ID, now, "达到全局并发上限，已跳过本次执行")
		s.mu.Unlock()
		return true
	}
	if job.OverlapPolicy == "skip" && s.runningByJob[job.ID] > 0 {
		s.recordSkipped(job.ID, now, "前一次执行尚未结束，已跳过本次触发")
		s.mu.Unlock()
		return true
	}

	if _, err := s.launchRunLocked(job, "scheduled", "", now.UTC(), nil); err != nil {
		s.mu.Unlock()
		s.logRuntime("error", fmt.Sprintf("启动定时任务 %s 失败", job.ID))
		return true
	}
	s.mu.Unlock()
	return true
}

func (s *Scheduler) launchRunLocked(job StoredJob, trigger, requestID string, startedAt time.Time, admit func() error) (StoredRun, error) {
	created, replayed, err := s.store.createRun(StoredRun{
		JobID:     job.ID,
		Trigger:   trigger,
		Status:    "running",
		StartedAt: formatTimestamp(startedAt),
	}, requestID, admit)
	if err != nil {
		return StoredRun{}, err
	}
	if replayed {
		return created, nil
	}

	runCtx, cancel := context.WithCancel(context.Background())
	s.activeRuns[created.ID] = &activeRun{
		jobID:  job.ID,
		runID:  created.ID,
		cancel: cancel,
	}
	s.runningByJob[job.ID]++
	s.wg.Add(1)

	go s.executeRun(job, created, runCtx, cancel, startedAt)
	return created, nil
}

func (s *Scheduler) executeRun(job StoredJob, run StoredRun, runCtx context.Context, cancel context.CancelFunc, startedAt time.Time) {
	defer s.wg.Done()
	defer cancel()

	logPath := filepath.Join(s.store.logsDir, job.ID, run.ID+".log")
	res := s.runner.Execute(runCtx, job, run.ID, logPath, func(bytes int64, truncated bool) {
		_ = s.store.UpdateRunLogMeta(run.ID, bytes, truncated)
	})

	finishedAt := s.now().UTC()
	finishedStr := formatTimestamp(finishedAt)
	durationMs := finishedAt.Sub(startedAt).Milliseconds()
	if durationMs < 0 {
		durationMs = 0
	}

	run.Status = res.Status
	run.FinishedAt = &finishedStr
	run.DurationMs = &durationMs
	run.ExitCode = res.ExitCode
	run.ErrorSummary = res.ErrorSummary
	run.LogBytes = res.LogBytes
	run.LogTruncated = res.LogTruncated

	s.mu.Lock()
	err := s.store.FinishRun(run)

	delete(s.activeRuns, run.ID)
	if s.runningByJob[job.ID] <= 1 {
		delete(s.runningByJob, job.ID)
	} else {
		s.runningByJob[job.ID]--
	}
	s.mu.Unlock()

	if err != nil {
		s.logRuntime("error", fmt.Sprintf("定时任务 %s 执行 %s 结果待保存，暂停新执行", job.ID, run.ID))
		s.retryOnce.Do(func() { s.wg.Add(1); go s.retryLoop() })
		select {
		case s.retryWake <- struct{}{}:
		default:
		}
		return
	}
	if err := s.store.PruneRuns(job.ID); err != nil {
		s.logRuntime("warning", fmt.Sprintf("裁剪定时任务 %s 历史记录失败", job.ID))
	}
	level := "info"
	if res.Status == "failed" || res.Status == "timed_out" {
		level = "error"
	}
	s.logRuntime(level, fmt.Sprintf("定时任务 %s 执行结束：%s", job.Name, res.Status))
}

func (s *Scheduler) recordSkipped(jobID string, now time.Time, reason string) {
	ts := formatTimestamp(now.UTC())
	zero := int64(0)
	summary := reason
	_, _, err := s.store.CreateRun(StoredRun{
		JobID:        jobID,
		Trigger:      "scheduled",
		Status:       "skipped",
		StartedAt:    ts,
		FinishedAt:   &ts,
		DurationMs:   &zero,
		ErrorSummary: &summary,
	}, "")
	if err != nil {
		s.logRuntime("error", fmt.Sprintf("记录跳过执行失败（任务 %s）", jobID))
		return
	}
	_ = s.store.PruneRuns(jobID)
	s.logRuntime("info", fmt.Sprintf("定时任务 %s 已跳过：%s", jobID, reason))
}

func (s *Scheduler) pruneAllJobs() {
	if err := s.store.maintain(); err != nil {
		s.logRuntime("warning", "清理定时任务过期请求标识失败")
	}
	jobs, err := s.store.ListJobs()
	if err != nil {
		s.logRuntime("warning", "每日裁剪定时任务历史时读取列表失败")
		return
	}
	for _, job := range jobs {
		if err := s.store.PruneRuns(job.ID); err != nil {
			s.logRuntime("warning", fmt.Sprintf("裁剪定时任务 %s 历史记录失败", job.ID))
		}
	}
}

func (s *Scheduler) logRuntime(level, message string) {
	if s.logs == nil {
		return
	}
	s.logs.Runtime(level, "cron", message)
}
