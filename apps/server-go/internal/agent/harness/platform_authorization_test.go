package harness

import (
	"context"
	"encoding/json"
	"reflect"
	"strings"
	"testing"

	execconfig "elysian/server/internal/agent/execution/config"
	"elysian/server/internal/agent/harness/model"
	hstate "elysian/server/internal/agent/harness/state"
	"elysian/server/internal/agent/harness/toolbridge"
	"elysian/server/internal/agent/tools"
	databasetools "elysian/server/internal/agent/tools/database"
	domaindatabase "elysian/server/internal/database"
)

// 数据库域的写工具按真实登记走一遍运行时授权：登记的 ResourceType 就是授权校验的资源领域，
// 不在白名单内时每次调用都会在审批前以「平台资源授权的领域无效」终止运行。
func TestDatabaseWriteToolsBindGrantResourceInAcceptedDomain(t *testing.T) {
	bridge, err := toolbridge.NewWithPlugins(&dockerCatalogViews{}, databasetools.Plugin(databasetools.Deps{Facade: &domaindatabase.AgentFacade{}}, databasetools.Config{}))
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { _ = bridge.Close(context.Background()) })
	e := &Extensions{MountRoot: "/srv"}
	checked, created := 0, false
	for _, schema := range bridge.Schemas() {
		if schema.Metadata.ReadOnly || schema.Metadata.Exposure != "agent" || schema.Metadata.ResourceKeyArgument == "" {
			continue
		}
		checked++
		if schema.Name == "database_instance_create" {
			created = true
		}
		args, _ := json.Marshal(map[string]string{schema.Metadata.ResourceKeyArgument: "mysql-8"})
		operation := Operation{ID: "op-" + schema.Name, ArgumentsJSON: string(args), Capability: Capability{Name: schema.Name, Source: "builtin", ReadOnly: false, Metadata: schema.Metadata}}
		prepared, err := e.prepareDemandOperation(context.Background(), CapabilitySnapshot{AuthorizationMode: AuthorizationOnDemand}, operation)
		if err != nil {
			t.Errorf("%s 的运行时授权未通过：%v", schema.Name, err)
			continue
		}
		if schema.Name != "database_instance_create" {
			continue
		}
		if want := []execconfig.Resource{{Domain: "database", ID: "mysql-8", Access: "write"}}; !reflect.DeepEqual(prepared.Access.Resources, want) {
			t.Errorf("仅建实例应把审批绑定到 database 域的容器名：got %+v want %+v", prepared.Access.Resources, want)
		}
	}
	if checked == 0 || !created {
		t.Fatalf("未遍历到数据库写工具或缺少仅建实例工具：checked=%d created=%v", checked, created)
	}
}

// 模型提出仅建实例后，运行必须停在人工审批并绑定容器名，而不是在授权准备阶段终止。
func TestDatabaseInstanceCreateProposalWaitsForHumanApproval(t *testing.T) {
	ctx := context.Background()
	bridge, err := toolbridge.NewWithPlugins(&dockerCatalogViews{}, databasetools.Plugin(databasetools.Deps{Facade: &domaindatabase.AgentFacade{}}, databasetools.Config{}))
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { _ = bridge.Close(ctx) })
	client := func(_ context.Context, _ model.Profile, r model.Request) (model.Response, error) {
		if r.ToolChoice == "store_working_memory" {
			return memoryReply(r), nil
		}
		if missingOperationTools(r, "database_instance_create") {
			return searchReply("database_instance_create"), nil
		}
		reply := toolReply("database_instance_create")
		reply.ToolCalls[0].Arguments = json.RawMessage(`{"engine":"MySQL","version":"8.0","instanceName":"mysql-8","resourceTier":"small","networkScope":"container-network","requestId":"` + strings.Repeat("a", 64) + `"}`)
		return reply, nil
	}
	m, session, _ := agentManager(t, client, func(d *Deps) { d.Tools, d.Catalog = bridge, &Extensions{MountRoot: "/srv"} })
	run, _, err := m.CreateTask(ctx, session.ID, AgentInput{RequestID: "database-instance-approval", Content: "创建 MySQL 容器", AuthorizationMode: AuthorizationOnDemand, PermissionMode: PermissionAsk})
	if err != nil {
		t.Fatal(err)
	}
	var current Run
	runtimeEventually(t, func() bool {
		current, err = m.Get(ctx, run.ID)
		return err == nil && (current.Status == StateWaitingApproval || hstate.Terminal(current.Status))
	})
	if err != nil {
		t.Fatal(err)
	}
	if current.Status != StateWaitingApproval {
		t.Fatalf("仅建实例应停在人工审批，而不是终止运行：status=%s reason=%s error=%+v", current.Status, current.EndReason, current.Error)
	}
	approval := waitingApproval(t, m, run.ID)
	want := []execconfig.Resource{{Domain: "database", ID: "mysql-8", Access: "write"}}
	if approval.Operation.Capability.Name != "database_instance_create" || !reflect.DeepEqual(approval.Access.Resources, want) {
		t.Fatalf("审批未绑定仅建实例与容器名：tool=%s resources=%+v", approval.Operation.Capability.Name, approval.Access.Resources)
	}
}

func TestPlatformWriteGrantIsIndependentOfPermissionMode(t *testing.T) {
	operation := Operation{Capability: Capability{Name: "database_remove", Source: "builtin", Metadata: tools.Metadata{Exposure: "agent", ResourceType: "database", ResourceKeyArgument: "id"}}, ArgumentsJSON: `{"id":"db-1"}`}
	for _, mode := range []PermissionMode{PermissionAsk, PermissionAssist, PermissionFull} {
		for _, test := range []struct {
			name    string
			grant   execconfig.Grant
			allowed bool
		}{
			{"missing", execconfig.Grant{}, false},
			{"disabled", execconfig.Grant{Resources: []execconfig.Resource{{Domain: "database", ID: "db-1", Access: "write"}}}, false},
			{"read-only", execconfig.Grant{Enabled: true, Resources: []execconfig.Resource{{Domain: "database", ID: "db-1", Access: "read"}}}, false},
			{"different-id", execconfig.Grant{Enabled: true, Resources: []execconfig.Resource{{Domain: "database", ID: "db-2", Access: "write"}}}, false},
			{"different-domain", execconfig.Grant{Enabled: true, Resources: []execconfig.Resource{{Domain: "website", ID: "db-1", Access: "write"}}}, false},
			{"exact-write", execconfig.Grant{Enabled: true, Resources: []execconfig.Resource{{Domain: "database", ID: "db-1", Access: "write"}}}, true},
		} {
			t.Run(string(mode)+"/"+test.name, func(t *testing.T) {
				snapshot := CapabilitySnapshot{PermissionMode: mode, Grants: []execconfig.Grant{test.grant}}
				err := authorizeOperationScope(snapshot, operation)
				if (err == nil) != test.allowed {
					t.Fatalf("grant decision=%v allowed=%v", err, test.allowed)
				}
			})
		}
	}
}

func TestFilesRequireFixedDirectoryGrantsForEveryTarget(t *testing.T) {
	operation := Operation{Capability: Capability{Name: "file_move", Source: "builtin", Metadata: tools.Metadata{Exposure: "agent", ResourceType: "filesystem", ResourceKeyArgument: "root"}}, ArgumentsJSON: `{"root":"/srv/app","path":"a.txt","target":"b.txt"}`}
	snapshot := CapabilitySnapshot{PermissionMode: PermissionFull, Grants: []execconfig.Grant{{Enabled: true, Directories: []execconfig.Directory{{Path: "/srv/app", Access: "ro"}}}}}
	if authorizeOperationScope(snapshot, operation) == nil {
		t.Fatal("full mode bypassed read-only directory grant")
	}
	snapshot.Grants[0].Directories[0].Access = "rw"
	if err := authorizeOperationScope(snapshot, operation); err != nil {
		t.Fatal(err)
	}
	operation.ArgumentsJSON = `{"root":"/srv/app","path":"a.txt","target":"../../etc/passwd"}`
	if authorizeOperationScope(snapshot, operation) == nil {
		t.Fatal("move escaped authorized directory")
	}
	operation.Capability.Metadata.Exposure = "human"
	operation.ArgumentsJSON = `{"root":"/srv/app","path":"a.txt","target":"b.txt"}`
	if authorizeOperationScope(snapshot, operation) == nil {
		t.Fatal("full mode exposed human-only tool")
	}
}

func TestTaskCancellationOwnsControlLeaseWithoutReleasingTaskResource(t *testing.T) {
	c := Capability{Name: "website_deployment_cancel", Source: "builtin", Metadata: tools.Metadata{Exposure: "agent", Action: "cancel", Async: true, TaskDomain: "website", TaskIDArgument: "taskId", ResourceType: "website", ResourceKeyArgument: "id"}}
	claims, _ := operationResourceClaims(CapabilitySnapshot{}, Operation{Capability: c, ArgumentsJSON: `{"id":"site-1","taskId":"task-1"}`})
	if len(claims) != 1 || claims[0].Kind != "task-control" || claims[0].Key != "task-1" {
		t.Fatalf("cancel claim=%+v", claims)
	}
	if hstate.ResourceSetsConflict(claims, []ResourceClaim{{Kind: "website", Authority: "platform", Key: "site-1", Access: "write"}}) {
		t.Fatal("cancel deadlocks behind the accepted task's own resource lease")
	}
	if hstate.ResourceSetsConflict(claims, []ResourceClaim{{Kind: "filesystem", Authority: "local", Key: "/", Access: "write", Subtree: true}}) {
		t.Fatal("cancel deadlocks behind the accepted task's filesystem lease")
	}
	if !hstate.ResourceSetsConflict(claims, claims) {
		t.Fatal("parallel cancellation calls are not serialized")
	}
}

func TestPlatformContentClaimsConflictWithHostFilesAndExecutionGrants(t *testing.T) {
	for _, domain := range []string{"website", "container-app"} {
		for _, readOnly := range []bool{true, false} {
			op := Operation{Capability: Capability{Name: "content", Source: "builtin", ReadOnly: readOnly, Metadata: tools.Metadata{Domain: domain, ResourceType: domain, ResourceKeyArgument: "id"}}, ArgumentsJSON: `{"id":"project"}`}
			claims, _ := operationResourceClaims(CapabilitySnapshot{}, op)
			for _, hostReadOnly := range []bool{true, false} {
				host := Operation{Capability: Capability{Name: "file", Source: "builtin", ReadOnly: hostReadOnly, Metadata: tools.Metadata{ResourceType: "filesystem", ResourceKeyArgument: "root"}}, ArgumentsJSON: `{"root":"/srv/project"}`}
				hostClaims, _ := operationResourceClaims(CapabilitySnapshot{}, host)
				want := !readOnly || !hostReadOnly
				if got := hstate.ResourceSetsConflict(claims, hostClaims); got != want {
					t.Fatalf("%s read=%v hostRead=%v conflict=%v want=%v claims=%+v host=%+v", domain, readOnly, hostReadOnly, got, want, claims, hostClaims)
				}
			}
			mount := Operation{TaskID: "other-task", Capability: Capability{Name: "mcp_example", Source: "mcp-tool"}, ArgumentsJSON: `{}`, Execution: &ExecutionPlan{Grant: &execconfig.Grant{Directories: []execconfig.Directory{{Path: "/another/project", Access: "rw"}}}}}
			mountClaims, _ := operationResourceClaims(CapabilitySnapshot{}, mount)
			if !hstate.ResourceSetsConflict(claims, mountClaims) {
				t.Fatalf("%s content access did not conflict with writable host execution grant", domain)
			}
		}
	}
}

func TestTaskObservationDoesNotWaitForSubmissionLease(t *testing.T) {
	for _, domain := range []string{"website", "container-app-build", "docker-image-pull", "database"} {
		original := []ResourceClaim{{Kind: "filesystem", Authority: "local", Key: "/", Access: "write", Subtree: true}, {Kind: domain, Authority: "local", Key: "/project", Access: "write"}}
		cancel := []ResourceClaim{{Kind: "task-control", Authority: domain, Key: "task-1", Access: "write"}}
		for _, action := range []string{"task_status", "task_logs", "task_list"} {
			capability := Capability{Name: action, Source: "builtin", ReadOnly: true, Metadata: tools.Metadata{Action: action, TaskDomain: domain, TaskIDArgument: "taskId", ResourceType: domain, ResourceKeyArgument: "id"}}
			claims, _ := operationResourceClaims(CapabilitySnapshot{}, Operation{Capability: capability, ArgumentsJSON: `{"id":"project","taskId":"task-1"}`})
			if hstate.ResourceSetsConflict(claims, original) {
				t.Fatalf("%s/%s blocked behind accepted task resource: %+v", domain, action, claims)
			}
			if !hstate.ResourceSetsConflict(claims, cancel) {
				t.Fatalf("%s/%s did not serialize with cancellation", domain, action)
			}
			if hstate.ResourceSetsConflict(claims, claims) {
				t.Fatalf("%s/%s serialized read-only task observers", domain, action)
			}
		}
	}
}
