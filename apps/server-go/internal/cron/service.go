package cron

import (
	"context"
	"errors"
	"fmt"
	"net/http"
	"path/filepath"
	"strings"
	"sync"
	"time"
	"unicode/utf8"

	"elysian/server/internal/contract"
	"elysian/server/internal/seam"
	"elysian/server/internal/shared"
	"elysian/server/internal/shared/randomid"
	"elysian/server/internal/tasklog"
)

const (
	// DefaultHTTPLogWindowBytes HTTP 分页读取执行日志时的单窗口字节上限（64 KiB）。
	DefaultHTTPLogWindowBytes int64 = 64 << 10
	// MaxRequestIDLen 手动或 Agent 触发幂等键最大长度。
	MaxRequestIDLen = 128

	errApprovalDrift = "定时任务在审批期间已被修改，本次变更未执行"
	unavailableMsg   = "定时任务服务仅在宿主机或 Linux 开发容器内可用"
)

// Deps 定时任务域的装配依赖；Available 为 false 时不打开数据库也不启动调度器。
type Deps struct {
	Available      bool
	DBPath         string
	LogsDir        string
	Accounts       seam.SystemAccounts
	GroupIDs       func(context.Context, string) ([]uint32, error)
	Logs           seam.Logs
	AgentAuthorize func(context.Context) error
	Now            func() time.Time

	// 域内测试注入口，装配层不设值。
	runner    Runner
	lookupBin func(string) (string, error)
}

// Stack 暴露装配后的 HTTP 子路由器、Agent 门面与统一关闭入口。
type Stack struct {
	Router      http.Handler
	Agent       *AgentFacade
	CloseEvents func()
	Close       func(context.Context) error

	service *service
}

// Assemble 装配定时任务域；启动时将遗留 running 记录恢复为 interrupted 并开启调度循环。
func Assemble(deps Deps) (*Stack, error) {
	if !deps.Available {
		return &Stack{
			Router: newRouter(nil, false),
			Agent:  &AgentFacade{authorize: deps.AgentAuthorize},
			Close:  func(context.Context) error { return nil },
		}, nil
	}

	nowFn := deps.Now
	if nowFn == nil {
		nowFn = time.Now
	}
	store, err := OpenStore(deps.DBPath, deps.LogsDir, nowFn)
	if err != nil {
		return nil, err
	}
	recovered, err := store.RecoverInterrupted()
	if err != nil {
		_ = store.Close()
		return nil, fmt.Errorf("恢复遗留定时执行记录失败：%w", err)
	}
	if recovered > 0 && deps.Logs != nil {
		deps.Logs.Runtime("info", "cron", fmt.Sprintf("面板启动已将 %d 条遗留执行记录标记为中断", recovered))
	}

	runner := deps.runner
	if runner == nil {
		runner = NewHostRunner(deps.Accounts, deps.GroupIDs)
	}
	sched := NewScheduler(store, runner, deps.Logs, SchedulerOptions{Now: deps.Now})
	sched.Start()

	svc := &service{
		store:     store,
		sched:     sched,
		accounts:  deps.Accounts,
		logs:      deps.Logs,
		now:       nowFn,
		lookupBin: deps.lookupBin,
	}
	agent := &AgentFacade{
		service:   svc,
		authorize: deps.AgentAuthorize,
	}
	return &Stack{
		Router:      newRouter(svc, true),
		Agent:       agent,
		CloseEvents: store.events.close,
		Close:       svc.Close,
		service:     svc,
	}, nil
}

type service struct {
	store     *Store
	sched     *Scheduler
	accounts  seam.SystemAccounts
	logs      seam.Logs
	now       func() time.Time
	lookupBin func(string) (string, error)

	// mu 串行化任务配置的读-校验-写与启停变更，确保 UpdatedAt 单调递增及审批防漂移原子生效。
	// 锁序：service.mu -> Scheduler.mu -> Store.mu。
	mu        sync.Mutex
	closeOnce sync.Once
	closeErr  error
	closeDone chan struct{}
}

// Close 先停止调度器并等待在途进程组退出，再关闭底层 SQLite 数据库。
func (s *service) Close(ctx context.Context) error {
	s.closeOnce.Do(func() {
		s.closeDone = make(chan struct{})
		s.sched.stop()
		s.store.events.close()
		go func() {
			defer close(s.closeDone)
			s.closeErr = errors.Join(s.sched.Close(nil), s.store.Close())
		}()
	})
	if ctx == nil {
		<-s.closeDone
		return s.closeErr
	}
	select {
	case <-s.closeDone:
		return s.closeErr
	case <-ctx.Done():
		return fmt.Errorf("等待定时任务排空超时：%w", ctx.Err())
	}
}

func (s *service) List(_ context.Context) (contract.ScheduledJobListReport, error) {
	jobs, err := s.store.ListJobs()
	if err != nil {
		return contract.ScheduledJobListReport{}, err
	}
	nowLocal := s.now().In(time.Local)
	out := make([]contract.ScheduledJob, 0, len(jobs))
	for _, job := range jobs {
		view, err := s.buildJobView(job, nowLocal)
		if err != nil {
			return contract.ScheduledJobListReport{}, err
		}
		out = append(out, view)
	}
	return contract.ScheduledJobListReport{
		Jobs:      out,
		ServerNow: formatTimestamp(nowLocal),
		Timezone:  localTimezone(),
	}, nil
}

func (s *service) Get(_ context.Context, id string) (contract.ScheduledJob, error) {
	jobID, err := requireJobID(id)
	if err != nil {
		return contract.ScheduledJob{}, err
	}
	job, ok, err := s.store.GetJob(jobID)
	if err != nil {
		return contract.ScheduledJob{}, err
	}
	if !ok {
		return contract.ScheduledJob{}, ErrNotFound
	}
	return s.buildJobView(job, s.now().In(time.Local))
}

func (s *service) Create(ctx context.Context, input JobMutationInput) (contract.ScheduledJob, error) {
	s.mu.Lock()
	defer s.mu.Unlock()

	validated, err := ValidateJobInput(ctx, input, nil, s.accounts, s.lookupBin)
	if err != nil {
		return contract.ScheduledJob{}, err
	}
	now := s.now()
	ts := formatTimestamp(now)
	job := StoredJob{
		ID:             randomid.UUIDv4(),
		Name:           validated.Name,
		Description:    validated.Description,
		Enabled:        validated.Enabled,
		Schedule:       validated.Schedule,
		Payload:        validated.Payload,
		RunAs:          validated.RunAs,
		WorkingDir:     validated.WorkingDir,
		TimeoutSeconds: validated.TimeoutSeconds,
		OverlapPolicy:  validated.OverlapPolicy,
		Env:            validated.Env,
		CreatedAt:      ts,
		UpdatedAt:      ts,
	}
	if err := s.store.CreateJob(job); err != nil {
		return contract.ScheduledJob{}, err
	}
	s.sched.NotifyChanged()
	return s.buildJobView(job, now.In(time.Local))
}

func (s *service) Update(ctx context.Context, id string, input JobMutationInput, patch *AgentUpdate) (contract.ScheduledJob, error) {
	jobID, err := requireJobID(id)
	if err != nil {
		return contract.ScheduledJob{}, err
	}

	s.mu.Lock()
	defer s.mu.Unlock()

	existing, ok, err := s.store.GetJob(jobID)
	if err != nil {
		return contract.ScheduledJob{}, err
	}
	if !ok {
		return contract.ScheduledJob{}, ErrNotFound
	}

	expected := strings.TrimSpace(input.ExpectedUpdatedAt)
	if patch != nil {
		if expected == "" {
			return contract.ScheduledJob{}, shared.Conflict("缺少审批计划修订版本，本次变更未执行")
		}
		if existing.UpdatedAt != expected {
			return contract.ScheduledJob{}, shared.Conflict(errApprovalDrift)
		}
	} else if expected != "" {
		if existing.UpdatedAt != expected {
			return contract.ScheduledJob{}, ErrConflict
		}
	} else {
		expected = existing.UpdatedAt
	}

	var validated ValidatedJob
	if patch != nil {
		validated, _, err = s.validateAgentUpdate(ctx, existing, *patch)
	} else {
		validated, err = ValidateJobInput(ctx, input, &existing, s.accounts, s.lookupBin)
	}
	if err != nil {
		return contract.ScheduledJob{}, err
	}

	now := s.now()
	updated := StoredJob{
		ID:             existing.ID,
		Name:           validated.Name,
		Description:    validated.Description,
		Enabled:        validated.Enabled,
		Schedule:       validated.Schedule,
		Payload:        validated.Payload,
		RunAs:          validated.RunAs,
		WorkingDir:     validated.WorkingDir,
		TimeoutSeconds: validated.TimeoutSeconds,
		OverlapPolicy:  validated.OverlapPolicy,
		Env:            validated.Env,
		CreatedAt:      existing.CreatedAt,
		UpdatedAt:      nextTimestamp(existing.UpdatedAt, now),
	}
	// 配置提交与调度器校验修订、受理执行互斥。耗时的输入校验在调度锁外完成。
	s.sched.mu.Lock()
	err = s.store.UpdateJob(updated, expected)
	s.sched.mu.Unlock()
	if err != nil {
		if patch != nil && errors.Is(err, ErrConflict) {
			return contract.ScheduledJob{}, shared.Conflict(errApprovalDrift)
		}
		return contract.ScheduledJob{}, err
	}
	s.sched.NotifyChanged()
	return s.buildJobView(updated, now.In(time.Local))
}

func (s *service) Toggle(ctx context.Context, id string, enabled bool) (contract.ScheduledJob, error) {
	return s.toggle(ctx, id, enabled, "")
}

func (s *service) toggle(_ context.Context, id string, enabled bool, expectedUpdatedAt string) (contract.ScheduledJob, error) {
	jobID, err := requireJobID(id)
	if err != nil {
		return contract.ScheduledJob{}, err
	}

	s.mu.Lock()
	defer s.mu.Unlock()

	existing, ok, err := s.store.GetJob(jobID)
	if err != nil {
		return contract.ScheduledJob{}, err
	}
	if !ok {
		return contract.ScheduledJob{}, ErrNotFound
	}
	if expected := strings.TrimSpace(expectedUpdatedAt); expected != "" && existing.UpdatedAt != expected {
		return contract.ScheduledJob{}, shared.Conflict(errApprovalDrift)
	}
	now := s.now()
	s.sched.mu.Lock()
	updated, err := s.store.SetEnabled(jobID, enabled, nextTimestamp(existing.UpdatedAt, now))
	s.sched.mu.Unlock()
	if err != nil {
		return contract.ScheduledJob{}, err
	}
	s.sched.NotifyChanged()
	return s.buildJobView(updated, now.In(time.Local))
}

func (s *service) Delete(ctx context.Context, id string) error {
	return s.deleteWithExpected(ctx, id, "")
}

func (s *service) deleteWithExpected(_ context.Context, id, expectedUpdatedAt string) error {
	jobID, err := requireJobID(id)
	if err != nil {
		return err
	}
	if expected := strings.TrimSpace(expectedUpdatedAt); expected != "" {
		s.mu.Lock()
		defer s.mu.Unlock()
		existing, ok, err := s.store.GetJob(jobID)
		if err != nil {
			return err
		}
		if !ok {
			return ErrNotFound
		}
		if existing.UpdatedAt != expected {
			return shared.Conflict(errApprovalDrift)
		}
	}
	return s.sched.DeleteJobSafe(jobID)
}

func (s *service) Preview(_ context.Context, expr string) (contract.CronPreviewReport, error) {
	nowLocal := s.now().In(time.Local)
	sched, err := ParseSchedule(expr)
	if err != nil {
		return contract.CronPreviewReport{}, shared.InvalidRequest(err.Error())
	}
	nextRuns, err := previewNextRuns(sched.String(), nowLocal, 3)
	if err != nil {
		return contract.CronPreviewReport{}, err
	}
	return contract.CronPreviewReport{
		Expression: sched.String(),
		Timezone:   localTimezone(),
		NextRuns:   nextRuns,
	}, nil
}

func (s *service) RunNow(ctx context.Context, jobID, trigger, requestID string) (contract.ScheduledRun, error) {
	return s.runNowWithExpected(ctx, jobID, trigger, requestID, "")
}

func (s *service) runNowWithExpected(ctx context.Context, jobID, trigger, requestID, expectedUpdatedAt string) (contract.ScheduledRun, error) {
	id, err := requireJobID(jobID)
	if err != nil {
		return contract.ScheduledRun{}, err
	}
	if requestID != "" || trigger == "agent" {
		if err := validateRunRequestID(requestID); err != nil {
			return contract.ScheduledRun{}, err
		}
	}
	if expected := strings.TrimSpace(expectedUpdatedAt); expected != "" {
		s.mu.Lock()
		defer s.mu.Unlock()
		existing, ok, err := s.store.GetJob(id)
		if err != nil {
			return contract.ScheduledRun{}, err
		}
		if !ok {
			return contract.ScheduledRun{}, ErrNotFound
		}
		if existing.UpdatedAt != expected {
			return contract.ScheduledRun{}, shared.Conflict(errApprovalDrift)
		}
	}
	run, err := s.sched.TriggerManual(ctx, id, trigger, requestID)
	if err != nil {
		return contract.ScheduledRun{}, err
	}
	return ToContractRun(run), nil
}

func (s *service) LookupRun(jobID, key string) (*contract.ScheduledRun, error) {
	id, err := requireJobID(jobID)
	if err != nil {
		return nil, err
	}
	if err := validateRunRequestID(key); err != nil {
		return nil, err
	}
	run, found, err := s.store.LookupRun(id, key)
	if err != nil || !found {
		return nil, err
	}
	view := ToContractRun(run)
	return &view, nil
}

func (s *service) ListRuns(_ context.Context, jobID string, limit int) ([]contract.ScheduledRun, error) {
	id, err := requireJobID(jobID)
	if err != nil {
		return nil, err
	}
	if _, ok, err := s.store.GetJob(id); err != nil {
		return nil, err
	} else if !ok {
		return nil, ErrNotFound
	}
	runs, err := s.store.ListRuns(id, limit)
	if err != nil {
		return nil, err
	}
	out := make([]contract.ScheduledRun, 0, len(runs))
	for _, run := range runs {
		out = append(out, ToContractRun(run))
	}
	return out, nil
}

func (s *service) RunLogs(_ context.Context, jobID, runID string, offset, windowBytes int64) (contract.CronRunLogsPage, error) {
	if !isSafePathSegment(jobID) || !isSafePathSegment(runID) {
		return contract.CronRunLogsPage{}, ErrRunNotFound
	}
	if offset < 0 {
		return contract.CronRunLogsPage{}, shared.InvalidRequest("日志偏移量不能为负数")
	}
	if windowBytes <= 0 {
		windowBytes = DefaultHTTPLogWindowBytes
	}
	run, ok, err := s.store.GetRun(jobID, runID)
	if err != nil {
		return contract.CronRunLogsPage{}, err
	}
	if !ok {
		return contract.CronRunLogsPage{}, ErrRunNotFound
	}
	logPath := filepath.Join(s.store.logsDir, jobID, runID+".log")
	page, err := tasklog.ReadPage(logPath, offset, windowBytes)
	if err != nil {
		return contract.CronRunLogsPage{}, err
	}
	if page.Next < page.Total || run.Status == "running" && !run.ResultPending {
		deferIncompleteRune(&page)
	}
	for i, line := range page.Lines {
		page.Lines[i] = strings.ToValidUTF8(line, "�")
	}
	return contract.CronRunLogsPage{
		Lines:         page.Lines,
		Next:          page.Next,
		Total:         page.Total,
		Truncated:     run.LogTruncated,
		Status:        run.Status,
		ResultPending: run.ResultPending,
	}, nil
}

// 页尾最多有三个字节属于尚未读完的字符。保留原文件偏移，等下一页一起解码。
func deferIncompleteRune(page *tasklog.Page) {
	if len(page.Lines) == 0 {
		return
	}
	last := len(page.Lines) - 1
	line := page.Lines[last]
	for i := len(line) - 1; i >= 0 && len(line)-i < utf8.UTFMax; i-- {
		if !utf8.RuneStart(line[i]) {
			continue
		}
		if !utf8.FullRuneInString(line[i:]) {
			page.Next -= int64(len(line) - i)
			if i == 0 {
				page.Lines = page.Lines[:last]
			} else {
				page.Lines[last] = line[:i]
			}
		}
		return
	}
}

func (s *service) CancelRun(_ context.Context, jobID, runID string) (contract.ScheduledRun, error) {
	if !isSafePathSegment(jobID) || !isSafePathSegment(runID) {
		return contract.ScheduledRun{}, ErrRunNotFound
	}
	run, ok, err := s.store.GetRun(jobID, runID)
	if err != nil {
		return contract.ScheduledRun{}, err
	}
	if !ok {
		return contract.ScheduledRun{}, ErrRunNotFound
	}
	if run.ResultPending {
		return contract.ScheduledRun{}, shared.Conflict(pendingCancelMessage)
	}
	if run.Status != "running" {
		return contract.ScheduledRun{}, shared.Conflict("该执行记录已结束，无法中止")
	}
	if err := s.sched.CancelRun(jobID, runID); err != nil {
		if latest, found, getErr := s.store.GetRun(jobID, runID); getErr == nil && found {
			if latest.ResultPending {
				return contract.ScheduledRun{}, shared.Conflict(pendingCancelMessage)
			}
			if latest.Status != "running" {
				return contract.ScheduledRun{}, shared.Conflict("该执行记录已结束，无法中止")
			}
		}
		return contract.ScheduledRun{}, err
	}
	return ToContractRun(run), nil
}

func (s *service) buildJobView(job StoredJob, nowLocal time.Time) (contract.ScheduledJob, error) {
	var nextRunAt *string
	if job.Enabled {
		if sched, err := ParseSchedule(job.Schedule); err == nil {
			if next, nextErr := sched.NextAfter(nowLocal); nextErr == nil {
				formatted := next.Format(time.RFC3339)
				nextRunAt = &formatted
			}
		}
	}
	runs, err := s.store.currentRuns(job.ID)
	if err != nil {
		return contract.ScheduledJob{}, err
	}
	var lastRun *StoredRun
	if len(runs) > 0 {
		lastRun = &runs[0]
	}
	view := ToContractJob(job, nextRunAt, lastRun)
	view.ActiveRuns = []contract.ScheduledRun{}
	for _, r := range runs {
		if r.Status == "running" {
			view.ActiveRuns = append(view.ActiveRuns, ToContractRun(r))
		}
	}
	return view, nil
}

func previewNextRuns(expr string, nowLocal time.Time, count int) ([]string, error) {
	runs, err := PreviewSchedule(expr, nowLocal, count)
	if err != nil {
		return nil, shared.InvalidRequest(err.Error())
	}
	out := make([]string, 0, len(runs))
	for _, t := range runs {
		out = append(out, t.Format(time.RFC3339))
	}
	return out, nil
}

// 系统 /etc/localtime 加载的位置名为 Local。缩写不能确定时区，此时各时间戳自带偏移。
func localTimezone() string {
	name := time.Local.String()
	if name == "UTC" || strings.Contains(name, "/") {
		return name
	}
	return "Local"
}

func nextTimestamp(prev string, now time.Time) string {
	ts := formatTimestamp(now)
	if prev == "" || ts > prev {
		return ts
	}
	if parsed, err := parseTimestamp(prev); err == nil {
		return formatTimestamp(parsed.Add(time.Microsecond))
	}
	return ts
}

func requireJobID(raw string) (string, error) {
	id := strings.TrimSpace(raw)
	if !isSafePathSegment(id) {
		return "", shared.InvalidRequest("定时任务标识无效")
	}
	return id, nil
}
