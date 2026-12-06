package database

import (
	"context"
	"encoding/json"
	"errors"
	"strings"
	"testing"

	"elysian/server/internal/contract"
	"elysian/server/internal/shared"
)

const instanceTestVolume = "elysian-db-11111111-1111-4111-8111-111111111111"

func testInstanceCreateInput() InstanceCreateInput {
	return InstanceCreateInput{Engine: engineMySQL, Version: "8.0", InstanceName: "new-mysql",
		ResourceTier: "small", NetworkScope: scopeContainerNet, RequestID: provisionRequest}
}

func createdInstanceBody(id string, input InstanceCreateInput) map[string]any {
	body := containerBody(id, "mysql:"+input.Version, true, map[string]string{
		"elysian.managed": "true", "elysian.database": "true", "elysian.database.engine": input.Engine,
		"elysian.database.version": input.Version, "elysian.database.volume": instanceTestVolume,
	}, []string{networkDBSharedName}, nil, testVolumeMount(instanceTestVolume))
	body["Name"] = "/" + input.InstanceName
	return body
}

func TestInstanceCreateLeavesLogicalDatabasesForSeparateProvision(t *testing.T) {
	ctx := t.Context()
	fixture := newProvisionFixture(t, reusableMySQL, reusableMySQLRows, mysqlImages("8.0"), ampleMemory())
	input := testInstanceCreateInput()
	id := hexID("7")
	fixture.docker.createResult = createResult{containerID: id, volumeName: instanceTestVolume, started: true}
	fixture.docker.inspectFn = func(context.Context, string) (map[string]any, error) {
		return createdInstanceBody(id, input), nil
	}
	opener := &fakePortOpener{}
	fixture.facade.service.deps.portOpener = opener
	task, err := fixture.facade.SubmitInstanceCreate(ctx, input)
	if err != nil {
		t.Fatal(err)
	}
	done := waitProvision(t, fixture, task.ID)
	var receipt instanceCreateReceipt
	if done.State != ProvisionSucceeded || json.Unmarshal(done.Result, &receipt) != nil ||
		!receipt.Instance.Reusable || receipt.Instance.ID != id || len(receipt.Instance.Databases) != 0 ||
		len(fixture.docker.createCalls) != 1 || fixture.admin.readyCalls != 1 || len(fixture.admin.logicalPlan) != 0 || opener.called() != 0 {
		t.Fatalf("应新建且核实一个实例，不建库或开放端口：%+v %s", done, done.Result)
	}
	admin, err := fixture.facade.service.Reveal(ctx, id)
	if err != nil || admin.Username != "root" || admin.Password == "" || strings.Contains(string(done.Result), admin.Password) {
		t.Fatal("管理员凭据须可从数据库页读取且不进入回执")
	}
	repeat, err := fixture.facade.SubmitInstanceCreate(ctx, input)
	if err != nil || repeat.ID != task.ID || len(fixture.docker.createCalls) != 1 {
		t.Fatalf("精确重试必须返回同一任务：%+v %v", repeat, err)
	}
	if _, err := fixture.facade.SubmitProvision(ctx, provisionInput("app_db")); err == nil {
		t.Fatal("实例创建和建库不得复用同一请求号")
	}

	fixture.facade.service.deps.listContainers = func(context.Context) ([]contract.Container, error) {
		return []contract.Container{{ID: id, Name: input.InstanceName, ImageRef: "mysql:8.0"}}, nil
	}
	logical := provisionInput("app_db")
	logical.RequestID, logical.Instance = hexID("2"), id
	deployment, err := fixture.facade.SubmitProvision(ctx, logical)
	if err != nil {
		t.Fatal(err)
	}
	done = waitProvision(t, fixture, deployment.ID)
	if done.State != ProvisionSucceeded || len(fixture.docker.createCalls) != 1 ||
		len(fixture.admin.logicalPlan) != 1 || fixture.admin.logicalPlan[0].username != "app_db_user" {
		t.Fatalf("明确建库时应复用新实例：%+v", done)
	}
}

func TestInstanceCreateRejectsBeforeWriting(t *testing.T) {
	for _, scenario := range []string{"镜像", "容量", "同名", "端口", "权限"} {
		t.Run(scenario, func(t *testing.T) {
			fixture := newProvisionFixture(t, nil, nil, mysqlImages("8.0"), ampleMemory())
			input := testInstanceCreateInput()
			switch scenario {
			case "镜像":
				input.Version = "8.4"
			case "容量":
				fixture.facade.service.deps.hostCapacity = fakeHostCapacity{memory: shared.HostMemory{TotalBytes: 4 << 30, AvailableBytes: 400 << 20}}
			case "同名":
				fixture.facade.service.deps.listContainers = func(context.Context) ([]contract.Container, error) {
					return []contract.Container{{ID: hexID("7"), Name: input.InstanceName, ImageRef: "nginx:1.28"}}, nil
				}
			case "端口":
				input.NetworkScope, input.HostPort = scopeAnyHost, 33060
				fixture.docker.portFreeErr = shared.InvalidRequest("宿主端口已被占用")
			case "权限":
				fixture.facade.authorize = func(context.Context) error { return errors.New("没有审批权限") }
			}
			_, err := fixture.facade.SubmitInstanceCreate(t.Context(), input)
			var rejected *AgentProvisionError
			if err == nil || scenario != "权限" && (!errors.As(err, &rejected) || !rejected.NotDispatched) || len(fixture.docker.createCalls) != 0 {
				t.Fatalf("必须在写入前拒绝：%v", err)
			}
			assertNoProvisionTask(t, fixture)
		})
	}
}

func TestProvisionWithExplicitNewInstanceCreatesBothResources(t *testing.T) {
	fixture := newProvisionFixture(t, reusableMySQL, reusableMySQLRows, mysqlImages("8.0"), ampleMemory())
	id := hexID("7")
	fixture.docker.createResult = createResult{containerID: id, volumeName: instanceTestVolume, started: true}
	input := provisionInput("app_db")
	input.NewInstance, input.ResourceTier, input.NetworkScope = true, "small", scopeContainerNet
	task, err := fixture.facade.SubmitProvision(t.Context(), input)
	if err != nil {
		t.Fatal(err)
	}
	done := waitProvision(t, fixture, task.ID)
	if done.State != ProvisionSucceeded || len(fixture.docker.createCalls) != 1 ||
		len(fixture.admin.logicalPlan) != 1 || fixture.admin.targets[0].containerID != id {
		t.Fatalf("显式要求新实例加库时应在新实例上建库：%+v", done)
	}
}

func TestInstanceCreateSealsMissingTaskByOriginalIdentity(t *testing.T) {
	fixture := newProvisionFixture(t, nil, nil, mysqlImages("8.0"), ampleMemory())
	input := testInstanceCreateInput()
	sealed, err := fixture.facade.SealUnacceptedInstanceCreate(t.Context(), input)
	if err != nil || sealed.Effect != ProvisionEffectNotDispatched || !sealed.IsInstanceCreate() {
		t.Fatalf("应封存未受理请求：%+v %v", sealed, err)
	}
	task, err := fixture.facade.SubmitInstanceCreate(t.Context(), input)
	if err != nil || task.ID != sealed.ID || len(fixture.docker.createCalls) != 0 {
		t.Fatalf("迟到的提交应复用封存回执：%+v %v", task, err)
	}
	input.InstanceName = "different"
	if _, err := fixture.facade.SubmitInstanceCreate(t.Context(), input); err == nil {
		t.Fatal("同一请求号不得改目标")
	}
}

func TestInstanceCreateReconcilesAfterRestart(t *testing.T) {
	ctx := t.Context()
	input := testInstanceCreateInput()
	id := hexID("7")
	row := registeredRow("instance", input.Engine, input.Version, id)
	row.ContainerName, row.VolumeName, row.State = input.InstanceName, instanceTestVolume, stateNeedsAttention
	fixture := newProvisionFixture(t, nil, []databaseRecord{row}, mysqlImages("8.0"), ampleMemory())
	target, digest, err := input.Identity()
	if err != nil {
		t.Fatal(err)
	}
	task := ProvisionTask{ID: provisionID(input.RequestID), RequestID: input.RequestID, Target: target, Digest: digest,
		InstanceID: id, InstanceName: input.InstanceName, State: ProvisionRunning, Stage: "waiting-ready",
		Writes: []provisionWrite{{Stage: "start-container", InstanceID: id, Volume: row.VolumeName, Finished: true}}}
	if err := fixture.facade.loadProvisions(); err != nil {
		t.Fatal(err)
	}
	if err := fixture.facade.publishProvisionLocked(task.ID, task); err != nil {
		t.Fatal(err)
	}
	reopened := &AgentFacade{service: fixture.facade.service, operationRoot: fixture.facade.operationRoot}
	if _, err := reopened.BeginContainerMutation(ctx, id, input.InstanceName); err == nil {
		t.Fatal("重启后未知任务应继续保护实例")
	}
	decision := ProvisionResolution{ID: "barrier", TaskID: task.ID, RequestID: input.RequestID,
		Target: target, Digest: digest, Decision: "confirmed-completed", Evidence: "容器和引擎已核实"}
	fixture.docker.inspectFn = func(context.Context, string) (map[string]any, error) {
		return createdInstanceBody(hexID("8"), input), nil
	}
	if err := reopened.ReconcileProvision(ctx, decision); err == nil {
		t.Fatal("不得将另一个实例核实为成功")
	}
	fixture.docker.inspectFn = func(context.Context, string) (map[string]any, error) {
		return createdInstanceBody(id, input), nil
	}
	if err := reopened.ReconcileProvision(ctx, decision); err != nil {
		t.Fatal(err)
	}
	after, err := reopened.InspectProvision(ctx, task.ID)
	rows, _ := fixture.registry.list()
	if err != nil || after.State != ProvisionUnknown || after.Resolution == nil || provisionBlocks(after) ||
		rows[0].State != stateActive || fixture.admin.verifyCalls != 1 || len(fixture.admin.logicalPlan) != 0 {
		t.Fatalf("核实应解除保护并保留原回执，只激活实例登记：%+v %v", after, err)
	}
}

func TestInstanceCreateReportsVerifiedRollbackAndPreservesUnknown(t *testing.T) {
	for _, confirmed := range []bool{true, false} {
		fixture := newProvisionFixture(t, nil, nil, mysqlImages("8.0"), ampleMemory())
		fixture.docker.createResult = createResult{containerID: hexID("7"), volumeName: instanceTestVolume}
		if !confirmed {
			fixture.docker.verifyRemovedErr = errors.New("仍有持久卷")
		}
		task, err := fixture.facade.SubmitInstanceCreate(t.Context(), testInstanceCreateInput())
		if err != nil {
			t.Fatal(err)
		}
		done := waitProvision(t, fixture, task.ID)
		if confirmed && (done.State != ProvisionFailed || done.Effect != ProvisionEffectNoChange) ||
			!confirmed && (done.State != ProvisionUnknown || !provisionBlocks(done)) ||
			len(fixture.admin.logicalPlan) != 0 {
			t.Fatalf("confirmed=%v: %+v", confirmed, done)
		}
	}
}

func TestInstanceCreateOpensOnlyApprovedAnyHostPortAfterReadiness(t *testing.T) {
	fixture := newProvisionFixture(t, nil, nil, mysqlImages("8.0"), ampleMemory())
	input := testInstanceCreateInput()
	input.NetworkScope, input.HostPort = scopeAnyHost, 33060
	id := hexID("7")
	fixture.docker.createResult = createResult{containerID: id, volumeName: instanceTestVolume, started: true}
	fixture.docker.inspectFn = func(context.Context, string) (map[string]any, error) {
		body := createdInstanceBody(id, input)
		obj(field(body, "NetworkSettings"))["Ports"] = enginePortBindings("0.0.0.0", "33060")
		return body, nil
	}
	opener := &fakePortOpener{}
	fixture.facade.service.deps.portOpener = opener
	fixture.admin.readyFn = func(context.Context, adminTarget) error {
		if opener.called() != 0 {
			t.Error("引擎就绪前不得联动防火墙")
		}
		return nil
	}
	task, err := fixture.facade.SubmitInstanceCreate(t.Context(), input)
	if err != nil {
		t.Fatal(err)
	}
	done := waitProvision(t, fixture, task.ID)
	var receipt instanceCreateReceipt
	if done.State != ProvisionSucceeded || json.Unmarshal(done.Result, &receipt) != nil ||
		receipt.FirewallPort == nil || receipt.FirewallPort.State != contract.FirewallPortSyncOpened ||
		receipt.FirewallPort.Port != input.HostPort || opener.called() != 1 {
		t.Fatalf("需回执确认请求中的宿主端口：%+v %s", done, done.Result)
	}
}
