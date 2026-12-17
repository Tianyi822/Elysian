package hostexec

import (
	"context"
	"errors"
	"os"
	"os/exec"
	"runtime"
	"slices"
	"strings"
	"syscall"
	"testing"
	"time"

	"golang.org/x/sys/unix"
)

// Exercise the real low-privilege launcher rules on kernels without a delegated
// cgroup. Full namespace creation is covered by TestNativeHostLifecycle.
func TestQueryChild(t *testing.T) {
	if os.Getenv("ELY_TEST_QUERY") != "1" {
		return
	}
	runtime.LockOSThread()
	argv := os.Args[slices.Index(os.Args, "--")+1:]
	if err := unix.Prctl(unix.PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0); err != nil {
		t.Fatal(err)
	}
	if err := restrictFiles(argv, ""); err != nil {
		println(err.Error())
		if errors.Is(err, errQueryTarget) {
			os.Exit(1)
		}
		os.Exit(125)
	}
	if err := restrictCalls(); err != nil {
		t.Fatal(err)
	}
	if err := unix.Exec(argv[0], argv, environment); err != nil {
		t.Fatal(err)
	}
}

func TestQuerySandbox(t *testing.T) {
	abi, _, errno := unix.Syscall(unix.SYS_LANDLOCK_CREATE_RULESET, 0, 0, unix.LANDLOCK_CREATE_RULESET_VERSION)
	if errno != 0 || abi < 3 {
		t.Skip("requires Landlock ABI 3")
	}
	ctx, cancel := context.WithTimeout(t.Context(), 20*time.Second)
	defer cancel()
	build := func(argv []string) *exec.Cmd {
		cmd := exec.CommandContext(ctx, "/proc/self/exe", append([]string{"-test.run=^TestQueryChild$", "--"}, argv...)...)
		cmd.Env = []string{"ELY_TEST_QUERY=1"}
		cmd.Dir = "/"
		if os.Geteuid() == 0 {
			cmd.SysProcAttr = &syscall.SysProcAttr{Credential: &syscall.Credential{Uid: 65534, Gid: 65534}}
		}
		return cmd
	}
	for _, tc := range []struct {
		command, contains string
		codes             []int
	}{
		{"ls -1 /usr/bin | grep -F uname", "uname", []int{0, 0}},
		{"ls / | wc -l", "", []int{0, 0}},
		{"cat /etc/os-release | head -n 2", "NAME=", []int{0, 0}},
		{"grep -Fi memtotal /proc/meminfo", "MemTotal", []int{0}},
		{"head -n 1 /proc/stat", "cpu", []int{0}},
		{"tail -n 1 /proc/uptime", "", []int{0}},
		{"wc -l /proc/filesystems", "", []int{0}},
		{"sha256sum /etc/os-release", "", []int{0}},
		{"realpath /usr/bin", "/usr/bin", []int{0}},
		{"stat /usr/bin", "directory", []int{0}},
		{"du -sh /usr/bin", "", []int{0}},
		{"df -h /", "Filesystem", []int{0}},
		{"findmnt --target /", "TARGET", []int{0}},
		{"id -u", "", []int{0}},
		{"groups", "", []int{0}},
		{"uname | grep -F /nonexistent-match", "", []int{0, 1}},
		{"grep -F nonexistent-match /proc/uptime | wc -l", "0", []int{1, 0}},
	} {
		t.Run(tc.command, func(t *testing.T) {
			p, err := classify(Request{Command: tc.command})
			if err != nil {
				t.Fatal(err)
			}
			var filter *exec.Cmd
			if len(p.Filter) > 0 {
				filter = build(p.Filter)
			}
			out := &process{}
			err = runStages(build(p.Argv), filter, p, out)
			out.finish(err)
			if err != nil || !strings.Contains(out.buf.String(), tc.contains) || !slices.Equal(out.exitCodes, tc.codes) || tc.command == "id -u" && strings.TrimSpace(out.buf.String()) == "0" {
				t.Fatalf("%v: %+v", err, out.result(""))
			}
		})
	}
	for _, command := range []string{"ls /usr/bin/missing-query-fixture | head", "cat " + inputRoot + "/missing-query-fixture | wc -c"} {
		t.Run(command, func(t *testing.T) {
			p, err := classify(Request{Command: command})
			if err != nil {
				t.Fatal(err)
			}
			out := &process{}
			err = runStages(build(p.Argv), build(p.Filter), p, out)
			out.finish(err)
			if err == nil || out.status != "failed" || out.stderr.Len() == 0 || len(out.exitCodes) != 2 || out.exitCodes[0] != 1 {
				t.Fatalf("查询失败未保留真实状态：%v %+v", err, out.result(""))
			}
		})
	}
}

func TestPipelineLifecycle(t *testing.T) {
	for _, tc := range []struct {
		command, input, want string
		fail                 bool
	}{
		{"cat /etc/hostname | wc -c", strings.Repeat("a", 128*1024), "131072", false},
		{"cat /etc/hostname | head -n 1", strings.Repeat("x\n", 256*1024), "x", false},
		{"cat /etc/hostname | wc -l", "", "0", true},
	} {
		p, err := classify(Request{Command: tc.command})
		if err != nil {
			t.Fatal(err)
		}
		ctx, cancel := context.WithTimeout(t.Context(), 3*time.Second)
		first := exec.CommandContext(ctx, "/usr/bin/cat")
		if tc.fail {
			first.Args = append(first.Args, "/proc/nonexistent-ely-input")
		}
		first.Stdin = strings.NewReader(tc.input)
		filter := exec.CommandContext(ctx, p.Filter[0], p.Filter[1:]...)
		out := &process{}
		err = runStages(first, filter, p, out)
		cancel()
		out.finish(err)
		if (err != nil) != tc.fail || strings.TrimSpace(out.buf.String()) != tc.want || (out.stderr.Len() > 0) != tc.fail || len(out.exitCodes) != 2 {
			t.Fatalf("%s: %v %+v", tc.command, err, out.result(""))
		}
	}
	p := Plan{Argv: []string{"/usr/bin/cat"}, Filter: []string{"/usr/bin/wc", "-c"}}
	filter := exec.Command(p.Filter[0], p.Filter[1:]...)
	if err := runStages(exec.Command("/nonexistent-ely-source"), filter, p, &process{}); err == nil || filter.ProcessState == nil {
		t.Fatal("filter not reaped", err)
	}
	ctx, cancel := context.WithTimeout(t.Context(), 100*time.Millisecond)
	defer cancel()
	reader, writer, err := os.Pipe()
	if err != nil {
		t.Fatal(err)
	}
	defer reader.Close()
	defer writer.Close()
	first := exec.CommandContext(ctx, p.Argv[0])
	first.Stdin = reader
	filter = exec.CommandContext(ctx, p.Filter[0], p.Filter[1:]...)
	if err := runStages(first, filter, p, &process{}); err == nil || !errors.Is(ctx.Err(), context.DeadlineExceeded) || first.ProcessState == nil || filter.ProcessState == nil {
		t.Fatal("timeout did not reap both processes", err)
	}
}

func TestQueryExitStatus(t *testing.T) {
	for _, a := range [][]string{{"grep"}, {"pgrep"}, {"systemctl", "is-failed"}, {"systemctl", "is-enabled"}, {"systemctl", "is-active"}} {
		if stageError(a, 1, errors.New("exit status 1"), true) != nil || stageError(a, 1, errors.New("error"), false) == nil {
			t.Fatal(a)
		}
	}
	out := &process{}
	out.Write(make([]byte, 65534))
	errorOutput{out}.Write([]byte("oops"))
	out.finish(context.DeadlineExceeded)
	result := out.result("job")
	if result["status"] != "timed-out" || result["stderr"] != "oo" || result["truncated"] != true {
		t.Fatal("wrong receipt")
	}
}

func TestIsolationFailureStaysDistinctFromQueryFailure(t *testing.T) {
	cmd := exec.Command("/proc/self/exe", Child, "", "/usr/bin/uname")
	output, err := cmd.CombinedOutput()
	if err == nil || !strings.Contains(string(output), ErrIsolation.Error()) {
		t.Fatalf("隔离启动失败缺少独立状态：%v %s", err, output)
	}
	service := &Service{}
	if err := service.launch(t.Context(), Plan{Argv: []string{"/usr/bin/uname"}}, &process{}); !errors.Is(err, ErrIsolation) {
		t.Fatalf("隔离错误未保留：%v", err)
	}
	if err := pinQueryTarget([]string{"/usr/bin/cat", "/nonexistent-ely-query-target"}, func(string, uint64) error { return nil }); !errors.Is(err, errQueryTarget) || errors.Is(err, ErrIsolation) {
		t.Fatalf("查询目标失败错误分类不正确：%v", err)
	}
}
