package contract

// CronPayload 定时任务执行载荷；inline 与 file 字段互斥，JSON 字段与 TS CronPayload 逐字一致。
type CronPayload struct {
	Mode        string   `json:"mode"`
	Runtime     string   `json:"runtime,omitempty"`
	Content     string   `json:"content,omitempty"`
	FilePath    string   `json:"filePath,omitempty"`
	Interpreter string   `json:"interpreter,omitempty"`
	Args        []string `json:"args,omitempty"`
}

// CronEnvView 定时任务查询响应中的环境变量视图；secret 为 true 时 Value 恒为 nil。
type CronEnvView struct {
	Key      string  `json:"key"`
	Value    *string `json:"value"`
	Secret   bool    `json:"secret"`
	HasValue bool    `json:"hasValue"`
}

// CronEnvInput 定时任务创建或更新时提交的环境变量补丁（对应 TS CronEnvPatch）。
type CronEnvInput struct {
	Key    string `json:"key"`
	Value  string `json:"value,omitempty"`
	Secret bool   `json:"secret"`
	Action string `json:"action,omitempty"`
}

// ScheduledRunSummary 定时任务列表展示用的最近一次执行记录摘要。
type ScheduledRunSummary struct {
	ResultPending bool    `json:"resultPending,omitempty"`
	ID            string  `json:"id"`
	Trigger       string  `json:"trigger"`
	Status        string  `json:"status"`
	StartedAt     string  `json:"startedAt"`
	FinishedAt    *string `json:"finishedAt"`
	DurationMs    *int64  `json:"durationMs"`
	ExitCode      *int    `json:"exitCode"`
	ErrorSummary  *string `json:"errorSummary"`
}

// ScheduledRun 定时任务单次执行记录。
type ScheduledRun struct {
	ResultPending bool    `json:"resultPending,omitempty"`
	ID            string  `json:"id"`
	JobID         string  `json:"jobId"`
	Trigger       string  `json:"trigger"`
	Status        string  `json:"status"`
	StartedAt     string  `json:"startedAt"`
	FinishedAt    *string `json:"finishedAt"`
	DurationMs    *int64  `json:"durationMs"`
	ExitCode      *int    `json:"exitCode"`
	ErrorSummary  *string `json:"errorSummary"`
	LogBytes      int64   `json:"logBytes"`
	LogTruncated  bool    `json:"logTruncated"`
}

// ScheduledJob 定时任务对外视图模型。
type ScheduledJob struct {
	ID             string               `json:"id"`
	Name           string               `json:"name"`
	Description    string               `json:"description"`
	Enabled        bool                 `json:"enabled"`
	Schedule       string               `json:"schedule"`
	Payload        CronPayload          `json:"payload"`
	RunAs          string               `json:"runAs"`
	WorkingDir     string               `json:"workingDir"`
	TimeoutSeconds int                  `json:"timeoutSeconds"`
	OverlapPolicy  string               `json:"overlapPolicy"`
	Env            []CronEnvView        `json:"env"`
	NextRunAt      *string              `json:"nextRunAt"`
	ActiveRuns     []ScheduledRun       `json:"activeRuns"`
	LastRun        *ScheduledRunSummary `json:"lastRun"`
	CreatedAt      string               `json:"createdAt"`
	UpdatedAt      string               `json:"updatedAt"`
}

// ScheduledJobListReport 定时任务列表响应。
type ScheduledJobListReport struct {
	ServerNow string         `json:"serverNow"`
	Jobs      []ScheduledJob `json:"jobs"`
	Timezone  string         `json:"timezone"`
}

// CronPreviewReport Cron 表达式未来触发时间预览响应。
type CronPreviewReport struct {
	Expression string   `json:"expression"`
	Timezone   string   `json:"timezone"`
	NextRuns   []string `json:"nextRuns"`
}

// CronRunLogsPage 保留原始换行和跨页片段，直接拼接 Lines 并从 Next 字节偏移续读。
type CronRunLogsPage struct {
	ResultPending bool     `json:"resultPending,omitempty"`
	Lines         []string `json:"lines"`
	Next          int64    `json:"next"`
	Total         int64    `json:"total"`
	Truncated     bool     `json:"truncated"`
	Status        string   `json:"status"`
}

// CronPlanDiff cron_update 审批计划中的单字段变更前后对比。
type CronPlanDiff struct {
	Field  string `json:"field"`
	Label  string `json:"label,omitempty"`
	Before string `json:"before"`
	After  string `json:"after"`
}

// CronPlanEnv 审批计划中的非敏感环境变量条目。
type CronPlanEnv struct {
	Key   string `json:"key"`
	Value string `json:"value"`
}

// CronPlan 冻结在 harness Operation 上的定时任务审批计划，供 cron、tools/cron、harness/state 与 app 共享。
type CronPlan struct {
	Action            string         `json:"action"`
	JobID             string         `json:"jobId,omitempty"`
	Description       string         `json:"description,omitempty"`
	JobName           string         `json:"jobName,omitempty"`
	Schedule          string         `json:"schedule,omitempty"`
	Timezone          string         `json:"timezone,omitempty"`
	NextRuns          []string       `json:"nextRuns,omitempty"`
	PayloadMode       string         `json:"payloadMode,omitempty"`
	Runtime           string         `json:"runtime,omitempty"`
	Content           string         `json:"content,omitempty"`
	FilePath          string         `json:"filePath,omitempty"`
	Interpreter       string         `json:"interpreter,omitempty"`
	Args              []string       `json:"args,omitempty"`
	RunAs             string         `json:"runAs,omitempty"`
	WorkingDir        string         `json:"workingDir,omitempty"`
	TimeoutSeconds    int            `json:"timeoutSeconds,omitempty"`
	OverlapPolicy     string         `json:"overlapPolicy,omitempty"`
	Enabled           *bool          `json:"enabled,omitempty"`
	Env               []CronPlanEnv  `json:"env,omitempty"`
	RunID             string         `json:"runId,omitempty"`
	ExpectedUpdatedAt string         `json:"expectedUpdatedAt,omitempty"`
	Diffs             []CronPlanDiff `json:"diffs,omitempty"`
	Impact            string         `json:"impact"`
	Digest            string         `json:"digest"`
}
