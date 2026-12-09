package harness

import (
	"context"
	"reflect"
	"strings"
	"testing"
	"time"

	"elysian/server/internal/agent/harness/sessionstore"
	"elysian/server/internal/agent/harness/state"
	"elysian/server/internal/agent/tools"
)

// 容量预检与数据库实例发现是只读的已审核平台读取，新聊天免审批调用。
func TestCapacityAndDatabaseInstanceDiscoveryAreConfirmedPlatformReads(t *testing.T) {
	for _, name := range []string{"docker_host_capacity", "database_instances", "database_instance_check"} {
		capability := Capability{Name: name, Source: "builtin", ReadOnly: true, Metadata: tools.Metadata{Domain: "docker", Exposure: "agent", ReadOnly: true}}
		if !confirmedPlatformRead(capability) {
			t.Fatalf("%s 应是免审批的已审核平台读取", name)
		}
	}
	for _, name := range []string{"database_provision", "database_instance_create", "database_logical_delete", "database_instance_delete"} {
		if confirmedPlatformRead(Capability{Name: name, Source: "builtin", ReadOnly: true, Metadata: tools.Metadata{Domain: "database", Exposure: "agent", ReadOnly: true}}) {
			t.Fatalf("%s 不得按只读工具放行", name)
		}
	}
}

// 缺任务 ID 的核实契约按已审核的精确版本放行。
func TestMissingTaskVerificationAcceptsReviewedCreateServiceVersions(t *testing.T) {
	for _, version := range []string{"3", "4", "5"} {
		capability := Capability{Name: "docker_container_create_service", Source: "builtin", Metadata: tools.Metadata{Async: true, Version: version}}
		if !supportsMissingTaskVerification(capability) {
			t.Fatalf("create_service v%s 应支持缺任务 ID 的核实", version)
		}
	}
	future := Capability{Name: "docker_container_create_service", Source: "builtin", Metadata: tools.Metadata{Async: true, Version: "6"}}
	if supportsMissingTaskVerification(future) {
		t.Fatal("未经审核的版本不得放行缺任务 ID 的核实")
	}
}

// 数据库域的新工具不在退役名单里；领域说明与搜索别名覆盖「复用优先的数据库部署」。
func TestNewDatabaseToolsAreNotRetiredAndDiscoverable(t *testing.T) {
	for _, name := range []string{"database_list", "database_create", "database_task_status", "database_container_remove"} {
		if !retiredDatabaseTool(name) {
			t.Errorf("已退役的 %s 必须继续对新聊天隐藏", name)
		}
	}
	for _, name := range []string{"database_instances", "database_instance_check", "database_instance_create", "database_provision", "database_logical_delete", "database_instance_delete"} {
		if retiredDatabaseTool(name) {
			t.Errorf("新工具 %s 不得被前缀匹配误伤", name)
		}
	}
	if !strings.Contains(state.DomainBoundaries["database"], "复用") || !strings.Contains(state.DomainBoundaries["database"], "接管") {
		t.Fatalf("数据库领域说明应讲清复用与接管：%s", state.DomainBoundaries["database"])
	}
	if !strings.Contains(state.DomainBoundaries["docker"], "容量") {
		t.Fatalf("docker 领域说明应提到容量核对：%s", state.DomainBoundaries["docker"])
	}
	if keywords := discoveryDomainKeywords("database", "builtin"); !strings.Contains(keywords, "数据库") {
		t.Fatalf("数据库领域缺少搜索别名：%s", keywords)
	}
	for _, name := range []string{"database_provision", "database_instance_create", "database_logical_delete", "database_instance_delete"} {
		capability := Capability{Name: name, Source: "builtin", Metadata: tools.Metadata{Async: true, Version: "1"}}
		if !supportsMissingTaskVerification(capability) {
			t.Fatalf("%s v1 应支持缺任务 ID 的核实", name)
		}
	}
}

// 续聊与编辑重发补齐已审核的数据库工具，保持原会话环境。
func TestAuditedDatabaseToolsReachContinuedChats(t *testing.T) {
	m := &Manager{deps: Deps{Tools: &dockerSelectionTools{schemas: []tools.PublicSchema{
		{Name: "database_instances", Metadata: tools.Metadata{Domain: "database", Exposure: "agent", ReadOnly: true}},
		{Name: "database_instance_check", Metadata: tools.Metadata{Domain: "database", Exposure: "agent", ReadOnly: true}},
		{Name: "database_instance_create", Metadata: tools.Metadata{Domain: "database", Exposure: "agent"}},
		{Name: "database_provision", Metadata: tools.Metadata{Domain: "database", Exposure: "agent"}},
		{Name: "database_logical_delete", Metadata: tools.Metadata{Domain: "database", Exposure: "agent"}},
		{Name: "database_instance_delete", Metadata: tools.Metadata{Domain: "database", Exposure: "agent"}},
		{Name: "database_create", Metadata: tools.Metadata{Domain: "database", Exposure: "agent"}},
		{Name: "database_unreviewed", Metadata: tools.Metadata{Domain: "database", Exposure: "agent"}},
		{Name: "database_human", Metadata: tools.Metadata{Domain: "database", Exposure: "human"}},
		{Name: "docker_images_list", Metadata: tools.Metadata{Domain: "docker", Exposure: "agent"}},
	}}}}
	before := Environment{Tools: []string{"already_selected", "database_create"}, TrustedReadOnly: []string{"database_create"}}
	got := m.withCurrentAgentTools(before)
	want := []string{"already_selected", "database_instance_check", "database_instance_create", "database_instance_delete", "database_instances", "database_logical_delete", "database_provision", "docker_images_list"}
	if !reflect.DeepEqual(got.Tools, want) {
		t.Fatalf("续聊应补齐已审核的数据库工具并去掉退役名：%v", got.Tools)
	}
	if len(got.TrustedReadOnly) != 0 {
		t.Fatalf("退役的只读信任仍被继承：%v", got.TrustedReadOnly)
	}
	if !reflect.DeepEqual(before.Tools, []string{"already_selected", "database_create"}) {
		t.Fatalf("补齐改写了保存的环境：%v", before.Tools)
	}
}

func TestDatabaseDeletionInventoryAndApproval(t *testing.T) {
	metadata := tools.Metadata{Domain: "database", Exposure: "agent", Effect: "write", Async: true, ResourceType: "database"}
	snapshot := CapabilitySnapshot{PermissionMode: PermissionAsk, PolicyVersion: PermissionPolicyVersion}
	for _, name := range []string{"database_logical_delete", "database_instance_delete"} {
		c := Capability{Name: name, Source: "builtin", Metadata: metadata}
		snapshot.Tools = append(snapshot.Tools, c)
		if direct, source := operationDecision(snapshot, Operation{Capability: c}); direct || source != "human-approval" {
			t.Fatalf("默认模式下 %s 必须获得操作审批", name)
		}
	}
	note := snapshot.ToolInventory().Notes["database"]
	for _, want := range []string{"删除 MySQL/MariaDB", "删除已停止的面板受管实例", "不提供任意 SQL"} {
		if !strings.Contains(note, want) {
			t.Fatalf("数据库边界未说明 %q：%s", want, note)
		}
	}
}

// 缺任务 ID 的核实对 database_provision 也要走通：未知操作按未受理核实后封存原请求。
func TestMissingTaskVerificationSealsUnacceptedDatabaseProvision(t *testing.T) {
	ctx := context.Background()
	s, _, _, _ := budgetSourceFixture(t)
	m := &Manager{store: s, ctx: ctx, deps: Deps{Now: func() time.Time { return runtimeStoreTestTime }}, wake: make(chan struct{}, 1)}
	old := createRuntimeTestRun(t, s, "db-orphan", runtimeStoreTestTime)
	op := Operation{ID: "db-orphan-op", RunID: old.ID, TaskID: old.TaskID, Status: "unknown", CallID: "db-call", DispatchID: "db-dispatch",
		ArgumentsJSON: `{"engine":"MySQL","version":"8.0","database":"shop","requestId":"` + strings.Repeat("a", 64) + `"}`,
		Capability:    Capability{Name: "database_provision", Source: "builtin", Metadata: tools.Metadata{Async: true, Version: "1"}},
		Task:          &tools.TaskReference{Domain: "database-provision", RequestID: strings.Repeat("a", 64)}}
	if err := s.write(ctx, "db-orphan-fixture", func(tx sessionstore.Tx) error {
		old.Status, old.EndReason, old.Error = StateInterrupted, "outcome-unknown", &Failure{Code: "outcome-unknown", Message: "原操作结果未知"}
		if err := saveRun(ctx, tx, &old); err != nil {
			return err
		}
		if err := saveOperation(ctx, tx, op); err != nil {
			return err
		}
		if err := saveBarrier(ctx, tx, ExecutionBarrier{ID: "db-barrier", RunID: old.ID, OperationID: op.ID, Status: "unknown"}); err != nil {
			return err
		}
		if err := saveCall(ctx, tx, Call{ID: op.CallID, RunID: old.ID, OperationID: op.ID, Tool: op.Capability.Name, Status: StateInterrupted}); err != nil {
			return err
		}
		return saveResourceLease(ctx, tx, ResourceLease{ID: op.ID, RunID: old.ID, OperationID: op.ID, State: "unknown"})
	}); err != nil {
		t.Fatal(err)
	}
	m.deps.VerifyTask = func(_ context.Context, v tools.TaskVerification) (tools.TaskReference, error) {
		if v.Task.Domain != "database-provision" || v.Tool != "database_provision" || v.ToolVersion != "1" {
			t.Fatalf("核实请求身份不符：%+v", v)
		}
		return tools.TaskReference{Domain: v.Task.Domain, ID: "sealed-db", RequestID: v.Task.RequestID, Target: "MySQL/8.0/shop", Digest: strings.Repeat("d", 64)}, nil
	}
	m.deps.InspectTask = func(context.Context, tools.TaskReference) (tools.TaskStatus, error) {
		return tools.TaskStatus{Outcome: tools.TaskFailed, ErrorCode: "database-provision-not-accepted", Error: "原提交未受理，未执行业务变更", Evidence: &tools.ExecutionEvidence{Execution: "not-started", Changes: "none"}}, nil
	}
	after, err := m.VerifyRecovery(ctx, old.ID)
	if err != nil {
		t.Fatal(err)
	}
	if after.Status != StateInterrupted {
		t.Fatalf("核实后的运行状态不符：%+v", after)
	}
}
