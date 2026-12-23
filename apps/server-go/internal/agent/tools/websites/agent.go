package websites

import (
	"encoding/json"
	"errors"

	"elysian/server/internal/agent/kardia"
	"elysian/server/internal/agent/tools"
	"elysian/server/internal/seam"
	domain "elysian/server/internal/websites"
)

func (s *Service) agentDescriptors() []tools.Descriptor {
	text := tools.Schema{Type: tools.SchemaString}
	health := tools.Schema{Type: tools.SchemaObject, Description: "可选就绪检查。动态站默认 TCP，更新省略时继承当前版本。静态站固定核实 Caddy 路由与首页，只能追加 HTTP。HTTP 检查失败时恢复上一版本。", Required: []string{"mode"}, Properties: map[string]tools.Schema{
		"mode":           {Type: tools.SchemaString, Enum: tools.EnumOf("tcp", "http")},
		"path":           {Type: tools.SchemaString, Description: "站内 HTTP 路径，默认 /"},
		"expectedStatus": {Type: tools.SchemaInteger, Description: "期望状态码 200–499，默认 200"},
		"timeoutSeconds": {Type: tools.SchemaInteger, Description: "HTTP 检查等待 5–120 秒，默认 30"},
	}}
	config := tools.Schema{Type: tools.SchemaObject, Required: []string{"candidateId", "target", "command", "skipTests"}, Properties: map[string]tools.Schema{
		"spaFallback": {Type: tools.SchemaBoolean, Description: "仅静态站可启用单页应用的页面导航回退，默认关闭"}, "healthCheck": health, "candidateId": text, "buildVersion": text, "runtimeVersion": text, "toolVersion": text, "entry": text, "artifact": text,
		"target": {Type: tools.SchemaString, Enum: tools.EnumOf("static", "service")}, "command": text, "skipTests": {Type: tools.SchemaBoolean},
		"testSteps": {Type: tools.SchemaArray, Items: &text}, "buildSteps": {Type: tools.SchemaArray, Items: &text},
	}}
	deployment := tools.Schema{Type: tools.SchemaObject, Required: []string{"sourceId", "requestId", "name", "access", "config"}, Properties: map[string]tools.Schema{
		"sourceId": text, "projectId": text, "requestId": text, "name": text, "port": {Type: tools.SchemaInteger, Description: "仅静态域名站点省略，其余必须指定 1–65535 的端口"}, "note": text, "config": config,
		"access": {Type: tools.SchemaObject, Required: []string{"mode"}, Properties: map[string]tools.Schema{"mode": {Type: tools.SchemaString, Enum: tools.EnumOf("direct", "domain")}, "domain": text}},
	}}
	resume := tools.Schema{Type: tools.SchemaObject, Required: []string{"artifact"}, Properties: map[string]tools.Schema{
		"artifact": {Type: tools.SchemaString, Description: "工作区内的部署产物相对路径。优先从候选产物选择，无候选时向用户确认路径"},
		"entry":    {Type: tools.SchemaString, Description: "动态服务的入口，如主类或入口文件；静态站不适用"},
		"command":  {Type: tools.SchemaString, Description: "动态服务的启动命令，可参考任务详情的建议命令；静态站不适用"},
	}}
	var descriptors []tools.Descriptor
	for _, spec := range []struct {
		name, action, description string
		write, async              bool
		required                  []string
	}{
		{"website_runtimes", "runtimes", "读取官方精确版本运行时目录", false, false, nil},
		{"website_sources_list", "sources", "列出网站页已上传或拉取、仍在保留期内的来源，用于取得 sourceId；不含来源地址与凭据，Agent 不获取新来源", false, false, nil},
		{"website_source_get", "source", "读取已准备来源及其完整分析报告，不含来源地址或凭据", false, false, []string{"sourceId"}},
		{"website_source_analysis", "source", "读取已准备来源的候选项目、入口、测试和构建建议；不获取新来源", false, false, []string{"sourceId"}},
		{"website_deployment_submit", "deploy", "审批后提交网站部署；已有项目使用精确项目ID，新项目使用精确授权名称且仅直连；源码、构建和启动命令固定在本次审批中", true, true, []string{"id", "deployment"}},
		{"website_deployment_resume", "resume", "审批后让等待补充配置的部署任务按确认的产物、入口与启动命令继续；续跑同一任务，不重新构建", true, true, []string{"id", "taskId", "requestId", "config"}},
		{"website_deployments_list", "tasks", "读取网站项目的部署任务摘要；省略项目时跨项目读取最近 100 条", false, false, nil},
		{"website_deployment_get", "task", "读取指定网站项目的部署任务状态", false, false, []string{"id", "taskId"}},
		{"website_deployment_cancel", "cancel", "审批后请求取消指定网站部署，回执不代表清理已经结束", true, true, []string{"id", "taskId"}},
		{"website_deployment_logs", "task_logs", "读取部署阶段、时间与测试结果的有界结构化日志，秘密风险自由输出不进入模型", false, false, []string{"id", "taskId"}},
		{"website_logs", "logs", "读取网站当前与上一版本的日志状态：静态站返回面板自写的运行事件原文，容器站只返回日志行数与级别统计；应用自由输出不进入模型", false, false, []string{"id"}},
		{"website_access_logs", "access_logs", "读取静态站点的访问记录：原始路径、状态码与耗时，按时间倒序分页；不含查询串与请求头，内部探测已省略", false, false, []string{"id"}},
		{"website_access_set", "access", "审批后切换直连或域名访问；切回直连时省略域名，静态域名站还须给出端口；只复用管理员已配置且适用于目标域名的证书，不接受密钥原文", true, false, []string{"id", "mode"}},
		{"website_rollback", "rollback", "审批后将指定网站回滚到精确上一成功版本，稳定请求标识防止重复回滚", true, true, []string{"id", "requestId", "releaseId"}},
		{"website_power", "power", "审批后按项目启动、停止或重启已有网站；静态站点由宿主 Caddy 提供文件，不支持重启", true, false, []string{"id", "action"}},
		{"website_start", "start", "审批后启动已有网站项目", true, false, []string{"id"}},
		{"website_stop", "stop", "审批后停止已有网站项目", true, false, []string{"id"}},
		{"website_remove", "remove", "审批后删除已有网站及数据", true, false, []string{"id"}},
	} {
		spec := spec
		properties := map[string]tools.Schema{}
		for _, key := range spec.required {
			properties[key] = text
			switch key {
			case "deployment":
				properties[key] = deployment
			case "config":
				properties[key] = resume
			}
		}
		if spec.action == "power" {
			properties["action"] = tools.Schema{Type: tools.SchemaString, Enum: tools.EnumOf("start", "stop", "restart")}
		}
		if spec.action == "logs" || spec.action == "task_logs" {
			properties["cursor"] = text
			properties["limit"] = tools.Schema{Type: tools.SchemaInteger}
		}
		if spec.action == "access_logs" {
			// 访问记录按文件身份与偏移分页，每页条数由服务端固定。
			properties["cursor"] = text
		}
		effect := "read"
		if spec.write {
			effect = "write"
		}
		metadata := tools.Metadata{Domain: "website", Backend: "domain", Action: spec.action, Effect: effect, Exposure: "agent", ReadOnly: !spec.write, Async: spec.async, Version: "1", ResourceType: "website", ResourceKeyArgument: "id"}
		if spec.action == "access" {
			metadata.Version = "3"
			properties["domain"] = text
			properties["port"] = tools.Schema{Type: tools.SchemaInteger, Description: "静态域名站切换到直连时填写端口 1–65535"}
		}
		if spec.action == "tasks" {
			metadata.Action, metadata.TaskDomain, metadata.Version = "task_list", "website", "2"
			properties["id"] = text
		}
		if spec.action == "logs" {
			metadata.Version = "2"
		}
		if spec.action == "task" || spec.action == "task_logs" {
			metadata.Action = "task_status"
			if spec.action == "task_logs" {
				metadata.Action = "task_logs"
			}
			metadata.TaskDomain, metadata.TaskIDArgument = "website", "taskId"
		}
		if spec.async {
			metadata.TaskDomain = "website"
			switch spec.action {
			case "deploy":
				metadata.Version = "3"
				metadata.TaskRequestArgument = "/deployment/requestId"
			case "rollback":
				metadata.TaskRequestArgument = "requestId"
			case "resume":
				metadata.TaskIDArgument, metadata.TaskRequestArgument = "taskId", "requestId"
			default:
				metadata.Action = "cancel"
				metadata.TaskIDArgument = "taskId"
			}
		}
		if spec.action == "runtimes" || spec.action == "source" || spec.action == "sources" {
			metadata.ResourceType, metadata.ResourceKeyArgument = "", ""
			metadata.Default = spec.action != "sources"
		}
		var searchNames []string
		switch spec.name {
		case "website_sources_list":
			searchNames = []string{"来源列表", "已上传的源码"}
		case "website_source_get":
			// 承接已退役 website_source_analysis 的搜索意图；返回体本就内嵌完整分析报告。
			searchNames = []string{"来源分析", "构建建议"}
		case "website_deployment_get":
			// 承接已退役 website_deployment_logs 的搜索意图；任务投影已含阶段、时间与测试结果。
			searchNames = []string{"部署日志", "部署阶段"}
		}
		descriptors = append(descriptors, tools.Descriptor{Name: spec.name, Description: spec.description, SearchNames: searchNames, Parameters: tools.Schema{Type: tools.SchemaObject, Required: spec.required, Properties: properties}, Metadata: metadata, Handler: func(c *kardia.Context, args tools.Arguments) (any, error) {
			raw, err := json.Marshal(args)
			if err != nil {
				return nil, err
			}
			ctx := tools.Lifetime(c)
			action := spec.action
			if tools.FrozenMetadata(ctx).Version == "1" {
				// 旧 Run 只能看日志统计，且任务列表必须绑定项目。
				if action == "logs" {
					action = "logs_summary"
				}
				if id, _ := args["id"].(string); action == "tasks" && id == "" {
					return nil, &tools.BusinessError{Code: "website-project-required", Message: "需要指定项目"}
				}
			}
			value, err := s.deps.Facade.Call(ctx, action, raw)
			if rejected, ok := err.(*domain.AgentPreflightError); ok {
				return nil, &tools.BusinessError{Code: "website-" + spec.action + "-rejected", Message: rejected.Message, NotDispatched: true}
			}
			if err != nil || !spec.async || seam.PanelScope(ctx) != "" {
				return value, err
			}
			fields, ok := value.(map[string]any)
			if !ok {
				return nil, errors.New("网站任务回执无效")
			}
			id, _ := fields["id"].(string)
			requestID, _ := fields["requestId"].(string)
			return tools.Submission{Value: value, Task: tools.TaskReference{Domain: "website", ID: id, RequestID: requestID}}, nil
		}})
	}
	return descriptors
}
