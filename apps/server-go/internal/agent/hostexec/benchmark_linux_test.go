package hostexec

import (
	"context"
	"encoding/json"
	"fmt"
	"os"
	"slices"
	"strings"
	"testing"
	"time"
)

func TestMain(m *testing.M) {
	if os.Args[0] == "/usr/sbin/useradd" && os.Getenv("ELY_TEST_ACCOUNT") == "1" {
		os.Exit(simulateUseradd(os.Args[1:]))
	}
	if len(os.Args) > 1 && os.Args[1] == Child {
		if err := Enter(os.Args[2:]); err != nil {
			println(err.Error())
			os.Exit(1)
		}
		return
	}
	os.Exit(m.Run())
}

// Run only in a provisioned, isolated Linux test host. Measure from submission
// to the reaped command, including sandbox construction and cgroup teardown.
func BenchmarkHostExec(b *testing.B) {
	if os.Getenv("ELYSIAN_TEST_NATIVE_HOST") != "1" {
		b.Skip("requires an explicitly provisioned Linux test host")
	}
	if _, err := os.Stat(marker); err != nil {
		b.Fatal("missing provisioned identity", err)
	}
	ctx := context.Background()
	service, err := Open(ctx)
	if err != nil {
		b.Fatal(err)
	}
	defer service.Close(ctx)
	raw := []byte(`{"command":"uname -r"}`)
	plan, err := Prepare(ctx, raw)
	if err != nil {
		b.Fatal(err)
	}
	var elapsed []time.Duration
	for b.Loop() {
		start := time.Now()
		if _, err := service.Execute(ctx, raw, Dispatch{Run: "bench", ID: "query", Plan: &plan, Consume: func() error { return nil }}); err != nil {
			b.Fatal(err)
		}
		elapsed = append(elapsed, time.Since(start))
	}
	slices.Sort(elapsed)
	for _, q := range []struct {
		name string
		p    int
	}{{"p50-ms", 50}, {"p95-ms", 95}} {
		b.ReportMetric(float64(elapsed[(len(elapsed)*q.p-1)/100])/float64(time.Millisecond), q.name)
	}
}

func TestNativeHostLifecycle(t *testing.T) {
	if os.Getenv("ELYSIAN_TEST_NATIVE_HOST") != "1" {
		t.Skip("requires a provisioned Linux test host")
	}
	if _, err := os.Stat(marker); err != nil {
		t.Fatal(err)
	}
	ctx, cancel := context.WithTimeout(t.Context(), 30*time.Second)
	defer cancel()
	service, err := Open(ctx)
	if err != nil {
		t.Fatal(err)
	}
	defer service.Close(ctx)
	run := func(r Request) map[string]any {
		t.Helper()
		raw, _ := json.Marshal(r)
		plan, err := Prepare(ctx, raw)
		if err != nil {
			t.Fatal(err)
		}
		d := Dispatch{Run: "native-test", ID: "process", Plan: &plan, Consume: func() error { return nil }}
		if !plan.ReadOnly {
			d.Human = &Approval{User: "test", Session: "test", Epoch: "test", Digest: plan.Digest, ExpiresAt: time.Now().Add(time.Minute).Format(time.RFC3339Nano)}
		}
		value, err := service.Execute(ctx, raw, d)
		if err != nil {
			t.Fatalf("%+v: %v", r, err)
		}
		return value.(map[string]any)
	}
	for _, command := range []string{"whoami", "uname -r", "cat /proc/meminfo", "free -h", "df -h", "ps", "ss -lntu", "systemctl status systemd-journald.service"} {
		out := run(Request{Command: command})
		text := strings.TrimSpace(out["output"].(string))
		if text == "" || command == "whoami" && text != Account {
			t.Fatalf("%s: %q", command, text)
		}
	}
	out := run(Request{Interpreter: "bash", Script: "echo $EUID; (while true; do :; done) & wait", Background: true})
	id := out["processId"].(string)
	for {
		result, err := service.Output(ctx, "native-test", id, false)
		if err != nil {
			t.Fatal(err)
		}
		state := result.(map[string]any)
		if strings.Contains(state["output"].(string), fmt.Sprintf("%d\n", service.cred.Uid)) {
			break
		}
		if ctx.Err() != nil || state["status"] != "running" {
			t.Fatal(state)
		}
		time.Sleep(10 * time.Millisecond)
	}
	stopped, err := service.Output(ctx, "native-test", id, true)
	if err != nil || stopped.(map[string]any)["status"] != "cancelled" {
		t.Fatal(stopped, err)
	}
	service.StopRun("native-test")
}
