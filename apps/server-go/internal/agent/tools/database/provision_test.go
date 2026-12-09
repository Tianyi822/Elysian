package database

import (
	"context"
	"encoding/json"
	"slices"
	"strings"
	"testing"

	"elysian/server/internal/agent/tools"
	domain "elysian/server/internal/database"
)

func schemaByName(t *testing.T, schemas []tools.PublicSchema, name string) tools.PublicSchema {
	t.Helper()
	for _, schema := range schemas {
		if schema.Name == name {
			return schema
		}
	}
	t.Fatalf("未登记 %s", name)
	return tools.PublicSchema{}
}

// 新聊天只在数据库域入口注入后获得发现、建实例与建库的工具。
func TestAgentDatabaseToolsRegisterOnlyWithAFacade(t *testing.T) {
	bare, err := tools.NewRuntime(context.Background(), Plugin(Deps{}, Config{}))
	if err != nil {
		t.Fatal(err)
	}
	defer bare.Close(context.Background())
	for _, schema := range bare.Schemas() {
		switch schema.Name {
		case "database_instances", "database_instance_check", "database_instance_create", "database_provision", "database_logical_delete", "database_instance_delete":
			t.Fatalf("没有域入口时不得登记 %s", schema.Name)
		}
	}
	runtime, err := tools.NewRuntime(context.Background(), Plugin(Deps{Facade: &domain.AgentFacade{}}, Config{}))
	if err != nil {
		t.Fatal(err)
	}
	defer runtime.Close(context.Background())
	schemas := runtime.Schemas()

	check := schemaByName(t, schemas, "database_instance_check")
	if meta := check.Metadata; !meta.ReadOnly || meta.Effect != "read" || meta.Async || meta.Domain != "database" || meta.Exposure != "agent" {
		t.Fatalf("管理员登录核对必须是只读工具：%+v", meta)
	}
	if properties := check.Parameters["properties"].(map[string]any); len(properties) != 1 || properties["id"] == nil {
		t.Fatalf("核对工具只接受完整实例 ID：%v", properties)
	}

	for _, name := range []string{"database_logical_delete", "database_instance_delete"} {
		meta := schemaByName(t, schemas, name).Metadata
		if meta.ReadOnly || meta.Effect != "write" || !meta.Async || meta.TaskDomain != domain.ProvisionTaskDomain ||
			meta.TaskRequestArgument != "requestId" || meta.ResourceType != "database" || meta.ResourceKeyArgument != "id" {
			t.Fatalf("%s 必须是关联完整实例 ID 的数据库异步写工具：%+v", name, meta)
		}
	}

	instances := schemaByName(t, schemas, "database_instances")
	if !instances.Metadata.ReadOnly || !instances.Metadata.Default || instances.Metadata.Effect != "read" ||
		instances.Metadata.Domain != "database" || instances.Metadata.Exposure != "agent" || instances.Metadata.Version != "1" {
		t.Fatalf("实例发现应为只读、默认可见的 database 工具：%+v", instances.Metadata)
	}
	for _, want := range []string{"不含密码", "接管", "plan"} {
		if !strings.Contains(instances.Description, want) {
			t.Errorf("实例发现描述缺少 %q：%s", want, instances.Description)
		}
	}

	provision := schemaByName(t, schemas, "database_provision")
	meta := provision.Metadata
	if meta.ReadOnly || meta.Effect != "write" || !meta.Async || meta.TaskDomain != domain.ProvisionTaskDomain ||
		meta.TaskRequestArgument != "requestId" || meta.Version != "1" || meta.Domain != "database" ||
		meta.Exposure != "agent" || meta.ResourceType != "database" || meta.ResourceKeyArgument != "database" {
		t.Fatalf("部署应为 database 域的异步写工具：%+v", meta)
	}
	for _, want := range []string{"不新建容器", "数据库页", "request_user_input", "docker_host_capacity", "8.0"} {
		if !strings.Contains(provision.Description, want) {
			t.Errorf("部署描述缺少 %q：%s", want, provision.Description)
		}
	}
	raw, err := json.Marshal(provision.Parameters)
	if err != nil {
		t.Fatal(err)
	}
	var shape struct {
		Required []string `json:"required"`
	}
	if err := json.Unmarshal(raw, &shape); err != nil {
		t.Fatal(err)
	}
	for _, need := range []string{"engine", "version", "database", "requestId"} {
		if !slices.Contains(shape.Required, need) {
			t.Errorf("部署必须要求 %s：%s", need, raw)
		}
	}
	create := schemaByName(t, schemas, "database_instance_create")
	if create.Metadata.ReadOnly || create.Metadata.Effect != "write" || !create.Metadata.Async ||
		create.Metadata.TaskDomain != domain.ProvisionTaskDomain || create.Metadata.ResourceType != "database" ||
		create.Metadata.Domain != "database" || create.Metadata.ResourceKeyArgument != "instanceName" {
		t.Fatalf("实例创建应为 database 域的异步写工具并绑定审批中的容器名称：%+v", create.Metadata)
	}
	properties := create.Parameters["properties"].(map[string]any)
	for _, name := range []string{"database", "username", "instance", "newInstance", "password", "env"} {
		if _, exists := properties[name]; exists {
			t.Errorf("仅建实例不应接受 %s", name)
		}
	}
	for name, wants := range map[string][]string{"database_provision": {"部署数据库", "建库"}, "database_instances": {"数据库实例"}, "database_instance_create": {"创建 MySQL 容器", "仅建实例"}, "database_logical_delete": {"删除逻辑库", "drop database"}, "database_instance_delete": {"删除数据库实例"}} {
		schema := schemaByName(t, schemas, name)
		joined := strings.Join(schema.SearchNames, " ")
		for _, want := range wants {
			if !strings.Contains(joined, want) {
				t.Errorf("%s 应能按 %q 搜到：%s", name, want, joined)
			}
		}
	}
}

// 没有装配域对象时调用失败而不 panic，也不会返回任务引用。
func TestAgentDatabaseToolsFailClosedWithoutDomain(t *testing.T) {
	runtime, err := tools.NewRuntime(context.Background(), Plugin(Deps{Facade: &domain.AgentFacade{}}, Config{}))
	if err != nil {
		t.Fatal(err)
	}
	defer runtime.Close(context.Background())
	if _, err := runtime.Execute(context.Background(), "database_instances", map[string]any{"engine": "MySQL"}); err == nil {
		t.Fatal("未装配时不得返回实例列表")
	}
	args := map[string]any{"engine": "MySQL", "version": "8.0", "database": "shop", "requestId": strings.Repeat("a", 64)}
	if _, err := runtime.Execute(context.Background(), "database_provision", args); err == nil {
		t.Fatal("未装配时不得受理部署")
	}
	// 缺少必填参数在进入域之前就被拒绝。
	if _, err := runtime.Execute(context.Background(), "database_provision", map[string]any{"engine": "MySQL"}); err == nil {
		t.Fatal("缺少必填参数应被拒绝")
	}
}
