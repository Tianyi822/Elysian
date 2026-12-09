package security

import (
	"context"
	"errors"
	"strings"
	"testing"
	"time"

	"elysian/server/internal/agent/tools"
)

type fakeFacade struct {
	available bool
	call      func(context.Context, string) (any, error)
}

func (f *fakeFacade) Available() bool { return f.available }
func (f *fakeFacade) Snapshot(ctx context.Context) (any, error) {
	return f.call(ctx, "snapshot")
}
func (f *fakeFacade) Users(ctx context.Context) (any, error) {
	return f.call(ctx, "users")
}
func (f *fakeFacade) LoginRecords(ctx context.Context) (any, error) {
	return f.call(ctx, "login-records")
}

func TestSecurityRejectsUnavailableFacade(t *testing.T) {
	for _, service := range []facade{nil, (*fakeFacade)(nil), &fakeFacade{}} {
		runtime, err := tools.NewRuntime(context.Background(), Plugin(Deps{Facade: service}, Config{}))
		if err == nil || !strings.Contains(err.Error(), "安全能力缺少共享域服务") || runtime != nil {
			t.Errorf("unavailable facade produced runtime %v, error %v", runtime, err)
		}
	}
}

func newSecurityRuntime(t *testing.T, call func(context.Context, string) (any, error)) *tools.Runtime {
	t.Helper()
	runtime, err := tools.NewRuntime(context.Background(), Plugin(Deps{Facade: &fakeFacade{available: true, call: call}}, Config{}))
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() {
		ctx, cancel := context.WithTimeout(context.Background(), time.Second)
		defer cancel()
		if err := runtime.Close(ctx); err != nil {
			t.Error(err)
		}
	})
	return runtime
}

func TestSecurityRegistersAndRoutesReadOnlyTools(t *testing.T) {
	runtime := newSecurityRuntime(t, func(_ context.Context, method string) (any, error) {
		return method, nil
	})
	want := map[string]string{"security_snapshot": "snapshot", "security_users": "users", "security_login_records": "login-records"}
	for _, schema := range runtime.Schemas() {
		action, ok := want[schema.Name]
		if !ok {
			t.Errorf("unexpected security tool %s", schema.Name)
			continue
		}
		delete(want, schema.Name)
		meta := schema.Metadata
		if meta.Domain != "security" || meta.Action != action || meta.Exposure != "agent" || !meta.Default || !meta.ReadOnly || meta.Effect != "read" || meta.Version != "1" {
			t.Errorf("%s metadata: %+v", schema.Name, meta)
		}
		value, err := runtime.Execute(context.Background(), schema.Name, nil)
		if err != nil || value != action {
			t.Errorf("%s routed to %v (%v), want %s", schema.Name, value, err, action)
		}
	}
	if len(want) != 0 {
		t.Errorf("missing tools: %v", want)
	}
}

func TestSecurityPassesInvocationLifetimeToFacade(t *testing.T) {
	started := make(chan struct{})
	runtime := newSecurityRuntime(t, func(ctx context.Context, _ string) (any, error) {
		close(started)
		<-ctx.Done()
		return nil, ctx.Err()
	})
	ctx, cancel := context.WithCancel(context.Background())
	defer cancel()
	done := make(chan error, 1)
	go func() {
		_, err := runtime.Execute(ctx, "security_snapshot", nil)
		done <- err
	}()
	select {
	case <-started:
	case <-time.After(time.Second):
		t.Fatal("security handler did not reach the facade")
	}
	cancel()
	select {
	case err := <-done:
		if !errors.Is(err, context.Canceled) {
			t.Errorf("facade returned %v after cancellation", err)
		}
	case <-time.After(time.Second):
		t.Fatal("invocation cancellation did not reach the facade")
	}
}
