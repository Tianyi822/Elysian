// Package cron 把定时任务域 AgentFacade 封装为 Kardia 内置工具插件。
package cron

import (
	"bytes"
	"context"
	"encoding/json"
	"errors"
	"io"
	"strings"

	"elysian/server/internal/agent/kardia"
	"elysian/server/internal/agent/tools"
	"elysian/server/internal/contract"
	domain "elysian/server/internal/cron"
	"elysian/server/internal/seam"
	"elysian/server/internal/shared"
)

// ServiceName 是本能力在 kardia 上的服务名。
const ServiceName = "cron"

const errApprovalDriftText = "定时任务在审批期间已被修改，本次变更未执行"

// Deps 是宿主注入的定时任务域门面与审批计划读取回调。
type Deps struct {
	Facade       *domain.AgentFacade
	ExpectedPlan func(context.Context) *contract.CronPlan
}

// Config 是定时任务工具插件的配置占位。
type Config struct{}

// Service 是定时任务 Kardia 能力服务。
type Service struct {
	kardia.Service
	deps Deps
	cfg  Config
}

func (d Deps) validate() error {
	if !d.Facade.Available() {
		return errors.New("定时任务能力缺少可用的 cron.AgentFacade 实现")
	}
	return nil
}

// New 构造定时任务工具服务并登记全部 10 项内置工具描述符。
func New(c *kardia.Context, deps Deps, cfg Config) (*Service, error) {
	if err := deps.validate(); err != nil {
		return nil, err
	}
	service := &Service{deps: deps, cfg: cfg}
	base, err := kardia.NewService(c, ServiceName, service, nil)
	if err != nil {
		return nil, err
	}
	service.Service = base
	if err := tools.RegisterAll(c, service.descriptors()...); err != nil {
		return nil, errors.Join(err, service.Close(context.Background()))
	}
	return service, nil
}

// Plugin 把定时任务能力封装为 kardia 插件。
func Plugin(deps Deps, cfg Config) *kardia.Plugin {
	return kardia.ServicePlugin(ServiceName, kardia.InjectMap{tools.ServiceName: nil},
		func(c *kardia.Context, _ any) (any, error) { return New(c, deps, cfg) })
}

// From 取已装载的定时任务工具服务。
func From(c *kardia.Context) (*Service, error) {
	return tools.Use[*Service](c, ServiceName)
}

// AgentSchemas 按正式装配定义返回全部 10 项定时任务工具 Schema，不连接业务服务。
func AgentSchemas() []tools.PublicSchema {
	return tools.AgentSchemas((&Service{}).descriptors())
}

func (s *Service) descriptors() []tools.Descriptor {
	str := tools.Schema{Type: tools.SchemaString}
	boolSch := tools.Schema{Type: tools.SchemaBoolean}
	intSch := tools.Schema{Type: tools.SchemaInteger}
	runtimeEnum := tools.EnumOf("bash", "sh", "python3", "node")

	payloadSchema := tools.Schema{
		Type:     tools.SchemaObject,
		Required: []string{"mode"},
		Properties: map[string]tools.Schema{
			"mode":        {Type: tools.SchemaString, Enum: tools.EnumOf("inline", "file"), Description: "执行模式：inline（内联脚本）或 file（宿主机绝对路径文件）"},
			"runtime":     {Type: tools.SchemaString, Enum: runtimeEnum, Description: "inline 模式运行环境"},
			"content":     {Type: tools.SchemaString, Description: "inline 模式脚本正文（不超过 64 KiB）"},
			"filePath":    {Type: tools.SchemaString, Description: "file 模式脚本或可执行文件绝对路径"},
			"interpreter": {Type: tools.SchemaString, Enum: runtimeEnum, Description: "file 模式可选解释器"},
			"args":        {Type: tools.SchemaArray, Items: &str, Description: "file 模式参数列表"},
		},
	}

	createEnvSchema := tools.Schema{
		Type:        tools.SchemaArray,
		Description: "可选非敏感环境变量列表；敏感变量仅允许在定时任务面板中配置",
		Items: &tools.Schema{
			Type:     tools.SchemaObject,
			Required: []string{"key"},
			Properties: map[string]tools.Schema{
				"key":   str,
				"value": str,
			},
		},
	}
	updateEnvSchema := tools.Schema{
		Type:        tools.SchemaArray,
		Description: "可选非敏感环境变量变更列表；未提及的敏感变量会自动保留",
		Items: &tools.Schema{
			Type:     tools.SchemaObject,
			Required: []string{"key"},
			Properties: map[string]tools.Schema{
				"key":    str,
				"value":  str,
				"action": {Type: tools.SchemaString, Enum: tools.EnumOf("remove")},
			},
		},
	}

	jobProps := func(includeUpdate bool) map[string]tools.Schema {
		props := map[string]tools.Schema{
			"name":           {Type: tools.SchemaString, Description: "任务名称（1–80 字符）"},
			"description":    {Type: tools.SchemaString, Description: "任务备注（不超过 500 字符）"},
			"enabled":        {Type: tools.SchemaBoolean, Description: "是否启用调度"},
			"schedule":       {Type: tools.SchemaString, Description: "标准 5 段 Cron 表达式（分 时 日 月 周）"},
			"payload":        payloadSchema,
			"runAs":          {Type: tools.SchemaString, Description: "执行账号（默认 root，或 UID 1000–60000 普通宿主账号）"},
			"workingDir":     {Type: tools.SchemaString, Description: "可选工作目录（绝对路径）"},
			"timeoutSeconds": {Type: tools.SchemaInteger, Description: "超时秒数（5–86400，默认 600）"},
			"overlapPolicy":  {Type: tools.SchemaString, Enum: tools.EnumOf("skip", "allow"), Description: "防重叠策略（默认 skip）"},
		}
		if includeUpdate {
			props["id"] = tools.Schema{Type: tools.SchemaString, Description: "目标定时任务 ID"}
			props["env"] = updateEnvSchema
			props["expectedUpdatedAt"] = tools.Schema{Type: tools.SchemaString, Description: "可选乐观锁修订时间；实际核验以冻结审批计划为准"}
		} else {
			props["env"] = createEnvSchema
		}
		return props
	}

	meta := func(action, effect string, readOnly bool, keyArg string) tools.Metadata {
		version := "1"
		switch action {
		case "run_now":
			version = "3"
		case "run_logs", "list", "get", "create", "update", "toggle", "delete", "run_cancel":
			version = "2"
		}
		return tools.Metadata{
			Domain:              "cron",
			Action:              action,
			Effect:              effect,
			Exposure:            "agent",
			ResourceType:        "cron",
			ResourceKeyArgument: keyArg,
			Backend:             "domain",
			Version:             version,
			ReadOnly:            readOnly,
			Async:               false,
			Default:             true,
		}
	}

	return []tools.Descriptor{
		{
			Name:        "cron_list",
			Description: "列出定时任务及运行摘要，最多 200 条；超过条数或字节预算时标记 truncated。脚本和参数请查详情。",
			Parameters: tools.Schema{
				Type: tools.SchemaObject,
				Properties: map[string]tools.Schema{
					"enabled": boolSch,
					"query":   str,
				},
			},
			Metadata: meta("list", "read", true, ""),
			Handler:  s.handleList,
		},
		{
			Name:        "cron_get",
			Description: "读取指定定时任务详情；敏感环境变量仅返回键名列表。超出字节预算时返回摘要并标记 truncated。",
			Parameters: tools.Schema{
				Type:       tools.SchemaObject,
				Required:   []string{"id"},
				Properties: map[string]tools.Schema{"id": str},
			},
			Metadata: meta("get", "read", true, "id"),
			Handler:  s.handleGet,
		},
		{
			Name:        "cron_runs_list",
			Description: "查询指定定时任务的历史执行记录（最多 50 条）。",
			Parameters: tools.Schema{
				Type:       tools.SchemaObject,
				Required:   []string{"id"},
				Properties: map[string]tools.Schema{"id": str, "limit": intSch},
			},
			Metadata: meta("runs_list", "read", true, "id"),
			Handler:  s.handleRunsList,
		},
		{
			Name:        "cron_run_logs",
			Description: "按字节偏移分页读取定时任务单次执行日志。",
			Parameters: tools.Schema{
				Type:       tools.SchemaObject,
				Required:   []string{"id", "runId"},
				Properties: map[string]tools.Schema{"id": str, "runId": str, "offset": intSch},
			},
			Metadata: meta("run_logs", "read", true, "id"),
			Handler:  s.handleRunLogs,
		},
		{
			Name:        "cron_create",
			Description: "经面板用户逐次批准后创建定时任务；禁止提交敏感环境变量。",
			Parameters: tools.Schema{
				Type:       tools.SchemaObject,
				Required:   []string{"name", "schedule", "payload"},
				Properties: jobProps(false),
			},
			Metadata: meta("create", "write", false, ""),
			Handler:  s.handleCreate,
		},
		{
			Name:        "cron_update",
			Description: "经面板用户逐次批准后修改定时任务；执行前严格核对版本未漂移并保留原敏感环境变量。",
			Parameters: tools.Schema{
				Type:       tools.SchemaObject,
				Required:   []string{"id", "name", "schedule", "payload"},
				Properties: jobProps(true),
			},
			Metadata: meta("update", "write", false, "id"),
			Handler:  s.handleUpdate,
		},
		{
			Name:        "cron_toggle",
			Description: "经面板用户逐次批准后启用或停用指定定时任务。",
			Parameters: tools.Schema{
				Type:       tools.SchemaObject,
				Required:   []string{"id", "enabled"},
				Properties: map[string]tools.Schema{"id": str, "enabled": boolSch},
			},
			Metadata: meta("toggle", "write", false, "id"),
			Handler:  s.handleToggle,
		},
		{
			Name:        "cron_delete",
			Description: "经面板用户逐次批准后永久删除指定定时任务及历史日志（运行中拒绝）。",
			Parameters: tools.Schema{
				Type:       tools.SchemaObject,
				Required:   []string{"id"},
				Properties: map[string]tools.Schema{"id": str},
			},
			Metadata: meta("delete", "write", false, "id"),
			Handler:  s.handleDelete,
		},
		{
			Name:        "cron_run_now",
			Description: "经面板用户逐次批准后立即异步触发一次定时任务执行并立即返回运行 ID 与状态。",
			Parameters: tools.Schema{
				Type:       tools.SchemaObject,
				Required:   []string{"id"},
				Properties: map[string]tools.Schema{"id": str, "requestId": str},
			},
			Metadata: meta("run_now", "execute", false, "id"),
			Handler:  s.handleRunNow,
		},
		{
			Name:        "cron_run_cancel",
			Description: "经面板用户逐次批准后请求中止指定的定时任务执行及其进程组；返回 running 表示请求已受理，请查询执行记录确认终态。",
			Parameters: tools.Schema{
				Type:       tools.SchemaObject,
				Required:   []string{"id", "runId"},
				Properties: map[string]tools.Schema{"id": str, "runId": str},
			},
			Metadata: meta("run_cancel", "write", false, "id"),
			Handler:  s.handleRunCancel,
		},
	}
}

func (s *Service) handleList(access *kardia.Context, args tools.Arguments) (any, error) {
	ctx := tools.Lifetime(access)
	if seam.PanelScope(ctx) != "" {
		return s.deps.Facade.PanelList(ctx)
	}
	var query domain.AgentListQuery
	if _, exists := args["enabled"]; exists {
		v, ok := tools.BoolArg(args, "enabled")
		if !ok {
			return nil, cronPreflightError("cron-rejected", "enabled 参数必须为布尔值")
		}
		query.Enabled = &v
	}
	if _, exists := args["query"]; exists {
		q, ok := tools.StringArg(args, "query")
		if !ok {
			return nil, cronPreflightError("cron-rejected", "query 参数必须为字符串")
		}
		query.Query = q
	}
	res, err := s.deps.Facade.List(ctx, query)
	if err != nil {
		return nil, mapAgentError(err)
	}
	return res, nil
}

func (s *Service) handleGet(access *kardia.Context, args tools.Arguments) (any, error) {
	ctx := tools.Lifetime(access)
	id, ok := tools.StringArg(args, "id")
	if !ok {
		return nil, badArgErr(ctx, "定时任务标识无效")
	}
	if seam.PanelScope(ctx) != "" {
		return s.deps.Facade.PanelGet(ctx, id)
	}
	detail, err := s.deps.Facade.Get(ctx, id)
	if err != nil {
		return nil, mapAgentError(err)
	}
	return detail, nil
}

func (s *Service) handleRunsList(access *kardia.Context, args tools.Arguments) (any, error) {
	ctx := tools.Lifetime(access)
	id, ok := tools.StringArg(args, "id")
	if !ok {
		return nil, badArgErr(ctx, "定时任务标识无效")
	}
	limit := 20
	if _, exists := args["limit"]; exists {
		v, ok := tools.IntArg(args, "limit")
		if !ok || v <= 0 {
			return nil, badArgErr(ctx, "limit 参数必须是大于 0 的整数")
		}
		limit = v
	}
	if limit > domain.MaxRunsPerJob {
		limit = domain.MaxRunsPerJob
	}
	if seam.PanelScope(ctx) != "" {
		return s.deps.Facade.PanelRunsList(ctx, id, limit)
	}
	res, err := s.deps.Facade.RunsList(ctx, id, limit)
	if err != nil {
		return nil, mapAgentError(err)
	}
	return res, nil
}

func (s *Service) handleRunLogs(access *kardia.Context, args tools.Arguments) (any, error) {
	ctx := tools.Lifetime(access)
	id, ok := tools.StringArg(args, "id")
	if !ok {
		return nil, badArgErr(ctx, "定时任务标识无效")
	}
	runID, ok := tools.StringArg(args, "runId")
	if !ok {
		return nil, badArgErr(ctx, "执行记录标识无效")
	}
	var offset int64
	if _, exists := args["offset"]; exists {
		v, ok := tools.IntArg(args, "offset")
		if !ok || v < 0 {
			return nil, badArgErr(ctx, "offset 参数必须是大于等于 0 的整数")
		}
		offset = int64(v)
	}
	if seam.PanelScope(ctx) != "" {
		return s.deps.Facade.PanelRunLogs(ctx, id, runID, offset)
	}
	res, err := s.deps.Facade.RunLogs(ctx, id, runID, offset)
	if err != nil {
		return nil, mapAgentError(err)
	}
	return res, nil
}

func (s *Service) handleCreate(access *kardia.Context, args tools.Arguments) (any, error) {
	ctx := tools.Lifetime(access)
	if _, err := s.requirePlan(ctx, "cron_create", ""); err != nil {
		return nil, err
	}
	input, _, err := decodeAgentMutationInput(args, false)
	if err != nil {
		return nil, err
	}
	job, err := s.deps.Facade.Create(ctx, input)
	return domain.SummarizeJob(job), mapAgentError(err)
}

func (s *Service) handleUpdate(access *kardia.Context, args tools.Arguments) (any, error) {
	ctx := tools.Lifetime(access)
	input, id, err := decodeAgentMutationInput(args, true)
	if err != nil {
		return nil, err
	}
	plan, err := s.requirePlan(ctx, "cron_update", id)
	if err != nil {
		return nil, err
	}
	if strings.TrimSpace(plan.ExpectedUpdatedAt) == "" {
		return nil, cronPreflightError("cron-approval-drift", "缺少审批计划修订版本，本次变更未执行")
	}
	if rawExpected := strings.TrimSpace(input.ExpectedUpdatedAt); rawExpected != "" && rawExpected != plan.ExpectedUpdatedAt {
		return nil, cronPreflightError("cron-approval-drift", errApprovalDriftText)
	}
	input.ExpectedUpdatedAt = plan.ExpectedUpdatedAt
	job, err := s.deps.Facade.Update(ctx, id, input)
	return domain.SummarizeJob(job), mapAgentError(err)
}

func (s *Service) handleToggle(access *kardia.Context, args tools.Arguments) (any, error) {
	ctx := tools.Lifetime(access)
	id, ok := tools.StringArg(args, "id")
	if !ok {
		return nil, badArgErr(ctx, "定时任务标识无效")
	}
	enabled, ok := tools.BoolArg(args, "enabled")
	if !ok {
		return nil, badArgErr(ctx, "开关状态须为布尔值")
	}
	if seam.PanelScope(ctx) != "" {
		return s.deps.Facade.Toggle(ctx, id, enabled)
	}
	plan, err := s.requirePlan(ctx, "cron_toggle", id)
	if err != nil {
		return nil, err
	}
	if strings.TrimSpace(plan.ExpectedUpdatedAt) == "" {
		return nil, cronPreflightError("cron-approval-drift", "缺少审批计划修订版本，本次变更未执行")
	}
	if plan.Enabled == nil || *plan.Enabled != enabled {
		return nil, cronPreflightError("cron-plan-invalid", "启用状态与审批计划不符")
	}
	job, err := s.deps.Facade.ToggleIfUnchanged(ctx, id, enabled, plan.ExpectedUpdatedAt)
	if err != nil {
		return nil, mapAgentError(err)
	}
	return domain.SummarizeJob(job), nil
}

func (s *Service) handleDelete(access *kardia.Context, args tools.Arguments) (any, error) {
	ctx := tools.Lifetime(access)
	id, ok := tools.StringArg(args, "id")
	if !ok {
		return nil, badArgErr(ctx, "定时任务标识无效")
	}
	if seam.PanelScope(ctx) != "" {
		if err := s.deps.Facade.Delete(ctx, id); err != nil {
			return nil, err
		}
		return map[string]bool{"ok": true}, nil
	}
	plan, err := s.requirePlan(ctx, "cron_delete", id)
	if err != nil {
		return nil, err
	}
	if strings.TrimSpace(plan.ExpectedUpdatedAt) == "" {
		return nil, cronPreflightError("cron-approval-drift", "缺少审批计划修订版本，本次变更未执行")
	}
	if err := s.deps.Facade.DeleteIfUnchanged(ctx, id, plan.ExpectedUpdatedAt); err != nil {
		return nil, mapAgentError(err)
	}
	return map[string]bool{"ok": true}, nil
}

func (s *Service) handleRunNow(access *kardia.Context, args tools.Arguments) (any, error) {
	ctx := tools.Lifetime(access)
	id, ok := tools.StringArg(args, "id")
	if !ok {
		return nil, badArgErr(ctx, "定时任务标识无效")
	}
	requestID := ""
	_, explicit := args["requestId"]
	if explicit {
		v, ok := tools.StringArg(args, "requestId")
		if !ok || v == "" {
			return nil, badArgErr(ctx, "请求标识格式非法")
		}
		requestID = v
	}
	if seam.PanelScope(ctx) != "" {
		return s.deps.Facade.PanelRunNow(ctx, id, requestID)
	}
	plan, err := s.requirePlan(ctx, "cron_run_now", id)
	if err != nil {
		return nil, err
	}
	if strings.TrimSpace(plan.ExpectedUpdatedAt) == "" {
		return nil, cronPreflightError("cron-approval-drift", "缺少审批计划修订版本，本次变更未执行")
	}
	if !explicit {
		requestID = tools.AuthorizedOperationID(ctx)
		if requestID == "" {
			return nil, cronPreflightError("cron-rejected", "缺少已授权的定时任务操作标识")
		}
	}
	run, err := s.deps.Facade.RunNowIfUnchanged(ctx, id, requestID, plan.ExpectedUpdatedAt)
	if err != nil {
		return nil, mapAgentError(err)
	}
	return map[string]any{
		"runId":     run.ID,
		"jobId":     run.JobID,
		"status":    run.Status,
		"trigger":   run.Trigger,
		"startedAt": run.StartedAt,
	}, nil
}

func (s *Service) handleRunCancel(access *kardia.Context, args tools.Arguments) (any, error) {
	ctx := tools.Lifetime(access)
	id, ok := tools.StringArg(args, "id")
	if !ok {
		return nil, badArgErr(ctx, "定时任务标识无效")
	}
	runID, ok := tools.StringArg(args, "runId")
	if !ok {
		return nil, badArgErr(ctx, "执行记录标识无效")
	}
	if seam.PanelScope(ctx) != "" {
		return s.deps.Facade.RunCancel(ctx, id, runID)
	}
	plan, err := s.requirePlan(ctx, "cron_run_cancel", id)
	if err != nil {
		return nil, err
	}
	if plan.RunID != runID {
		return nil, cronPreflightError("cron-plan-invalid", "执行记录标识与审批计划不符")
	}
	run, err := s.deps.Facade.RunCancel(ctx, id, runID)
	if err != nil {
		return nil, mapAgentError(err)
	}
	return run, nil
}

func (s *Service) requirePlan(ctx context.Context, toolName, jobID string) (*contract.CronPlan, error) {
	if s.deps.ExpectedPlan == nil {
		return nil, cronPreflightError("cron-plan-invalid", "缺少定时任务审批计划")
	}
	plan := s.deps.ExpectedPlan(ctx)
	if plan == nil || plan.Action != toolName || strings.TrimSpace(plan.Digest) == "" {
		return nil, cronPreflightError("cron-plan-invalid", "定时任务审批计划无效或与当前操作不符")
	}
	if jobID != "" && plan.JobID != jobID {
		return nil, cronPreflightError("cron-plan-invalid", "定时任务标识与审批计划不符")
	}
	return plan, nil
}

func decodeAgentMutationInput(args tools.Arguments, isUpdate bool) (domain.JobMutationInput, string, error) {
	raw, err := json.Marshal(args)
	if err != nil {
		return domain.JobMutationInput{}, "", cronPreflightError("cron-rejected", "定时任务工具参数无效")
	}
	type envItem struct {
		Key    string `json:"key"`
		Value  string `json:"value"`
		Action string `json:"action"`
	}
	dec := json.NewDecoder(bytes.NewReader(raw))
	dec.DisallowUnknownFields()
	if isUpdate {
		var body struct {
			ID                string               `json:"id"`
			Name              string               `json:"name"`
			Description       string               `json:"description"`
			Enabled           *bool                `json:"enabled"`
			Schedule          string               `json:"schedule"`
			Payload           contract.CronPayload `json:"payload"`
			RunAs             string               `json:"runAs"`
			WorkingDir        string               `json:"workingDir"`
			TimeoutSeconds    *int                 `json:"timeoutSeconds"`
			OverlapPolicy     string               `json:"overlapPolicy"`
			Env               []envItem            `json:"env"`
			ExpectedUpdatedAt string               `json:"expectedUpdatedAt"`
		}
		if err := dec.Decode(&body); err != nil {
			return domain.JobMutationInput{}, "", cronPreflightError("cron-rejected", "定时任务工具参数无效")
		}
		if err := dec.Decode(&struct{}{}); err != io.EOF {
			return domain.JobMutationInput{}, "", cronPreflightError("cron-rejected", "定时任务工具参数无效")
		}
		envs := make([]contract.CronEnvInput, 0, len(body.Env))
		for _, item := range body.Env {
			envs = append(envs, contract.CronEnvInput{Key: item.Key, Value: item.Value, Action: item.Action})
		}
		return domain.JobMutationInput{
			Name:              body.Name,
			Description:       body.Description,
			Enabled:           body.Enabled,
			Schedule:          body.Schedule,
			Payload:           body.Payload,
			RunAs:             body.RunAs,
			WorkingDir:        body.WorkingDir,
			TimeoutSeconds:    body.TimeoutSeconds,
			OverlapPolicy:     body.OverlapPolicy,
			Env:               envs,
			ExpectedUpdatedAt: body.ExpectedUpdatedAt,
			ForAgent:          true,
		}, body.ID, nil
	}

	var body struct {
		Name           string               `json:"name"`
		Description    string               `json:"description"`
		Enabled        *bool                `json:"enabled"`
		Schedule       string               `json:"schedule"`
		Payload        contract.CronPayload `json:"payload"`
		RunAs          string               `json:"runAs"`
		WorkingDir     string               `json:"workingDir"`
		TimeoutSeconds *int                 `json:"timeoutSeconds"`
		OverlapPolicy  string               `json:"overlapPolicy"`
		Env            []envItem            `json:"env"`
	}
	if err := dec.Decode(&body); err != nil {
		return domain.JobMutationInput{}, "", cronPreflightError("cron-rejected", "定时任务工具参数无效")
	}
	if err := dec.Decode(&struct{}{}); err != io.EOF {
		return domain.JobMutationInput{}, "", cronPreflightError("cron-rejected", "定时任务工具参数无效")
	}
	envs := make([]contract.CronEnvInput, 0, len(body.Env))
	for _, item := range body.Env {
		envs = append(envs, contract.CronEnvInput{Key: item.Key, Value: item.Value})
	}
	return domain.JobMutationInput{
		Name:           body.Name,
		Description:    body.Description,
		Enabled:        body.Enabled,
		Schedule:       body.Schedule,
		Payload:        body.Payload,
		RunAs:          body.RunAs,
		WorkingDir:     body.WorkingDir,
		TimeoutSeconds: body.TimeoutSeconds,
		OverlapPolicy:  body.OverlapPolicy,
		Env:            envs,
		ForAgent:       true,
	}, "", nil
}

func badArgErr(ctx context.Context, msg string) error {
	if seam.PanelScope(ctx) != "" {
		return shared.InvalidRequest(msg)
	}
	return cronPreflightError("cron-rejected", msg)
}

func cronPreflightError(code, msg string) *tools.BusinessError {
	return &tools.BusinessError{
		Code:             code,
		Message:          msg,
		NotDispatched:    true,
		NoBusinessEffect: true,
		Evidence: &tools.ExecutionEvidence{
			Execution: "not-started",
			Changes:   "none",
			Recovery:  "correct",
			Stage:     "cron-preflight",
		},
	}
}

func mapAgentError(err error) error {
	if err == nil {
		return nil
	}
	var reqErr *shared.InvalidRequestError
	if errors.As(err, &reqErr) {
		switch reqErr.Status {
		case 409:
			code := "cron-conflict"
			if strings.Contains(reqErr.Message, errApprovalDriftText) || strings.Contains(reqErr.Message, "缺少审批计划修订版本") {
				code = "cron-approval-drift"
			}
			return cronPreflightError(code, reqErr.Message)
		case 400, 404:
			return cronPreflightError("cron-rejected", reqErr.Message)
		}
	}
	return err
}
