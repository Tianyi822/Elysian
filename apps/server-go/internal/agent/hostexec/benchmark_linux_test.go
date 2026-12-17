package hostexec

import (
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"os"
	"os/exec"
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
	// 命令退出码不承担隔离状态协议，脚本退出 125 仍是可核验失败。
	raw, _ := json.Marshal(Request{Interpreter: "bash", Script: "if test -e /proc/self/fd/4; then exit 2; fi; exit 125"})
	plan, err := Prepare(ctx, raw)
	if err != nil {
		t.Fatal(err)
	}
	value, err := service.Execute(ctx, raw, Dispatch{Run: "native-test", ID: "exit-code", Plan: &plan,
		Human:   &Approval{User: "test", Session: "test", Epoch: "test", Digest: plan.Digest, ExpiresAt: time.Now().Add(time.Minute).Format(time.RFC3339Nano)},
		Consume: func() error { return nil },
	})
	if err == nil || errors.Is(err, ErrIsolation) || value == nil {
		t.Fatalf("脚本退出被误判为隔离失败：%+v %v", value, err)
	}
	if result := value.(map[string]any); result["status"] != "failed" || result["exitCode"] != 125 {
		t.Fatalf("脚本退出状态不完整：%+v", result)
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

// Exercise the actual service, including admission, the low-privilege launcher,
// live host queries, shared pipe cancellation and the per-run process registry.
func TestNativeReadOnlyQueries(t *testing.T) {
	if os.Getenv("ELYSIAN_TEST_NATIVE_HOST") != "1" {
		t.Skip("requires a provisioned Linux test host")
	}
	if _, err := os.Stat(marker); err != nil {
		t.Fatal(err)
	}
	ctx, cancel := context.WithTimeout(t.Context(), 90*time.Second)
	defer cancel()
	service, err := Open(ctx)
	if err != nil {
		t.Fatal(err)
	}
	defer service.Close(ctx)
	run := func(t *testing.T, command string, background bool) (map[string]any, error) {
		t.Helper()
		raw, _ := json.Marshal(Request{Command: command, Background: background})
		p, err := Prepare(ctx, raw)
		if err != nil || !p.ReadOnly {
			t.Fatal(command, err)
		}
		value, err := service.Execute(ctx, raw, Dispatch{Run: "queries", ID: "query", Plan: &p, Consume: func() error { return nil }})
		if value == nil {
			t.Fatal(command, err)
		}
		return value.(map[string]any), err
	}
	query := func(t *testing.T, command string, background bool) map[string]any {
		t.Helper()
		result, err := run(t, command, background)
		if err != nil {
			t.Fatal(command, err)
		}
		return result
	}
	for _, command := range []string{
		"uname -r", "hostname", "uptime -s", "whoami", "nproc", "pwd", "id -u", "groups", "arch", "date -u",
		"ls -lah /usr/bin | head -n 2", "stat /usr/bin", "du -sh /usr/bin", "cat /etc/os-release | grep -F NAME",
		"head /proc/meminfo", "tail /proc/stat", "wc -l /proc/stat", "grep -F cpu /proc/stat", "sha256sum /etc/os-release",
		"realpath /etc/os-release", "basename /usr/bin", "dirname /usr/bin", "free -h", "lscpu", "vmstat 1 2",
		"df -hT", "df -i /usr", "lsblk", "findmnt --target /", "ps | head -n 2", "pgrep -x nonexist123",
		"dpkg-query -W bash",
	} {
		t.Run(command, func(t *testing.T) {
			result := query(t, command, false)
			output := strings.TrimSpace(result["output"].(string))
			if result["status"] != "completed" || command == "whoami" && output != Account || command == "id -u" && output == "0" || command == "pgrep -x nonexist123" && result["exitCode"] != 1 {
				t.Errorf("%s: %v", command, result)
			}
		})
	}
	if _, err := os.Readlink("/etc/os-release"); err == nil {
		if result := query(t, "readlink /etc/os-release", false); result["status"] != "completed" {
			t.Error(result)
		}
	}
	for _, command := range []string{"ip -br addr", "ss -s", "iostat -x 1 2"} {
		t.Run(command, func(t *testing.T) {
			if _, err := exec.LookPath(strings.Fields(command)[0]); err != nil {
				t.Skip(err)
			}
			if result := query(t, command, false); result["status"] != "completed" {
				t.Error(result)
			}
		})
	}
	if _, err := os.Stat("/run/systemd/system"); err == nil {
		for _, command := range []string{"systemctl status systemd-journald.service", "systemctl is-active systemd-journald.service", "systemctl is-enabled systemd-journald.service", "systemctl list-units | grep -F running", "systemctl list-unit-files", "systemctl list-timers", "systemctl is-failed systemd-journald.service"} {
			if result := query(t, command, false); result["status"] != "completed" {
				t.Error(command, result)
			}
		}
	}
	for _, command := range []string{"cat " + inputRoot + "/missing-query-fixture | wc -c", "ls /usr/bin/missing-query-fixture | head"} {
		if result, err := run(t, command, false); err == nil || errors.Is(err, ErrIsolation) || result["status"] != "failed" || result["stderr"] == nil {
			t.Error(command, result, err)
		}
	}
	result := query(t, "vmstat 1 10 | wc -l", true)
	if result["status"] != "running" {
		t.Fatal(result)
	}
	processID := result["processId"].(string)
	stopped, err := service.Output(ctx, "queries", processID, true)
	if err != nil || stopped.(map[string]any)["status"] != "cancelled" {
		t.Fatal(stopped, err)
	}
}
