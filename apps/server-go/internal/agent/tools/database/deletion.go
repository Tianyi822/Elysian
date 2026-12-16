package database

import (
	"elysian/server/internal/agent/kardia"
	"elysian/server/internal/agent/toolmeta"
	"elysian/server/internal/agent/tools"
	domain "elysian/server/internal/database"
	"elysian/server/internal/seam"
	"elysian/server/internal/shared"
)

func (s *Service) deleteDescriptor(logical bool, requestID tools.Schema) tools.Descriptor {
	name, action := toolmeta.DatabaseInstanceDelete, "instance_delete"
	description := "永久删除一个已停止的面板受管 MySQL、MariaDB 或 Redis 实例及其专属数据卷，清除该实例全部登记；卷中的所有数据都会丢失。仅在用户明确要求删除整个实例及数据时使用，先通过 database_instances 核对完整实例 ID、名称、归属与状态。接管或未接管的自装实例不适用。相同参数重试复用原 requestId"
	aliases := []string{"删除数据库实例", "删除数据库容器", "删除 MySQL 实例", "删除 MariaDB 实例", "删除 Redis 实例", "drop database instance"}
	required := []string{"id", "instanceName", "requestId"}
	properties := map[string]tools.Schema{
		"id":           {Type: tools.SchemaString, Pattern: "^[a-f0-9]{64}$", Description: "database_instances 返回的完整实例 ID"},
		"instanceName": {Type: tools.SchemaString, Description: "database_instances 返回的实例名称"},
		"requestId":    requestID,
	}
	if logical {
		name, action = toolmeta.DatabaseLogicalDelete, "logical_delete"
		description = "永久删除运行中 MySQL 或 MariaDB 实例内由面板登记的单个逻辑库及其专属账号。只影响该库和账号，保留实例、数据卷和其他库。用 database_instances 核对 id、instanceName 以及 databases 中的 logicalId（条目的 id）和 database（条目的 name）。系统库、未登记库和 Redis ACL 用户不适用。相同参数重试复用原 requestId"
		aliases = []string{"删除数据库", "删除逻辑库", "drop database", "MySQL 删库", "MariaDB 删库"}
		required = append(required, "logicalId", "database")
		properties["logicalId"] = tools.Schema{Type: tools.SchemaString, Description: "database_instances 中目标实例的 databases 条目 ID"}
		properties["database"] = tools.Schema{Type: tools.SchemaString, Description: "目标逻辑库名称，须与这个登记 ID 匹配"}
	}
	return tools.Descriptor{Name: name, Description: description, SearchNames: aliases,
		Parameters: tools.Schema{Type: tools.SchemaObject, Required: required, Properties: properties},
		Metadata: tools.Metadata{Domain: "database", Backend: "domain", Action: action, Effect: "write", Exposure: "agent",
			ResourceType: "database", ResourceKeyArgument: "id", Version: "1", Async: true,
			TaskDomain: domain.ProvisionTaskDomain, TaskRequestArgument: "requestId"},
		Handler: func(c *kardia.Context, args tools.Arguments) (any, error) {
			if ctx := tools.Lifetime(c); seam.PanelScope(ctx) != "" {
				if err := tools.ConsumeBackend(ctx, tools.DispatchID(ctx)); err != nil {
					return nil, err
				}
				id, _ := tools.StringArg(args, "id")
				if logical {
					logicalID, _ := tools.StringArg(args, "logicalId")
					return true, s.deps.Facade.RemoveLogical(ctx, id, logicalID)
				}
				volume, _ := tools.StringArg(args, "volumeName")
				return true, s.deps.Facade.RemoveStoppedInstance(ctx, id, volume)
			}
			input, err := DecodeDeleteInput(name, args)
			if err != nil {
				return nil, &tools.BusinessError{Code: "tool-arguments-rejected", Message: err.Error(), NotDispatched: true}
			}
			task, err := s.deps.Facade.SubmitDelete(tools.Lifetime(c), input)
			if err != nil {
				return nil, agentBusinessError(err)
			}
			return tools.Submission{Value: task, Task: tools.TaskReference{Domain: domain.ProvisionTaskDomain, ID: task.ID,
				RequestID: task.RequestID, Target: task.Target, Digest: task.Digest}}, nil
		},
	}
}

// DecodeDeleteInput is also used for reconstruction of the original task identity.
func DecodeDeleteInput(name string, args map[string]any) (domain.DeleteInput, error) {
	var input domain.DeleteInput
	fields := map[string]*string{"id": &input.ID, "instanceName": &input.InstanceName, "requestId": &input.RequestID}
	switch name {
	case toolmeta.DatabaseLogicalDelete:
		fields["logicalId"], fields["database"] = &input.LogicalID, &input.Database
	case toolmeta.DatabaseInstanceDelete:
	default:
		return input, shared.InvalidRequest("数据库删除工具无效")
	}
	if len(args) != len(fields) {
		return input, shared.InvalidRequest("仅接受删除工具定义的精确目标与请求编号")
	}
	for key, target := range fields {
		value, ok := tools.StringArg(args, key)
		if !ok || value == "" {
			return input, shared.InvalidRequest("删除操作缺少必要的目标信息")
		}
		*target = value
	}
	_, _, err := input.Identity()
	return input, err
}
