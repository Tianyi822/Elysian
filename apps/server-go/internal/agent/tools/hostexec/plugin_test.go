package hostexec

import (
	"context"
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
		if schema.Name == "host_exec" && !strings.Contains(schema.Description, domain.QueryScope()) {
			t.Fatal("model catalog differs from executable query catalog")
		}
	}
	if _, err := rt.Execute(ctx, "host_exec", tools.Arguments{"command": "uname"}); err == nil {
		t.Fatal("unmanaged execution")
	}
}
