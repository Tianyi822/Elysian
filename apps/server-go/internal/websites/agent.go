package websites

import (
	"context"
	"encoding/json"
	"errors"
	"regexp"
	"sort"
	"strings"
	"time"

	"elysian/server/internal/seam"
	"elysian/server/internal/shared"
)

type AgentFacade struct {
	service   *websiteService
	authorize func(context.Context) error
}

// NewAgentFacade 拥有与 HTTP 路由相同的服务和任务管理器。
func NewAgentFacade(deps Deps) *AgentFacade {
	if (!deps.EngineAvailable || deps.Engine == nil || deps.Views == nil) && (deps.Cfg == nil || !deps.Cfg.HostOpsAvailable()) {
		return nil
	}
	return &AgentFacade{service: newProductionService(deps), authorize: deps.AgentAuthorize}
}

// Close 回收 HTTP 与 Agent 共用的部署清理循环。
func (a *AgentFacade) Close(ctx context.Context) error {
	return a.service.deployments.Close(ctx)
}

func (a *AgentFacade) Registry() Registry     { return a.service.deps.registry }
func (a *AgentFacade) Caddy() seam.CaddyAdmin { return a.service.deps.caddy }
func (a *AgentFacade) Authorize(ctx context.Context) error {
	if a == nil || a.service == nil || a.authorize == nil {
		return errors.New("网站 Agent 服务或派发授权不可用")
	}
	return a.authorize(ctx)
}

type AgentRequest struct {
	ID         string           `json:"id,omitempty"`
	SourceID   string           `json:"sourceId,omitempty"`
	TaskID     string           `json:"taskId,omitempty"`
	Offset     int64            `json:"offset,omitempty"`
	Cursor     string           `json:"cursor,omitempty"`
	Limit      int              `json:"limit,omitempty"`
	RequestID  string           `json:"requestId,omitempty"`
	ReleaseID  string           `json:"releaseId,omitempty"`
	Port       int              `json:"port,omitempty"`
	Mode       string           `json:"mode,omitempty"`
	Domain     string           `json:"domain,omitempty"`
	Access     *accessInput     `json:"access,omitempty"`
	Deployment *deploymentInput `json:"deployment,omitempty"`
	Action     string           `json:"action,omitempty"`
	Config     *buildConfig     `json:"config,omitempty"`
}

// AgentPreflightError 仅标记域已确认在派发前拒绝的输入，存储和未知执行错误原样返回。
type AgentPreflightError struct{ *shared.InvalidRequestError }

func agentPreflight(err error) error {
	if invalid, ok := err.(*shared.InvalidRequestError); ok && invalid.Status >= 400 && invalid.Status < 500 {
		return &AgentPreflightError{invalid}
	}
	return err
}

// Call 只接受有类型的领域操作，并返回脱敏后的投影。
func (a *AgentFacade) Call(ctx context.Context, action string, raw json.RawMessage) (any, error) {
	if err := a.Authorize(ctx); err != nil {
		return nil, err
	}
	var input AgentRequest
	if err := json.Unmarshal(raw, &input); err != nil {
		return nil, shared.InvalidRequest("网站工具参数无效")
	}
	m := a.service.deployments
	panel := seam.PanelScope(ctx) != ""
	switch action {
	case "list":
		return a.service.List(ctx)
	case "runtimes":
		return a.service.RuntimeCatalog(ctx)
	case "access":
		if panel && input.Access != nil {
			return a.service.SetAccess(ctx, input.ID, *input.Access)
		}
		access, err := validateWebsiteAccessRequest(map[string]any{"mode": input.Mode, "domain": input.Domain})
		access.Port = input.Port
		if err != nil {
			return nil, err
		}
		result, err := a.service.SetAccess(ctx, input.ID, access)
		if err != nil {
			return nil, err
		}
		return map[string]any{"id": input.ID, "accessMode": access.Mode, "domain": access.Domain, "firewallPort": result.FirewallPort}, nil
	case "rollback":
		if m == nil {
			break
		}
		task, err := m.rollbackRequest(ctx, input.ID, input.RequestID, input.ReleaseID)
		if panel {
			return task, err
		}
		if err != nil {
			return nil, err
		}
		return agentTask(task), nil
	case "logs", "logs_summary":
		project, err := a.service.record(ctx, input.ID)
		if err != nil {
			return nil, err
		}
		lines, err := a.service.projectLogs(ctx, project)
		if seam.PanelScope(ctx) != "" {
			return lines, err
		}
		if err != nil {
			return nil, err
		}
		if staticSite(project) && action == "logs" {
			// 静态站没有应用输出：运行事件是面板自写文案，原文返回。
			page, err := shared.AgentLogPage(lines, input.Cursor, input.Limit)
			if err != nil {
				return nil, err
			}
			page["events"] = page["entries"]
			delete(page, "entries")
			page["id"], page["currentRelease"], page["previousRelease"] = project.ID, agentReleaseID(project.CurrentRelease), agentReleaseID(project.PreviousRelease)
			return page, nil
		}
		counts := map[string]int{"error": 0, "warning": 0, "other": 0}
		for _, line := range lines {
			lower := strings.ToLower(line)
			severity := "other"
			if strings.Contains(lower, "error") || strings.Contains(lower, "fatal") {
				severity = "error"
			} else if strings.Contains(lower, "warn") {
				severity = "warning"
			}
			counts[severity]++
		}
		entries := []any{map[string]any{"timestamp": time.Now().UTC().Format(time.RFC3339), "stream": "combined", "count": len(lines), "severityCounts": counts}}
		page, err := shared.AgentLogPage(entries, input.Cursor, input.Limit)
		if err != nil {
			return nil, err
		}
		page["id"], page["rawWithheld"], page["currentRelease"], page["previousRelease"] = project.ID, true, agentReleaseID(project.CurrentRelease), agentReleaseID(project.PreviousRelease)
		return page, nil
	case "access_logs":
		page, err := a.service.accessLogs(ctx, input.ID, input.Cursor)
		if err != nil {
			return nil, err
		}
		return map[string]any{"id": input.ID, "entries": page.Entries, "next": page.Next}, nil
	case "start", "stop":
		project, err := a.service.SetRunning(ctx, input.ID, action == "start")
		if seam.PanelScope(ctx) != "" {
			return project, err
		}
		if err != nil {
			return nil, err
		}
		return map[string]any{"id": project.ID, "runState": project.RunState}, nil
	case "power":
		// 按项目 ID 启停：静态站没有容器，容器 ID 入口的 docker_container_power 触达不到。
		if input.Action != "start" && input.Action != "stop" && input.Action != "restart" {
			return nil, shared.InvalidRequest("网站动作无效")
		}
		project, dispatched, err := a.service.containerLifecycle(ctx, input.ID, "", input.Action)
		if err != nil && !dispatched {
			return nil, agentPreflight(err)
		}
		if err != nil {
			return nil, err
		}
		return map[string]any{"id": project.ID, "runState": project.RunState, "enabled": project.Enabled}, nil
	case "remove":
		if err := a.service.Remove(ctx, input.ID); err != nil {
			return nil, err
		}
		return map[string]bool{"removed": true}, nil
	case "source":
		if m == nil {
			break
		}
		source, err := m.getSource(input.SourceID)
		if panel {
			return source, err
		}
		if err != nil {
			return nil, err
		}
		source.GitURL, source.FetchContainer, source.FetchImage = "", "", ""
		if source.Error != "" {
			source.Error = "来源准备未成功，请在网站页查看详情"
		}
		return source, nil
	case "sources":
		if m == nil {
			break
		}
		return m.agentSources(), nil
	case "deploy":
		if m == nil || input.Deployment == nil {
			break
		}
		if panel {
			return m.submit(ctx, *input.Deployment)
		}
		// 密钥只能由人通过现有安全 UI 录入。
		if input.Deployment.Access.PrivateKeyPEM != nil || input.Deployment.Access.CertificatePEM != nil {
			return nil, shared.InvalidRequest("Agent 部署不得接收证书或私钥原文，请复用已有项目")
		}
		target := input.Deployment.ProjectID
		if target == "" {
			target = input.Deployment.Name
			if input.Deployment.Access.Mode != AccessModeDirect {
				return nil, shared.InvalidRequest("新网站仅允许直接访问；域名证书请先由管理员在网站页配置")
			}
		}
		if input.ID != target {
			return nil, shared.InvalidRequest("网站目标与部署项目不一致")
		}
		task, err := m.submit(ctx, *input.Deployment)
		if err != nil {
			return nil, err
		}
		return agentTask(task), nil
	case "resume":
		if m == nil || input.Config == nil {
			break
		}
		task, err := m.taskForResume(input.TaskID)
		if err != nil {
			return nil, agentPreflight(err)
		}
		if input.ID == "" || agentTaskTarget(task) != input.ID {
			return nil, agentPreflight(shared.InvalidRequest("任务不属于该网站项目"))
		}
		if input.RequestID == "" || task.Input.RequestID != input.RequestID {
			return nil, agentPreflight(shared.InvalidRequest("任务请求身份不匹配"))
		}
		// 只接受产物、入口与启动命令的补充，其余配置沿用原任务；能改什么由续跑校验裁决。
		cfg := task.Config
		cfg.Artifact = input.Config.Artifact
		if input.Config.Entry != "" {
			cfg.Entry = input.Config.Entry
		}
		if input.Config.Command != "" {
			cfg.Command = input.Config.Command
		}
		if task, err = m.resume(task, cfg); err != nil {
			return nil, agentPreflight(err)
		}
		return agentTask(task), nil
	case "tasks":
		if m == nil {
			break
		}
		// 省略项目时跨项目读取，用于找出等待续跑或未结束的任务；下方统一截断 100 条。
		rows := m.taskRows(input.ID)
		if panel {
			return rows, nil
		}
		sort.Slice(rows, func(i, j int) bool { return rows[i].CreatedAt > rows[j].CreatedAt })
		if len(rows) > 100 {
			rows = rows[:100]
		}
		out := make([]any, 0, len(rows))
		for _, task := range rows {
			out = append(out, agentTask(task))
		}
		return out, nil
	case "task", "cancel", "task_logs":
		if m == nil {
			break
		}
		if panel && action == "task_logs" {
			return m.logPage(input.TaskID, input.Offset)
		}
		task, err := m.getTask(input.TaskID)
		if err != nil {
			return nil, err
		}
		if panel {
			if action == "cancel" {
				if err := m.cancelTask(task); err != nil {
					return nil, err
				}
			}
			return task, nil
		}
		if input.ID == "" || agentTaskTarget(task) != input.ID {
			return nil, shared.InvalidRequest("任务不属于该网站项目")
		}
		if action == "task" {
			return agentTaskDetail(task), nil
		}
		if action == "task_logs" {
			page, err := shared.AgentLogPage([]any{map[string]any{"timestamp": task.CreatedAt, "stream": "status", "state": "queued"}, map[string]any{"timestamp": task.UpdatedAt, "stream": "status", "state": task.State, "testResult": task.TestResult}}, input.Cursor, input.Limit)
			if err != nil {
				return nil, err
			}
			page["id"], page["rawWithheld"], page["reason"] = task.ID, true, "构建自由日志可能包含源码秘密；仅返回持久化结构化状态"
			return page, nil
		}
		if err := m.cancelTask(task); err != nil {
			return nil, err
		}
		return map[string]any{"id": task.ID, "requestId": task.Input.RequestID, "cancelRequested": true}, nil
	}
	return nil, shared.InvalidRequest("网站 Agent 能力不可用")
}

// agentSource 是已准备来源的列表投影。来源地址、引用与获取容器不进入模型上下文。
type agentSource struct {
	ID         string `json:"id"`
	Type       string `json:"type"`
	Mode       string `json:"mode"`
	State      string `json:"state"`
	Name       string `json:"name"`
	Candidates int    `json:"candidates"`
	CreatedAt  string `json:"createdAt"`
	ExpiresAt  string `json:"expiresAt"`
	Error      string `json:"error,omitempty"`
}

// agentSources 列出仍在保留期内的来源，最近的在前。
func (m *deploymentManager) agentSources() []agentSource {
	m.mu.Lock()
	defer m.mu.Unlock()
	now := time.Now()
	out := make([]agentSource, 0, len(m.sources))
	for _, source := range m.sources {
		expiry, err := time.Parse(time.RFC3339, source.ExpiresAt)
		if err != nil || !expiry.After(now) {
			continue
		}
		item := agentSource{ID: source.ID, Type: source.Type, Mode: source.Mode, State: source.State, Name: source.Name, CreatedAt: source.CreatedAt, ExpiresAt: source.ExpiresAt}
		if source.Report != nil {
			item.Candidates = len(source.Report.Candidates)
		}
		if source.Error != "" {
			item.Error = "来源准备未成功，请在网站页查看详情"
		}
		out = append(out, item)
	}
	sort.Slice(out, func(i, j int) bool {
		if out[i].CreatedAt == out[j].CreatedAt {
			return out[i].ID < out[j].ID
		}
		return out[i].CreatedAt > out[j].CreatedAt
	})
	if len(out) > 100 {
		out = out[:100]
	}
	return out
}

func agentReleaseID(release *releaseRecord) string {
	if release == nil {
		return ""
	}
	return release.ID
}

// WebsiteAgentView 是网站登记面向 Agent 的投影：在登记事实之上补实时运行状态与
// 版本标识。来源地址、启动命令与证书引用不进入模型上下文。
type WebsiteAgentView struct {
	ID               string  `json:"id"`
	Kind             string  `json:"kind"`
	Name             string  `json:"name"`
	Category         string  `json:"category"`
	DeploymentTarget string  `json:"deploymentTarget"`
	SPAFallback      bool    `json:"spaFallback,omitempty"`
	Port             *int    `json:"port"`
	AccessMode       string  `json:"accessMode"`
	Domain           *string `json:"domain"`
	Enabled          bool    `json:"enabled"`
	RunState         string  `json:"runState"`
	RuntimeVersion   *string `json:"runtimeVersion"`
	ContainerName    *string `json:"containerName"`
	ContainerID      *string `json:"containerId"`
	ImageRef         *string `json:"imageRef"`
	RootDir          string  `json:"rootDir"`
	CurrentRelease   string  `json:"currentRelease"`
	PreviousRelease  string  `json:"previousRelease"`
	ExpiryAt         *string `json:"expiryAt"`
	CreatedAt        string  `json:"createdAt"`
}

// AgentSummary 仅投影登记字段。实时状态由持有服务的调用方补充。
func AgentSummary(row WebsiteRecord) WebsiteAgentView {
	target := row.DeploymentTarget
	if target == "" {
		target = "service"
		if row.Kind == KindHTML {
			target = "static"
		}
	}
	return WebsiteAgentView{
		DeploymentTarget: target, SPAFallback: row.CurrentRelease != nil && row.CurrentRelease.SPAFallback,
		ID: row.ID, Kind: row.Kind, Name: row.Name, Category: row.Category,
		Port: optionalPort(row.Port), AccessMode: row.AccessMode, Domain: row.Domain, Enabled: row.Enabled,
		RunState: RunStateUnknown, RuntimeVersion: row.RuntimeVersion,
		ContainerName: row.ContainerName, ContainerID: row.ContainerID, ImageRef: row.ImageRef,
		RootDir: row.RootDir, CurrentRelease: agentReleaseID(row.CurrentRelease), PreviousRelease: agentReleaseID(row.PreviousRelease),
		ExpiryAt: row.ExpiryAt, CreatedAt: row.CreatedAt,
	}
}

// Summaries 按网站页的口径核对容器与 Caddy 状态，仅查询列表上限内的项目。
func (a *AgentFacade) Summaries(ctx context.Context, limit int) ([]WebsiteAgentView, error) {
	if err := a.Authorize(ctx); err != nil {
		return nil, err
	}
	rows, err := a.service.deps.registry.List(ctx)
	if err != nil {
		return nil, err
	}
	if limit > 0 && len(rows) > limit {
		rows = rows[:limit]
	}
	projects, err := a.service.projectRows(ctx, rows, a.service.currentConfigOrNull(ctx))
	if err != nil {
		return nil, err
	}
	views := make([]WebsiteAgentView, len(rows))
	for i, row := range rows {
		views[i] = AgentSummary(row)
		views[i].RunState = projects[i].RunState
	}
	return views, nil
}

// 任务账本还保存引擎响应、网络错误和文件路径。仅提取面板生成的诊断，外部正文留在网站页。
var agentDiagnostic = regexp.MustCompile(`^(?:(?:安装依赖|测试|构建|导出产物)失败：)?(?:` +
	`(?:Maven 依赖仓库访问失败：|构建工具分发包获取失败：)?容器执行(?:步骤)?失败(?:，退出码 [0-9]+)?|` +
	`Docker 操作失败（[0-9]+）|无法传入构建工作区（HTTP [0-9]+）|(?:创建|启动|停止|删除)站点容器失败|` +
	`HTTP 就绪检查，期望 [0-9]+，最后响应 (?:[0-9]+|无响应)，耗时 [0-9]+ ms，检查未通过|内部端口 [0-9]+ 未就绪|` +
	`Caddy 就绪检查失败（[0-9]+ ms）|Caddy 拒绝配置（HTTP [0-9]+）|宿主端口(?:为面板保留|由反向代理保留|已被占用|已被站点占用)：[0-9]+(?:/tcp)?` +
	`)`)

func agentTaskError(message string) string {
	message, _, _ = strings.Cut(message, "\n")
	if reason := agentDiagnostic.FindString(message); reason != "" {
		return reason
	}
	switch message {
	case "", "项目正在执行其他操作", "已构建工作区丢失，请重新部署", "项目名称已存在", "域名已被使用",
		"站点容器身份核对失败", "站点容器挂载身份核对失败", "发布目录不可信", "发布版本目录已存在",
		"产物路径模式无效", "JAR 产物损坏", "构建产物的 Java 字节码版本高于所选 JRE，请调整运行版本后重新部署",
		"静态目录包含链接或已丢失", "静态版本缺少 index.html", "静态目录包含链接或特殊文件", "静态目录不可信",
		"请核实 Caddy 对站点目录的遍历权限", "首页内容与候选 index.html 不一致", "域名路由下发未确认",
		"Caddy 配置回读不一致", "宿主 Caddy 存在面板外的配置，拒绝覆盖", "Caddy 配置已被其他操作更改，已停止下发",
		"任务因面板重启中断，未自动重新发布", "临时来源保留 24 小时，请重新上传或拉取":
		return message
	}
	for _, reason := range []string{"镜像拉取失败", "无法准备镜像", "静态目录含敏感文件或构建工作区", "Maven 依赖仓库访问失败", "构建工具分发包获取失败", "构建容器清理结果未确认", "静态路由或版本恢复未确认", "恢复结果未确认", "安装依赖失败", "测试失败", "构建失败", "导出产物失败"} {
		if strings.Contains(message, reason) {
			return reason
		}
	}
	if strings.Contains(message, context.DeadlineExceeded.Error()) {
		return "部署操作超时"
	}
	return "部署操作失败，请结合阶段结果和网站页详情核实"
}

func agentTask(task deploymentTask) map[string]any {
	return map[string]any{"id": task.ID, "requestId": task.Input.RequestID, "projectId": task.ProjectID, "target": agentTaskTarget(task), "sourceId": task.SourceID, "state": task.State, "stage": task.Stage, "createdAt": task.CreatedAt, "updatedAt": task.UpdatedAt, "testResult": task.TestResult, "error": agentTaskError(task.Error)}
}

// agentTaskDetail 在列表投影之上补充排障与续跑所需的受控事实。入口可用于续跑，启动命令不回传。
func agentTaskDetail(task deploymentTask) map[string]any {
	value := agentTask(task)
	value["phases"] = task.Phases
	// 匹配结果可能覆盖整个工作区。给身份、阶段和纠正证据留出回执空间。
	artifacts := task.Artifacts
	size := 0
	for i, path := range artifacts {
		encoded, _ := json.Marshal(path)
		size += len(encoded) + 1
		if size > 64<<10 {
			value["artifactCount"], value["artifactsTruncated"] = len(artifacts), true
			artifacts = artifacts[:i]
			break
		}
	}
	value["artifacts"] = artifacts
	value["suggestedCommand"] = task.SuggestedCommand
	value["config"] = map[string]any{"target": task.Config.Target, "candidateId": task.Config.CandidateID, "artifact": task.Config.Artifact, "entry": task.Config.Entry}
	return value
}

func agentTaskTarget(task deploymentTask) string {
	if task.Input.ProjectID != "" {
		return task.Input.ProjectID
	}
	return task.Name
}

type AgentTaskStatus struct {
	State, RequestID string
	Stage, UpdatedAt string
	Terminal, Failed bool
	Value            any
	Error            string
	Code             string
}

func (a *AgentFacade) InspectTask(ctx context.Context, id string) (AgentTaskStatus, error) {
	if err := ctx.Err(); err != nil {
		return AgentTaskStatus{}, err
	}
	if a == nil || a.service == nil || a.service.deployments == nil {
		return AgentTaskStatus{}, errors.New("网站任务服务不可用")
	}
	task, err := a.service.deployments.getTask(id)
	if err != nil {
		return AgentTaskStatus{}, err
	}
	// 等待补充配置没有在途执行：交还控制权，由续跑或取消收尾；其余终态须先确认清理完毕。
	terminal := !unsettledDeployment(task) && (task.State == "awaiting-config" || task.State == "succeeded" || task.State == "failed" || task.State == "cancelled" || task.State == "interrupted")
	message, code := "", ""
	if terminal && task.State == "awaiting-config" {
		code = "website-task-awaiting-config"
		message = "网站部署等待补充配置：" + task.Stage
	} else if terminal && task.State != "succeeded" {
		// 原因取面板自写的任务文案；自由构建日志另有归属，不进入模型上下文。
		message = "网站任务未成功完成：" + agentTaskError(task.Error)
		if task.Error == "" {
			message = "网站任务未成功完成：" + task.Stage
		}
	}
	return AgentTaskStatus{State: task.State, RequestID: task.Input.RequestID, Stage: task.Stage, UpdatedAt: task.UpdatedAt, Terminal: terminal, Failed: terminal && task.State != "succeeded", Value: agentTaskDetail(task), Error: message, Code: code}, nil
}

func (a *AgentFacade) LookupTask(ctx context.Context, requestID string) (string, error) {
	if err := ctx.Err(); err != nil {
		return "", err
	}
	if a == nil || a.service == nil || a.service.deployments == nil {
		return "", errors.New("网站任务服务不可用")
	}
	m := a.service.deployments
	m.mu.Lock()
	defer m.mu.Unlock()
	id := ""
	for _, task := range m.tasks {
		if task.Input.RequestID == requestID {
			if id != "" {
				return "", errors.New("网站请求匹配多个任务")
			}
			id = task.ID
		}
	}
	if id == "" {
		return "", errors.New("网站请求尚未找到任务")
	}
	return id, nil
}

// CancelOwnedTask 仅供宿主删除会话后取消精确归属的任务。
func (a *AgentFacade) CancelOwnedTask(ctx context.Context, id, requestID string) error {
	status, err := a.InspectTask(ctx, id)
	if err != nil {
		return err
	}
	if requestID == "" || status.RequestID != requestID {
		return errors.New("网站任务身份不匹配")
	}
	m := a.service.deployments
	return m.cancelTask(deploymentTask{ID: id})
}
