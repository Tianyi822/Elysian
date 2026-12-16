package database

import (
	"context"
	"encoding/json"
	"errors"
	"net/http"
	"testing"

	"elysian/server/internal/contract"
	"elysian/server/internal/seam"
	"elysian/server/internal/shared"
)

func TestWebDatabaseRemovalRejectsRunningAndRestartedContainers(t *testing.T) {
	for _, running := range []bool{true, false} {
		transport := stoppedRemoveTransport(t, map[string]any{"elysian.database": "true"})
		next := transport.responder
		transport.responder = func(req seam.EngineRequest) seam.EngineResponse {
			if running && req.Path == "/containers/"+testContainerID+"/json" {
				inspect := baseInspectBody()
				inspect["State"] = map[string]any{"Running": true, "Status": "running"}
				raw, _ := json.Marshal(inspect)
				return seam.EngineResponse{Status: 200, Body: raw}
			}
			if req.Method == "DELETE" && req.Path == "/containers/"+testContainerID {
				if req.Query.Has("force") {
					t.Fatal("Web 删除不得使用 force")
				}
				return seam.EngineResponse{Status: 409}
			}
			return next(req)
		}
		docker := newDockerAPI(transport, func(context.Context) ([]contract.ContainerImage, error) { return testImageList(), nil })
		err := docker.removeManagedStopped(t.Context(), testContainerID, stoppedManagedVolumeName, engineMySQL, "8.4")
		var invalid *shared.InvalidRequestError
		if !errors.As(err, &invalid) || invalid.Status != 409 {
			t.Fatalf("运行中或竞争启动须返回冲突：%v", err)
		}
		for _, call := range transport.calls {
			if call.Method == "POST" || call.Method == "DELETE" && (running || call.Path == "/volumes/"+stoppedManagedVolumeName) {
				t.Fatalf("不得主动停止容器或删除专属卷：%v", callPaths(transport.calls))
			}
		}
	}
}

func TestWebDatabaseRemovalPreservesRegistrationUntilOrphanCleanup(t *testing.T) {
	transport := stoppedRemoveTransport(t, map[string]any{"elysian.database": "true"})
	next := transport.responder
	containerGone, volumeGone := false, false
	volumeBusy := true
	transport.responder = func(req seam.EngineRequest) seam.EngineResponse {
		switch req.Path {
		case "/containers/" + testContainerID + "/json":
			if containerGone {
				return seam.EngineResponse{Status: http.StatusNotFound}
			}
		case "/containers/" + testContainerID:
			if req.Method == "DELETE" {
				containerGone = true
			}
		case "/volumes/" + stoppedManagedVolumeName:
			if volumeGone {
				return seam.EngineResponse{Status: http.StatusNotFound}
			}
			if req.Method == "DELETE" {
				if volumeBusy {
					return seam.EngineResponse{Status: http.StatusConflict}
				}
				volumeGone = true
			}
		}
		return next(req)
	}
	docker := newDockerAPI(transport, func(context.Context) ([]contract.ContainerImage, error) { return testImageList(), nil })
	registry := newMemoryDatabaseRegistry([]databaseRecord{{ID: "managed", ContainerName: "db-test", ContainerID: testContainerID, Engine: engineMySQL, VersionTag: "8.4", Source: sourceManaged, VolumeName: stoppedManagedVolumeName}})
	facade := &AgentFacade{operationRoot: t.TempDir() + "/tasks", service: newDatabaseService(serviceDeps{registry: registry, docker: docker})}
	if err := facade.RemoveStoppedInstance(t.Context(), testContainerID, stoppedManagedVolumeName); err == nil || !containerGone || volumeGone {
		t.Fatalf("必须保留部分失败的实际结果：%v", err)
	}
	if rows, _ := registry.list(); len(rows) != 1 {
		t.Fatal("专属卷删除失败不得移除登记")
	}
	facade.operationWG.Wait()
	if len(facade.operations) != 1 {
		t.Fatal("删除没有进入共享账本")
	}
	for _, task := range facade.operations {
		if task.State != ProvisionUnknown || !task.IsDeletion() {
			t.Fatalf("删除结果 %+v", task)
		}
		if err := facade.RemoveStoppedInstance(t.Context(), testContainerID, stoppedManagedVolumeName); err == nil {
			t.Fatal("未知结果期间不得重新删除")
		}
		router := newRouter(routerDeps{available: true, service: facade.service, provisioning: facade})
		path := "/" + testContainerID + "/logical-database-tasks"
		list := doRequest(t, router, "GET", path, sameOriginHeaders(), nil)
		var rows []webLogicalTask
		if list.Code != 200 || json.Unmarshal(list.Body.Bytes(), &rows) != nil || len(rows) != 1 || rows[0].Action != "delete-instance" || rows[0].ID != task.ID {
			t.Fatalf("缺少待核实的 Web 删除任务 %s", list.Body)
		}
		checked := doRequest(t, router, "POST", path+"/"+task.ID+"/reconcile", sameOriginHeaders(), nil)
		if checked.Code != 200 || volumeGone || facade.operations[task.ID].Resolution == nil {
			t.Fatalf("删除核实 %d %s", checked.Code, checked.Body)
		}
	}
	volumeBusy = false
	if err := facade.RemoveStoppedInstance(t.Context(), testContainerID, stoppedManagedVolumeName); err != nil {
		t.Fatalf("应能清理原专属卷：%v", err)
	}
	if rows, _ := registry.list(); !volumeGone || len(rows) != 0 {
		t.Fatal("确认容器与卷均已消失后应清理登记")
	}
}

func TestWebDatabaseRemovalRequiresReleaseAdoption(t *testing.T) {
	registry := newMemoryDatabaseRegistry([]databaseRecord{{ID: "adopted", ContainerID: testContainerID, Source: sourceAdopted}})
	facade := &AgentFacade{service: newDatabaseService(serviceDeps{registry: registry})}
	if err := facade.CheckGenericRemoval(t.Context(), testContainerID); err == nil {
		t.Fatal("普通 Docker 删除须保护接管实例")
	}
	if err := facade.RemoveStoppedInstance(t.Context(), testContainerID, stoppedManagedVolumeName); err == nil {
		t.Fatal("专属数据清理不得受理接管实例")
	}
	if err := registry.remove("adopted"); err != nil {
		t.Fatal(err)
	}
	if err := facade.CheckGenericRemoval(t.Context(), testContainerID); err != nil {
		t.Fatal(err)
	}
}
