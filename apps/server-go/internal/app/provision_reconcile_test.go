package app

import (
	"context"
	"encoding/json"
	"strings"
	"testing"

	"elysian/server/internal/agent/tools"
	"elysian/server/internal/database"
)

// 管理员对账把 database-provision 域的未知任务交给部署入口按证据核实，不重投原请求。
func TestAgentTaskReconcilerRoutesDatabaseProvision(t *testing.T) {
	provisioning := &database.AgentFacade{}
	// Facade 零值不可用：路由先按可用性拒绝，证明分支确实进入了部署入口。
	err := agentTaskReconciler(nil, nil, provisioning)(context.Background(), tools.TaskReconciliation{Task: tools.TaskReference{Domain: database.ProvisionTaskDomain, ID: "task-1", RequestID: "req-1"}})
	if err == nil {
		t.Fatalf("未装配的部署入口应报不可用：%v", err)
	}
}

func TestProvisionReconciliationBindsCanonicalRequest(t *testing.T) {
	input := database.ProvisionInput{Engine: "MySQL", Version: "8.0", Database: "shop", RequestID: strings.Repeat("b", 64)}
	raw, err := json.Marshal(input)
	if err != nil {
		t.Fatal(err)
	}
	intent := tools.TaskReconciliation{ID: "barrier", Tool: "database_provision", ArgumentsJSON: string(raw),
		Task:     tools.TaskReference{Domain: database.ProvisionTaskDomain, ID: strings.Repeat("a", 64), RequestID: input.RequestID},
		Decision: "confirmed-completed", Evidence: "只读验证"}
	resolution, err := provisionResolutionFromIntent(intent)
	digest, digestErr := database.ProvisionInputDigest(input)
	if err != nil || digestErr != nil || resolution.Digest != digest || resolution.Target != "MySQL/8.0/shop" || resolution.Evidence != intent.Evidence {
		t.Fatalf("对账必须绑定规范身份：%+v %v", resolution, err)
	}
	intent.Task.Digest = strings.Repeat("c", 64)
	if _, err := provisionResolutionFromIntent(intent); err == nil {
		t.Fatal("已有摘要与原参数不符时必须拒绝")
	}
}

func TestProvisionStatusDoesNotExposeAdministrativeEvidence(t *testing.T) {
	status := provisionTaskStatus(database.ProvisionTask{State: database.ProvisionUnknown,
		Resolution: &database.ProvisionResolution{Decision: "confirmed-stopped", Evidence: "operator-only"}})
	raw, err := json.Marshal(status)
	if err != nil || strings.Contains(string(raw), "operator-only") || strings.Contains(string(raw), "resolution") {
		t.Fatalf("管理员证据不得进入模型回执：%s %v", raw, err)
	}
}

func TestInstanceReconciliationBindsToolAndExactContainerName(t *testing.T) {
	input := database.InstanceCreateInput{Engine: "MySQL", Version: "8.0", InstanceName: "db-test",
		NetworkScope: "any-host", HostPort: 33060, ResourceTier: "small", RequestID: strings.Repeat("b", 64)}
	raw, err := json.Marshal(input)
	if err != nil {
		t.Fatal(err)
	}
	target, digest, err := input.Identity()
	if err != nil {
		t.Fatal(err)
	}
	intent := tools.TaskReconciliation{ID: "barrier", Tool: "database_instance_create", ArgumentsJSON: strings.Replace(string(raw), "33060", "33060.0", 1),
		Task:     tools.TaskReference{Domain: database.ProvisionTaskDomain, ID: strings.Repeat("a", 64), RequestID: input.RequestID, Target: target, Digest: digest},
		Decision: "confirmed-completed", Evidence: "只读验证"}
	resolution, err := provisionResolutionFromIntent(intent)
	if err != nil || resolution.Target != "instance/MySQL/8.0/db-test" || resolution.Digest != digest {
		t.Fatalf("实例核实必须绑定实例工具身份：%+v %v", resolution, err)
	}
	intent.ArgumentsJSON = strings.Replace(intent.ArgumentsJSON, "db-test", "other", 1)
	if _, err := provisionResolutionFromIntent(intent); err == nil {
		t.Fatal("改换容器名不得沿用核实身份")
	}
}

func TestDeleteReconciliationBindsLogicalRegistration(t *testing.T) {
	input := database.DeleteInput{ID: strings.Repeat("a", 64), InstanceName: "db-test", RequestID: strings.Repeat("b", 64),
		LogicalID: "1a1a1a1a-1111-4111-8111-111111111111", Database: "shop"}
	target, digest, err := input.Identity()
	if err != nil {
		t.Fatal(err)
	}
	raw, err := json.Marshal(input)
	if err != nil {
		t.Fatal(err)
	}
	intent := tools.TaskReconciliation{Tool: "database_logical_delete", ArgumentsJSON: string(raw),
		Task: tools.TaskReference{Domain: database.ProvisionTaskDomain, RequestID: input.RequestID, Target: target, Digest: digest}}
	if _, err := provisionResolutionFromIntent(intent); err != nil {
		t.Fatalf("已审核的删除参数应能恢复原身份：%v", err)
	}
	intent.ArgumentsJSON = strings.Replace(intent.ArgumentsJSON, input.LogicalID, "1a1a1a1a-1111-4111-8111-222222222222", 1)
	if _, err := provisionResolutionFromIntent(intent); err == nil {
		t.Fatal("改换登记 ID 不得沿用原删除请求的核实身份")
	}
	intent.ArgumentsJSON, intent.Tool = string(raw), "database_instance_delete"
	if _, err := provisionResolutionFromIntent(intent); err == nil {
		t.Fatal("逻辑库的参数不能解释为整个实例的删除")
	}
}
