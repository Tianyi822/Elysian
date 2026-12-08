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
	registry := newMemoryDatabaseRegistry([]databaseRecord{{ID: "managed", ContainerID: testContainerID, Engine: engineMySQL, VersionTag: "8.4", Source: sourceManaged, VolumeName: stoppedManagedVolumeName}})
	facade := &AgentFacade{service: newDatabaseService(serviceDeps{registry: registry, docker: docker})}
	if err := facade.RemoveStoppedInstance(t.Context(), testContainerID, stoppedManagedVolumeName); err == nil || !containerGone || volumeGone {
		t.Fatalf("必须保留部分失败的实际结果：%v", err)
	}
	if rows, _ := registry.list(); len(rows) != 1 {
		t.Fatal("专属卷删除失败不得移除登记")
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
