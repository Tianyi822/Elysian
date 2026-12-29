package cron

import (
	"bytes"
	"context"
	"crypto/sha256"
	"encoding/hex"
	"encoding/json"
	"fmt"
	"io"
	"sort"
	"strconv"
	"strings"
	"time"

	"elysian/server/internal/contract"
	"elysian/server/internal/shared"
)

const (
	// AgentMaxListJobs Agent 查询定时任务列表的条数上限。
	AgentMaxListJobs = 200
	// AgentLogWindowBytes Agent 分页读取单次执行日志的字节窗口上限（32 KiB）。
	AgentLogWindowBytes int64 = 32 << 10
)

// AgentListQuery 供 Ely 查询定时任务列表时的筛选参数。
type AgentListQuery struct {
	Enabled *bool  `json:"enabled,omitempty"`
	Query   string `json:"query,omitempty"`
}

// AgentJobSummary 用于列表和变更回执；脚本、启动参数及环境变量只在详情中提供。
type AgentJobSummary struct {
	ID           string                        `json:"id"`
	Name         string                        `json:"name"`
	Enabled      bool                          `json:"enabled"`
	Schedule     string                        `json:"schedule"`
	RunAs        string                        `json:"runAs"`
	PayloadMode  string                        `json:"payloadMode"`
	NextRunAt    *string                       `json:"nextRunAt"`
	LastRun      *contract.ScheduledRunSummary `json:"lastRun"`
	PendingCount int                           `json:"pendingCount,omitempty"`
	ActiveCount  int                           `json:"activeCount"`
	UpdatedAt    string                        `json:"updatedAt"`
}

func SummarizeJob(job contract.ScheduledJob) AgentJobSummary {
	pending := 0
	for _, run := range job.ActiveRuns {
		if run.ResultPending {
			pending++
		}
	}
	return AgentJobSummary{
		ID: job.ID, Name: job.Name, Enabled: job.Enabled, Schedule: job.Schedule, RunAs: job.RunAs,
		PayloadMode: job.Payload.Mode, NextRunAt: job.NextRunAt, LastRun: job.LastRun,
		PendingCount: pending, ActiveCount: len(job.ActiveRuns) - pending, UpdatedAt: job.UpdatedAt,
	}
}

// AgentListResult 供 Ely 消费的有界定时任务列表回执。
type AgentListResult struct {
	Jobs      []AgentJobSummary `json:"jobs"`
	Timezone  string            `json:"timezone"`
	Truncated bool              `json:"truncated"`
}

// AgentJobDetail 供 Ely 消费的单个任务详情回执；敏感环境变量仅以键名列表暴露。
type AgentJobDetail struct {
	Job           contract.ScheduledJob `json:"job"`
	SecretEnvKeys []string              `json:"secretEnvKeys"`
}

// ProjectToolResult 按本次调用的字节预算保留完整条目，计入外壳、分隔符和转义。
// 最后一条恰好可容纳时还要计入 false 相比 true 多的一字节。
func (r AgentListResult) ProjectToolResult(maxBytes int) (any, bool) {
	jobs := r.Jobs
	alreadyTruncated := r.Truncated
	r.Jobs, r.Truncated = jobs[:0], true
	header, _ := json.Marshal(r)
	size := len(header)
	for i, job := range jobs {
		raw, _ := json.Marshal(job)
		size += len(raw)
		if i > 0 {
			size++
		}
		if size > maxBytes || (size == maxBytes && i == len(jobs)-1 && !alreadyTruncated) {
			return r, true
		}
		r.Jobs = jobs[:i+1]
	}
	r.Truncated = alreadyTruncated
	return r, r.Truncated
}

func (r AgentJobDetail) ProjectToolResult(maxBytes int) (any, bool) {
	if raw, _ := json.Marshal(r); len(raw) <= maxBytes {
		return r, false
	}
	summary, _ := SummarizeJob(r.Job).ProjectToolResult(maxBytes - len(`{"job":,"truncated":true}`))
	return map[string]any{"job": summary, "truncated": true}, true
}

// 超长规则等也不应让已落库的变更因回执超限而报错。
func (r AgentJobSummary) ProjectToolResult(maxBytes int) (any, bool) {
	if raw, _ := json.Marshal(r); len(raw) <= maxBytes {
		return r, false
	}
	return map[string]any{"id": r.ID, "enabled": r.Enabled, "truncated": true}, true
}

// AgentRunsResult 供 Ely 消费的定时执行历史回执。
type AgentRunsResult struct {
	Runs []contract.ScheduledRun `json:"runs"`
}

// AgentRunLogsResult 供 Ely 消费的有界执行日志分页回执。
type AgentRunLogsResult struct {
	ResultPending bool     `json:"resultPending,omitempty"`
	Lines         []string `json:"lines"`
	Next          int64    `json:"next"`
	Total         int64    `json:"total"`
	Truncated     bool     `json:"truncated"`
	Status        string   `json:"status"`
}

// AgentFacade 为 Kardia cron 工具层提供受授权约束的窄门面。
type AgentFacade struct {
	service   *service
	authorize func(context.Context) error
}

// Available 返回定时任务域服务是否已就绪。
func (f *AgentFacade) Available() bool {
	return f != nil && f.service != nil
}

func (f *AgentFacade) check(ctx context.Context) error {
	if err := f.checkAvailable(ctx); err != nil {
		return err
	}
	return f.authorize(ctx)
}

// checkAvailable 校验上下文与门面装配状态，不消费单次派发授权票据。
// 审批计划预构建由装配层注入 Harness，在用户批准和派发票据签发前执行。
func (f *AgentFacade) checkAvailable(ctx context.Context) error {
	if ctx == nil {
		return shared.Unavailable("定时任务上下文不可用")
	}
	if err := ctx.Err(); err != nil {
		return err
	}
	if !f.Available() || f.authorize == nil {
		return shared.Unavailable("定时任务能力未就绪")
	}
	return nil
}

// List 按可选条件筛选定时任务，最多返回 200 条并标记 truncated。
func (f *AgentFacade) List(ctx context.Context, query AgentListQuery) (AgentListResult, error) {
	if err := f.check(ctx); err != nil {
		return AgentListResult{}, err
	}
	report, err := f.service.List(ctx)
	if err != nil {
		return AgentListResult{}, err
	}
	q := strings.ToLower(strings.TrimSpace(query.Query))
	matched := make([]AgentJobSummary, 0, min(AgentMaxListJobs, len(report.Jobs)))
	truncated := false
	for _, job := range report.Jobs {
		if query.Enabled != nil && job.Enabled != *query.Enabled {
			continue
		}
		if q != "" && !matchesAgentQuery(job, q) {
			continue
		}
		if len(matched) >= AgentMaxListJobs {
			truncated = true
			break
		}
		matched = append(matched, SummarizeJob(job))
	}
	return AgentListResult{
		Jobs:      matched,
		Timezone:  report.Timezone,
		Truncated: truncated,
	}, nil
}

// Get 返回单个定时任务配置详情；敏感环境变量从 Job.Env 中剔除并仅在 SecretEnvKeys 中列出键名。
func (f *AgentFacade) Get(ctx context.Context, id string) (AgentJobDetail, error) {
	if err := f.check(ctx); err != nil {
		return AgentJobDetail{}, err
	}
	jobID, err := requireJobID(id)
	if err != nil {
		return AgentJobDetail{}, err
	}
	stored, ok, err := f.service.store.GetJob(jobID)
	if err != nil {
		return AgentJobDetail{}, err
	}
	if !ok {
		return AgentJobDetail{}, ErrNotFound
	}
	view, err := f.service.buildJobView(stored, f.service.now().In(time.Local))
	if err != nil {
		return AgentJobDetail{}, err
	}
	plainEnv := make([]contract.CronEnvView, 0, len(view.Env))
	secretKeys := make([]string, 0)
	for _, item := range view.Env {
		if item.Secret {
			secretKeys = append(secretKeys, item.Key)
			continue
		}
		plainEnv = append(plainEnv, item)
	}
	sort.Strings(secretKeys)
	view.Env = plainEnv
	return AgentJobDetail{
		Job:           view,
		SecretEnvKeys: secretKeys,
	}, nil
}

// RunsList 查询指定任务最近执行记录（上限 50 条）。
func (f *AgentFacade) RunsList(ctx context.Context, jobID string, limit int) (AgentRunsResult, error) {
	if err := f.check(ctx); err != nil {
		return AgentRunsResult{}, err
	}
	runs, err := f.service.ListRuns(ctx, jobID, limit)
	if err != nil {
		return AgentRunsResult{}, err
	}
	return AgentRunsResult{Runs: runs}, nil
}

// RunLogs 按字节偏移分页读取单次执行日志（单窗口上限 32 KiB，超限或截断置 truncated=true）。
func (f *AgentFacade) RunLogs(ctx context.Context, jobID, runID string, offset int64) (AgentRunLogsResult, error) {
	if err := f.check(ctx); err != nil {
		return AgentRunLogsResult{}, err
	}
	page, err := f.service.RunLogs(ctx, jobID, runID, offset, AgentLogWindowBytes)
	if err != nil {
		return AgentRunLogsResult{}, err
	}
	lines := page.Lines
	if lines == nil {
		lines = []string{}
	}
	return AgentRunLogsResult{
		Lines:         lines,
		Next:          page.Next,
		Total:         page.Total,
		Truncated:     page.Truncated || page.Next < page.Total,
		Status:        page.Status,
		ResultPending: page.ResultPending,
	}, nil
}

// Create 由 Ely 经审批后创建定时任务；强制禁止提交敏感环境变量。
func (f *AgentFacade) Create(ctx context.Context, input JobMutationInput) (contract.ScheduledJob, error) {
	if err := f.check(ctx); err != nil {
		return contract.ScheduledJob{}, err
	}
	input.ForAgent = true
	return f.service.Create(ctx, input)
}

// Update 由 Ely 经审批后更新定时任务；强制校验 expectedUpdatedAt 防漂移并自动保留原敏感环境变量。
func (f *AgentFacade) Update(ctx context.Context, id string, input JobMutationInput) (contract.ScheduledJob, error) {
	if err := f.check(ctx); err != nil {
		return contract.ScheduledJob{}, err
	}
	input.ForAgent = true
	return f.service.Update(ctx, id, input, true)
}

// PanelList 供面板 HTTP 适配器经统一工具通道读取完整任务列表（不截断、保留视图结构）。
func (f *AgentFacade) PanelList(ctx context.Context) (contract.ScheduledJobListReport, error) {
	if err := f.check(ctx); err != nil {
		return contract.ScheduledJobListReport{}, err
	}
	return f.service.List(ctx)
}

// PanelGet 供面板 HTTP 适配器读取任务详情，保留敏感环境变量的脱敏占位条目。
func (f *AgentFacade) PanelGet(ctx context.Context, id string) (contract.ScheduledJob, error) {
	if err := f.check(ctx); err != nil {
		return contract.ScheduledJob{}, err
	}
	return f.service.Get(ctx, id)
}

// PanelRunsList 供面板 HTTP 适配器读取任务执行历史切片。
func (f *AgentFacade) PanelRunsList(ctx context.Context, jobID string, limit int) ([]contract.ScheduledRun, error) {
	if err := f.check(ctx); err != nil {
		return nil, err
	}
	return f.service.ListRuns(ctx, jobID, limit)
}

// PanelRunLogs 供面板 HTTP 适配器按 64 KiB 窗口读取执行日志。
func (f *AgentFacade) PanelRunLogs(ctx context.Context, jobID, runID string, offset int64) (contract.CronRunLogsPage, error) {
	if err := f.check(ctx); err != nil {
		return contract.CronRunLogsPage{}, err
	}
	return f.service.RunLogs(ctx, jobID, runID, offset, DefaultHTTPLogWindowBytes)
}

// PanelRunNow 供面板 HTTP 适配器手动触发一次执行（trigger 固定为 manual）。
func (f *AgentFacade) PanelRunNow(ctx context.Context, jobID, requestID string) (contract.ScheduledRun, error) {
	if err := f.check(ctx); err != nil {
		return contract.ScheduledRun{}, err
	}
	return f.service.RunNow(ctx, jobID, "manual", requestID)
}

// Toggle 由 Ely 经审批后启用或停用指定定时任务。
func (f *AgentFacade) Toggle(ctx context.Context, id string, enabled bool) (contract.ScheduledJob, error) {
	return f.ToggleIfUnchanged(ctx, id, enabled, "")
}

// ToggleIfUnchanged 在给定 expectedUpdatedAt 时于锁内原子核验任务未被修改后再切换启停状态。
func (f *AgentFacade) ToggleIfUnchanged(ctx context.Context, id string, enabled bool, expectedUpdatedAt string) (contract.ScheduledJob, error) {
	if err := f.check(ctx); err != nil {
		return contract.ScheduledJob{}, err
	}
	return f.service.toggle(ctx, id, enabled, expectedUpdatedAt)
}

// Delete 由 Ely 经审批后删除指定定时任务（运行中拒绝）。
func (f *AgentFacade) Delete(ctx context.Context, id string) error {
	return f.DeleteIfUnchanged(ctx, id, "")
}

// DeleteIfUnchanged 在给定 expectedUpdatedAt 时于锁内原子核验任务未被修改后再删除。
func (f *AgentFacade) DeleteIfUnchanged(ctx context.Context, id, expectedUpdatedAt string) error {
	if err := f.check(ctx); err != nil {
		return err
	}
	return f.service.deleteWithExpected(ctx, id, expectedUpdatedAt)
}

// RunNow 由 Ely 经审批后立即异步触发一次执行（trigger 固定为 agent），支持 requestID 幂等重放。
func (f *AgentFacade) RunNow(ctx context.Context, jobID, requestID string) (contract.ScheduledRun, error) {
	return f.RunNowIfUnchanged(ctx, jobID, requestID, "")
}

// RunNowIfUnchanged 在给定 expectedUpdatedAt 时于锁内原子核验任务未被修改后再立即触发执行。
func (f *AgentFacade) RunNowIfUnchanged(ctx context.Context, jobID, requestID, expectedUpdatedAt string) (contract.ScheduledRun, error) {
	if err := f.check(ctx); err != nil {
		return contract.ScheduledRun{}, err
	}
	return f.service.runNowWithExpected(ctx, jobID, "agent", requestID, expectedUpdatedAt)
}

// RunCancel 由 Ely 经审批后中止指定运行中实例及其进程组。
func (f *AgentFacade) RunCancel(ctx context.Context, jobID, runID string) (contract.ScheduledRun, error) {
	if err := f.check(ctx); err != nil {
		return contract.ScheduledRun{}, err
	}
	return f.service.CancelRun(ctx, jobID, runID)
}

// PreparePlan 为 6 个写/控定时任务工具构造冻结的审批计划与稳定 SHA-256 摘要。
// 该方法在审批与工具派发之前由装配层调用（与 docker.DescribeContainer 同口径），不消费单次派发授权票据。
func (f *AgentFacade) PreparePlan(ctx context.Context, toolName string, rawArgs []byte) (*contract.CronPlan, error) {
	if err := f.checkAvailable(ctx); err != nil {
		return nil, err
	}
	nowLocal := f.service.now().In(time.Local)

	var plan contract.CronPlan
	switch toolName {
	case "cron_create":
		var body jobRequestBody
		if err := decodeStrictArgs(rawArgs, &body); err != nil {
			return nil, err
		}
		validated, err := ValidateJobInput(ctx, body.toMutationInput(true), nil, f.service.accounts, f.service.lookupBin)
		if err != nil {
			return nil, err
		}
		nextRuns, err := previewNextRuns(validated.Schedule, nowLocal, 3)
		if err != nil {
			return nil, err
		}
		enabled := validated.Enabled
		plan = contract.CronPlan{
			Action:         toolName,
			JobName:        validated.Name,
			Schedule:       validated.Schedule,
			NextRuns:       nextRuns,
			PayloadMode:    validated.Payload.Mode,
			Runtime:        validated.Payload.Runtime,
			Content:        validated.Payload.Content,
			FilePath:       validated.Payload.FilePath,
			Interpreter:    validated.Payload.Interpreter,
			Args:           nonNilStrings(validated.Payload.Args),
			RunAs:          validated.RunAs,
			WorkingDir:     validated.WorkingDir,
			TimeoutSeconds: validated.TimeoutSeconds,
			OverlapPolicy:  validated.OverlapPolicy,
			Enabled:        &enabled,
			Env:            nonSecretPlanEnv(validated.Env),
			Diffs:          []contract.CronPlanDiff{},
			Impact:         fmt.Sprintf("将创建定时任务「%s」，以 %s 身份按规则 %s 在宿主机执行命令或脚本。", validated.Name, validated.RunAs, validated.Schedule),
		}

	case "cron_update":
		var body struct {
			ID                string                  `json:"id"`
			Name              string                  `json:"name"`
			Description       string                  `json:"description"`
			Enabled           *bool                   `json:"enabled"`
			Schedule          string                  `json:"schedule"`
			Payload           contract.CronPayload    `json:"payload"`
			RunAs             string                  `json:"runAs"`
			WorkingDir        string                  `json:"workingDir"`
			TimeoutSeconds    *int                    `json:"timeoutSeconds"`
			OverlapPolicy     string                  `json:"overlapPolicy"`
			Env               []contract.CronEnvInput `json:"env"`
			ExpectedUpdatedAt string                  `json:"expectedUpdatedAt"`
		}
		if err := decodeStrictArgs(rawArgs, &body); err != nil {
			return nil, err
		}
		jobID, err := requireJobID(body.ID)
		if err != nil {
			return nil, err
		}
		existing, ok, err := f.service.store.GetJob(jobID)
		if err != nil {
			return nil, err
		}
		if !ok {
			return nil, ErrNotFound
		}
		if expected := strings.TrimSpace(body.ExpectedUpdatedAt); expected != "" && expected != existing.UpdatedAt {
			return nil, shared.Conflict(errApprovalDrift)
		}
		input := JobMutationInput{
			Name:           body.Name,
			Description:    body.Description,
			Enabled:        body.Enabled,
			Schedule:       body.Schedule,
			Payload:        body.Payload,
			RunAs:          body.RunAs,
			WorkingDir:     body.WorkingDir,
			TimeoutSeconds: body.TimeoutSeconds,
			OverlapPolicy:  body.OverlapPolicy,
			Env:            body.Env,
			ForAgent:       true,
		}
		validated, err := ValidateJobInput(ctx, input, &existing, f.service.accounts, f.service.lookupBin)
		if err != nil {
			return nil, err
		}
		nextRuns := []string{}
		if validated.Enabled {
			nextRuns, err = previewNextRuns(validated.Schedule, nowLocal, 3)
			if err != nil {
				return nil, err
			}
		}
		diffs := diffCronJobs(existing, validated)
		enabled := validated.Enabled
		plan = contract.CronPlan{
			Action:            toolName,
			JobID:             existing.ID,
			JobName:           validated.Name,
			Schedule:          validated.Schedule,
			NextRuns:          nextRuns,
			PayloadMode:       validated.Payload.Mode,
			Runtime:           validated.Payload.Runtime,
			Content:           validated.Payload.Content,
			FilePath:          validated.Payload.FilePath,
			Interpreter:       validated.Payload.Interpreter,
			Args:              nonNilStrings(validated.Payload.Args),
			RunAs:             validated.RunAs,
			WorkingDir:        validated.WorkingDir,
			TimeoutSeconds:    validated.TimeoutSeconds,
			OverlapPolicy:     validated.OverlapPolicy,
			Enabled:           &enabled,
			ExpectedUpdatedAt: existing.UpdatedAt,
			Diffs:             diffs,
			Impact:            fmt.Sprintf("将修改定时任务「%s」（共 %d 处变更），执行前会核对任务版本未发生漂移。", validated.Name, len(diffs)),
		}

	case "cron_toggle":
		var body struct {
			ID      string `json:"id"`
			Enabled *bool  `json:"enabled"`
		}
		if err := decodeStrictArgs(rawArgs, &body); err != nil {
			return nil, err
		}
		jobID, err := requireJobID(body.ID)
		if err != nil {
			return nil, err
		}
		if body.Enabled == nil {
			return nil, shared.InvalidRequest("开关状态须为布尔值")
		}
		existing, ok, err := f.service.store.GetJob(jobID)
		if err != nil {
			return nil, err
		}
		if !ok {
			return nil, ErrNotFound
		}
		nextRuns := []string{}
		actionLabel := "停用"
		if *body.Enabled {
			actionLabel = "启用"
			nextRuns, err = previewNextRuns(existing.Schedule, nowLocal, 3)
			if err != nil {
				return nil, err
			}
		}
		enabled := *body.Enabled
		plan = contract.CronPlan{
			Action:            toolName,
			JobID:             existing.ID,
			JobName:           existing.Name,
			Schedule:          existing.Schedule,
			NextRuns:          nextRuns,
			PayloadMode:       existing.Payload.Mode,
			Runtime:           existing.Payload.Runtime,
			Content:           existing.Payload.Content,
			FilePath:          existing.Payload.FilePath,
			Interpreter:       existing.Payload.Interpreter,
			Args:              nonNilStrings(existing.Payload.Args),
			RunAs:             existing.RunAs,
			WorkingDir:        existing.WorkingDir,
			TimeoutSeconds:    existing.TimeoutSeconds,
			OverlapPolicy:     existing.OverlapPolicy,
			Enabled:           &enabled,
			ExpectedUpdatedAt: existing.UpdatedAt,
			Diffs: []contract.CronPlanDiff{
				{
					Field:  "enabled",
					Label:  "启用状态",
					Before: enabledLabel(existing.Enabled),
					After:  enabledLabel(enabled),
				},
			},
			Impact: fmt.Sprintf("将%s定时任务「%s」。", actionLabel, existing.Name),
		}

	case "cron_delete":
		var body struct {
			ID string `json:"id"`
		}
		if err := decodeStrictArgs(rawArgs, &body); err != nil {
			return nil, err
		}
		jobID, err := requireJobID(body.ID)
		if err != nil {
			return nil, err
		}
		existing, ok, err := f.service.store.GetJob(jobID)
		if err != nil {
			return nil, err
		}
		if !ok {
			return nil, ErrNotFound
		}
		if f.service.store.hasPending(jobID) {
			return nil, shared.Conflict(pendingMessage)
		}
		if f.service.sched.IsRunning(jobID) {
			return nil, shared.Conflict("该任务正在运行中，请先停止后再删除")
		}
		plan = contract.CronPlan{
			Action:            toolName,
			JobID:             existing.ID,
			JobName:           existing.Name,
			Schedule:          existing.Schedule,
			NextRuns:          []string{},
			PayloadMode:       existing.Payload.Mode,
			Runtime:           existing.Payload.Runtime,
			Content:           existing.Payload.Content,
			FilePath:          existing.Payload.FilePath,
			Interpreter:       existing.Payload.Interpreter,
			Args:              nonNilStrings(existing.Payload.Args),
			RunAs:             existing.RunAs,
			WorkingDir:        existing.WorkingDir,
			TimeoutSeconds:    existing.TimeoutSeconds,
			OverlapPolicy:     existing.OverlapPolicy,
			ExpectedUpdatedAt: existing.UpdatedAt,
			Diffs:             []contract.CronPlanDiff{},
			Impact:            fmt.Sprintf("将永久删除定时任务「%s」及其全部历史执行记录与日志。", existing.Name),
		}

	case "cron_run_now":
		var body struct {
			ID        string       `json:"id"`
			RequestID runRequestID `json:"requestId"`
		}
		if err := decodeStrictArgs(rawArgs, &body); err != nil {
			return nil, err
		}
		jobID, err := requireJobID(body.ID)
		if err != nil {
			return nil, err
		}
		existing, ok, err := f.service.store.GetJob(jobID)
		if err != nil {
			return nil, err
		}
		if !ok {
			return nil, ErrNotFound
		}
		if f.service.store.hasPending(jobID) {
			if body.RequestID == "" {
				return nil, shared.Conflict(pendingMessage)
			}
			if _, found, err := f.service.store.LookupRun(jobID, string(body.RequestID)); err != nil {
				return nil, err
			} else if !found {
				return nil, shared.Conflict(pendingMessage)
			}
		}
		nextRuns := []string{}
		if existing.Enabled {
			nextRuns, _ = previewNextRuns(existing.Schedule, nowLocal, 3)
			if nextRuns == nil {
				nextRuns = []string{}
			}
		}
		plan = contract.CronPlan{
			Action:            toolName,
			JobID:             existing.ID,
			JobName:           existing.Name,
			Schedule:          existing.Schedule,
			NextRuns:          nextRuns,
			PayloadMode:       existing.Payload.Mode,
			Runtime:           existing.Payload.Runtime,
			Content:           existing.Payload.Content,
			FilePath:          existing.Payload.FilePath,
			Interpreter:       existing.Payload.Interpreter,
			Args:              nonNilStrings(existing.Payload.Args),
			RunAs:             existing.RunAs,
			WorkingDir:        existing.WorkingDir,
			TimeoutSeconds:    existing.TimeoutSeconds,
			OverlapPolicy:     existing.OverlapPolicy,
			ExpectedUpdatedAt: existing.UpdatedAt,
			Diffs:             []contract.CronPlanDiff{},
			Impact:            fmt.Sprintf("将立即以 %s 身份在宿主机执行定时任务「%s」一次。", existing.RunAs, existing.Name),
		}

	case "cron_run_cancel":
		var body struct {
			ID    string `json:"id"`
			RunID string `json:"runId"`
		}
		if err := decodeStrictArgs(rawArgs, &body); err != nil {
			return nil, err
		}
		jobID, err := requireJobID(body.ID)
		if err != nil {
			return nil, err
		}
		if !isSafePathSegment(body.RunID) {
			return nil, shared.InvalidRequest("执行记录标识无效")
		}
		existing, ok, err := f.service.store.GetJob(jobID)
		if err != nil {
			return nil, err
		}
		if !ok {
			return nil, ErrNotFound
		}
		run, ok, err := f.service.store.GetRun(jobID, body.RunID)
		if err != nil {
			return nil, err
		}
		if !ok {
			return nil, ErrRunNotFound
		}
		if run.ResultPending {
			return nil, shared.Conflict(pendingCancelMessage)
		}
		if run.Status != "running" {
			return nil, shared.Conflict("该执行记录已结束，无法中止")
		}
		nextRuns := []string{}
		if existing.Enabled {
			nextRuns, err = previewNextRuns(existing.Schedule, nowLocal, 3)
			if err != nil {
				return nil, err
			}
		}
		plan = contract.CronPlan{
			Action: toolName, JobID: existing.ID, JobName: existing.Name, RunID: run.ID,
			Schedule: existing.Schedule, NextRuns: nextRuns,
			PayloadMode: existing.Payload.Mode, Runtime: existing.Payload.Runtime,
			Content: existing.Payload.Content, FilePath: existing.Payload.FilePath,
			Interpreter: existing.Payload.Interpreter, Args: nonNilStrings(existing.Payload.Args),
			RunAs: existing.RunAs, WorkingDir: existing.WorkingDir,
			TimeoutSeconds: existing.TimeoutSeconds, OverlapPolicy: existing.OverlapPolicy,
			Diffs:  []contract.CronPlanDiff{},
			Impact: fmt.Sprintf("仅请求中止定时任务「%s」的执行 %s。所列配置为审批时的任务配置，可能与该次启动配置不同。进程退出后才能确认结果。", existing.Name, run.ID),
		}

	default:
		return nil, shared.InvalidRequest("不支持的定时任务审批工具：" + toolName)
	}

	plan.Timezone = localTimezone()
	digest, err := computePlanDigest(plan)
	if err != nil {
		return nil, err
	}
	plan.Digest = digest
	return &plan, nil
}

func matchesAgentQuery(job contract.ScheduledJob, q string) bool {
	return strings.Contains(strings.ToLower(job.Name), q) ||
		strings.Contains(strings.ToLower(job.Description), q) ||
		strings.Contains(strings.ToLower(job.Schedule), q) ||
		strings.Contains(strings.ToLower(job.Payload.FilePath), q) ||
		strings.Contains(strings.ToLower(job.Payload.Runtime), q) ||
		strings.Contains(strings.ToLower(job.RunAs), q)
}

func decodeStrictArgs(raw []byte, dst any) error {
	if len(bytes.TrimSpace(raw)) == 0 {
		return shared.InvalidRequest("定时任务工具参数无效")
	}
	dec := json.NewDecoder(bytes.NewReader(raw))
	dec.DisallowUnknownFields()
	if err := dec.Decode(dst); err != nil {
		return shared.InvalidRequest("定时任务工具参数无效")
	}
	if err := dec.Decode(&struct{}{}); err != io.EOF {
		return shared.InvalidRequest("定时任务工具参数无效")
	}
	return nil
}

func diffCronJobs(before StoredJob, after ValidatedJob) []contract.CronPlanDiff {
	diffs := make([]contract.CronPlanDiff, 0)
	add := func(field, label, prev, next string) {
		if prev != next {
			diffs = append(diffs, contract.CronPlanDiff{
				Field:  field,
				Label:  label,
				Before: prev,
				After:  next,
			})
		}
	}
	add("name", "任务名称", before.Name, after.Name)
	add("description", "任务备注", before.Description, after.Description)
	add("enabled", "启用状态", enabledLabel(before.Enabled), enabledLabel(after.Enabled))
	add("schedule", "定时规则", before.Schedule, after.Schedule)
	add("payload.mode", "执行模式", before.Payload.Mode, after.Payload.Mode)
	add("payload.runtime", "运行环境", before.Payload.Runtime, after.Payload.Runtime)
	add("payload.content", "脚本内容", before.Payload.Content, after.Payload.Content)
	add("payload.filePath", "文件路径", before.Payload.FilePath, after.Payload.FilePath)
	add("payload.interpreter", "解释器", before.Payload.Interpreter, after.Payload.Interpreter)
	add("payload.args", "文件参数", marshalArgsForDiff(before.Payload.Args), marshalArgsForDiff(after.Payload.Args))
	add("runAs", "执行账号", before.RunAs, after.RunAs)
	add("workingDir", "工作目录", before.WorkingDir, after.WorkingDir)
	add("timeoutSeconds", "超时秒数", strconv.Itoa(before.TimeoutSeconds), strconv.Itoa(after.TimeoutSeconds))
	add("overlapPolicy", "防重叠策略", before.OverlapPolicy, after.OverlapPolicy)
	add("env", "非敏感环境变量", nonSecretEnvSignature(before.Env), nonSecretEnvSignature(after.Env))
	return diffs
}

func marshalArgsForDiff(args []string) string {
	if len(args) == 0 {
		return "[]"
	}
	raw, err := shared.MarshalJSON(args)
	if err != nil {
		return strings.Join(args, " ")
	}
	return string(raw)
}

// nonSecretPlanEnv 仅提取非敏感环境变量并按键名排序，供审批计划展示与摘要绑定。
func nonSecretPlanEnv(envs []StoredEnv) []contract.CronPlanEnv {
	out := make([]contract.CronPlanEnv, 0)
	for _, item := range envs {
		if item.Secret {
			continue
		}
		out = append(out, contract.CronPlanEnv{
			Key:   item.Key,
			Value: item.Value,
		})
	}
	if len(out) == 0 {
		return nil
	}
	sort.Slice(out, func(i, j int) bool {
		return out[i].Key < out[j].Key
	})
	return out
}

// nonSecretEnvSignature 仅对非敏感环境变量构造稳定比对文本，杜绝密钥进入审批计划差异。
func nonSecretEnvSignature(envs []StoredEnv) string {
	pairs := make([]string, 0, len(envs))
	for _, item := range envs {
		if item.Secret {
			continue
		}
		pairs = append(pairs, item.Key+"="+item.Value)
	}
	sort.Strings(pairs)
	return strings.Join(pairs, "\n")
}

func enabledLabel(enabled bool) string {
	if enabled {
		return "启用"
	}
	return "停用"
}

func nonNilStrings(in []string) []string {
	if len(in) == 0 {
		return []string{}
	}
	out := make([]string, len(in))
	copy(out, in)
	return out
}

func computePlanDigest(plan contract.CronPlan) (string, error) {
	plan.Digest = ""
	raw, err := shared.MarshalJSON(plan)
	if err != nil {
		return "", err
	}
	sum := sha256.Sum256(raw)
	return hex.EncodeToString(sum[:]), nil
}
