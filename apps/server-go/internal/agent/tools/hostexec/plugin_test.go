package hostexec

import (
	"context"
	"errors"
	"strings"
	"testing"

	domain "elysian/server/internal/agent/hostexec"
	"elysian/server/internal/agent/tools"
)

func TestManagedHostCatalog(t *testing.T) {
	ctx := context.Background()
	rt, err := tools.NewManagedRuntime(ctx, Plugin(&domain.Service{}, nil))
	if err != nil {
		t.Fatal(err)
	}
	defer rt.Close(ctx)
	if len(rt.Schemas()) != 3 {
		t.Fatal(rt.Schemas())
	}
	for _, schema := range rt.Schemas() {
		if strings.Contains(schema.Description, "/boot/grub") {
			t.Fatal("工具描述包含具体测试路径")
		}
		if schema.Name == "host_exec" && !strings.Contains(schema.Description, domain.QueryScope()) {
			t.Fatal("model catalog differs from executable query catalog")
		}
	}
	if _, err := rt.Execute(ctx, "host_exec", tools.Arguments{"command": "uname"}); err == nil {
		t.Fatal("unmanaged execution")
	}
}

func TestHostExecFailureClassification(t *testing.T) {
	script := &domain.Plan{Action: "script"}
	failed := hostExecFailure(script, errors.New("exit status 1"), true, false)
	var business *tools.BusinessError
	if !errors.As(failed, &business) || business.Code != "host-script-failed" || !business.NoBusinessEffect ||
		business.Evidence == nil || business.Evidence.Execution != "finished" || business.Evidence.Changes != "none" ||
		!strings.Contains(business.Message, "exit status 1") {
		t.Fatalf("脚本失败未归类为无变更业务错误：%+v", failed)
	}
	for _, original := range []error{context.Canceled, context.DeadlineExceeded, domain.ErrUnconfirmed, domain.ErrIsolation, errors.New("consume failed")} {
		consumeFailed := original.Error() == "consume failed"
		for _, plan := range []*domain.Plan{script, {ReadOnly: true}} {
			if got := hostExecFailure(plan, original, true, consumeFailed); !errors.Is(got, original) {
				t.Fatalf("保护错误被改写：%v => %v", original, got)
			}
		}
	}
	failed = hostExecFailure(&domain.Plan{ReadOnly: true}, errors.New("ls: exit status 2"), true, false)
	if !errors.As(failed, &business) || business.Code != "host-query-failed" || !business.NoBusinessEffect || business.Evidence.Execution != "finished" {
		t.Fatalf("只读失败未交回模型：%+v", failed)
	}
	preflight := hostExecFailure(&domain.Plan{Action: "replace"}, errors.New("人工确认已过期"), false, false)
	if !errors.As(preflight, &business) || business.Code != "host-exec-rejected" || !business.NoBusinessEffect ||
		business.Evidence == nil || business.Evidence.Execution != "not-started" || business.Evidence.Changes != "none" {
		t.Fatalf("派发前拒绝未归类为未开始：%+v", preflight)
	}
}
