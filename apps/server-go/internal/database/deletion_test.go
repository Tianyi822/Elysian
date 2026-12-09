package database

import (
	"path/filepath"
	"strings"
	"testing"

	"elysian/server/internal/shared"
)

func TestReconcileInstanceDeleteRequiresEngineReadback(t *testing.T) {
	ctx := t.Context()
	id := strings.Repeat("a", 64)
	input := DeleteInput{ID: id, InstanceName: "db-test", RequestID: strings.Repeat("b", 64)}
	target, digest, err := input.Identity()
	if err != nil {
		t.Fatal(err)
	}
	volume := "elysian-db-1a1a1a1a-1111-4111-8111-111111111111"
	registry := newMemoryDatabaseRegistry([]databaseRecord{{ID: "test", Source: sourceManaged, ContainerID: id, ContainerName: input.InstanceName, VolumeName: volume}})
	docker := &fakeDocker{verifyRemovedErr: shared.Conflict("专属卷仍存在")}
	f := &AgentFacade{operationRoot: filepath.Join(t.TempDir(), "tasks"), service: newDatabaseService(serviceDeps{registry: registry, docker: docker})}
	task := ProvisionTask{ID: provisionID(input.RequestID), RequestID: input.RequestID, Target: target, Digest: digest,
		InstanceID: id, InstanceName: input.InstanceName, State: ProvisionUnknown, Deletion: &databaseDeletion{Volume: volume},
		Writes: []provisionWrite{{Stage: "rollback-remove-volume", InstanceID: id, Volume: volume}}}
	f.operationMu.Lock()
	err = f.loadProvisions()
	if err == nil {
		err = f.publishProvisionLocked(task.ID, task)
	}
	f.operationMu.Unlock()
	if err != nil {
		t.Fatal(err)
	}
	resolution := ProvisionResolution{ID: "review", TaskID: task.ID, RequestID: task.RequestID, Target: task.Target, Digest: task.Digest,
		Decision: "confirmed-completed", Evidence: "核对容器与卷"}
	if err := f.ReconcileProvision(ctx, resolution); err == nil {
		t.Fatal("即使原请求曾发出，仍须回读确认容器和专属卷")
	}
	if release, err := f.BeginContainerMutation(ctx, id, input.InstanceName); err == nil {
		release()
		t.Fatal("删除结果未确认期间必须保留写入屏障")
	}
	docker.verifyRemovedErr = nil
	if err := f.ReconcileProvision(ctx, resolution); err != nil {
		t.Fatal(err)
	}
	rows, err := registry.list()
	if err != nil || len(rows) != 0 || len(docker.removeCalls) != 0 {
		t.Fatal("核实须清理登记，且不能再次删除 Docker 资源")
	}
	checked, err := f.InspectProvision(ctx, task.ID)
	if err != nil || checked.State != ProvisionUnknown || checked.Resolution == nil {
		t.Fatalf("核实须附加到原任务回执：%+v %v", checked, err)
	}
}

func TestLogicalDeleteRejectsChangedRegistrationAndSystemSchema(t *testing.T) {
	id := strings.Repeat("a", 64)
	logical := logicalDatabaseRecord{ID: newUUID(), Name: "shop", Kind: logicalKindDatabase,
		State: logicalStateActive, Users: []logicalUser{{Username: "shop_user", Host: "%", Password: "fixture"}}}
	row := databaseRecord{ID: "test", Source: sourceAdopted, ContainerID: id, ContainerName: "db-test",
		Engine: engineMySQL, State: stateActive, Admin: databaseSecret{Username: "root", Password: "fixture"},
		Logical: []logicalDatabaseRecord{logical}}
	s := newDatabaseService(serviceDeps{registry: newMemoryDatabaseRegistry([]databaseRecord{row})})
	input := DeleteInput{ID: id, InstanceName: row.ContainerName, RequestID: strings.Repeat("b", 64)}
	if _, err := s.prepareDelete(input); err == nil {
		t.Fatal("接管数据库不允许整实例删除")
	}
	input.LogicalID, input.Database = logical.ID, "replaced"
	if _, err := s.prepareDelete(input); err == nil {
		t.Fatal("逻辑库名称与登记身份不匹配时不得受理")
	}
	input.Database = "information_schema"
	if _, _, err := input.Identity(); err == nil {
		t.Fatal("系统库不得成为删除目标")
	}
	input.Database = logical.Name
	if _, err := s.prepareDelete(input); err != nil {
		t.Fatalf("接管实例中由面板登记的业务库应能按精确身份删除：%v", err)
	}
}
