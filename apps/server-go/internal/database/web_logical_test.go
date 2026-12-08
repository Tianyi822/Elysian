package database

import (
	"context"
	"encoding/json"
	"errors"
	"strings"
	"testing"
)

func TestWebLogicalRouteBindsInstanceAndRestoresTask(t *testing.T) {
	f := newProvisionFixture(t, reusableMySQL, reusableMySQLRows, mysqlImages("8.0"), ampleMemory())
	router := newRouter(routerDeps{available: true, service: f.facade.service, provisioning: f.facade})
	id := reusableMySQL[0].id
	path := "/" + id + "/logical-databases"
	body := []byte(`{"database":"shop","requestId":"` + provisionRequest + `"}`)
	res := doRequest(t, router, "POST", path, sameOriginHeaders(), body)
	var accepted webLogicalTask
	if res.Code != 202 || json.Unmarshal(res.Body.Bytes(), &accepted) != nil || accepted.InstanceID != id || accepted.Database != "shop" {
		t.Fatalf("建库任务未绑定原实例：%d %s", res.Code, res.Body.String())
	}
	done := waitProvision(t, f, accepted.ID)
	if done.State != ProvisionSucceeded || len(f.docker.createCalls) != 0 || len(f.admin.logicalPlan) != 1 {
		t.Fatalf("只能在已有实例内建一次库：%+v", done)
	}
	if repeat := doRequest(t, router, "POST", path, sameOriginHeaders(), body); repeat.Code != 202 || !strings.Contains(repeat.Body.String(), accepted.ID) {
		t.Fatalf("重试须回到原任务：%d %s", repeat.Code, repeat.Body.String())
	}
	if reused := doRequest(t, router, "POST", "/"+hexID("2")+"/logical-databases", sameOriginHeaders(), body); reused.Code != 409 {
		t.Fatalf("同请求不得换实例：%d", reused.Code)
	}
	duplicate := []byte(`{"database":"shop","requestId":"` + hexID("3") + `"}`)
	if rejected := doRequest(t, router, "POST", path, sameOriginHeaders(), duplicate); rejected.Code != 409 {
		t.Fatalf("同名逻辑库不得再次提交：%d %s", rejected.Code, rejected.Body.String())
	}
	other := doRequest(t, router, "GET", "/"+hexID("2")+"/logical-database-tasks", sameOriginHeaders(), nil)
	if other.Code != 200 || strings.TrimSpace(other.Body.String()) != "[]" {
		t.Fatalf("任务不得混入其他实例：%d %s", other.Code, other.Body.String())
	}
	f.facade.operationMu.Lock()
	f.facade.operations = nil // simulate a reload from disk
	f.facade.operationMu.Unlock()
	listed := doRequest(t, router, "GET", "/"+id+"/logical-database-tasks?requestId="+provisionRequest, sameOriginHeaders(), nil)
	var tasks []webLogicalTask
	if listed.Code != 200 || json.Unmarshal(listed.Body.Bytes(), &tasks) != nil || len(tasks) != 1 || tasks[0].State != ProvisionSucceeded {
		t.Fatalf("刷新后须读到任务终态：%d %s", listed.Code, listed.Body.String())
	}
}

func TestWebLogicalReconcileUsesEvidenceWithoutRedispatch(t *testing.T) {
	f := newProvisionFixture(t, reusableMySQL, reusableMySQLRows, mysqlImages("8.0"), ampleMemory())
	id := reusableMySQL[0].id
	f.admin.logicalFn = func(ctx context.Context, _ adminTarget, _ logicalPlan) error {
		if err := recordProvisionWrite(ctx, provisionWrite{Stage: "create-logical", InstanceID: id, Finished: true}); err != nil {
			return err
		}
		return errors.New("receipt unavailable")
	}
	task, err := f.facade.submitWebLogical(t.Context(), webLogicalInput{InstanceID: id, Database: "shop", RequestID: provisionRequest})
	if err != nil {
		t.Fatal(err)
	}
	if result := waitProvision(t, f, task.ID); result.State != ProvisionUnknown {
		t.Fatalf("原任务须保留待核实状态：%+v", result)
	}
	f.facade.operationWG.Wait()
	if release, err := f.facade.BeginContainerMutation(t.Context(), id, ""); err == nil {
		release()
		t.Fatal("未知任务期间必须保护容器")
	}
	f.admin.inspectFn = func(context.Context, adminTarget, logicalPlan) (logicalExistence, error) {
		return logicalExistence{Database: true, User: true, PasswordMatches: true, PermissionsMatch: true}, nil
	}
	router := newRouter(routerDeps{available: true, service: f.facade.service, provisioning: f.facade})
	res := doRequest(t, router, "POST", "/"+id+"/logical-database-tasks/"+task.ID+"/reconcile", sameOriginHeaders(), nil)
	if res.Code != 200 || !strings.Contains(res.Body.String(), `"state":"succeeded"`) {
		t.Fatalf("可信证据应核实同一任务：%d %s", res.Code, res.Body.String())
	}
	if len(f.admin.logicalPlan) != 1 {
		t.Fatal("核实不得重投建库")
	}
}
