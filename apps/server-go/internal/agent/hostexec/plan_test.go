package hostexec

import (
	"context"
	"errors"
	"os"
	"path/filepath"
	"strings"
	"syscall"
	"testing"
	"time"
)

func TestCommandBoundary(t *testing.T) {
	for _, command := range []string{"uname -a", "free -h", "cat /proc/meminfo", "systemctl status nginx.service", "ps", "ss -lntu"} {
		p, err := classify(Request{Command: command})
		if err != nil || !p.ReadOnly || p.User != Account {
			t.Errorf("%q: %+v %v", command, p, err)
		}
	}
	for _, command := range []string{"systemctl start nginx.service", "echo 'new text' > /etc/motd", "chmod 640 /var/lib/ely-agent/output", "apt-get install jq=1.6-1"} {
		p, err := classify(Request{Command: command})
		if err != nil || p.ReadOnly {
			t.Errorf("%q: %+v %v", command, p, err)
		}
	}
	for _, command := range []string{"uname | cat", "uname; whoami", "$(whoami)", "uname > /etc/motd", "echo xx > /etc/passwd", "cat /etc/shadow", "systemctl start *.service", "env bash -c id", "ps aux", "uname &", "cat <(id)", "echo x >> /etc/motd", "apt-get install jq", "apt-get install jq=1 --allow-unauthenticated"} {
		if _, err := classify(Request{Command: command}); err == nil {
			t.Errorf("unsafe %q", command)
		}
	}
	for _, lang := range []string{"bash", "python", "node"} {
		p, err := classify(Request{Script: "echo hi", Interpreter: lang})
		if err != nil || p.ReadOnly || p.User != Account {
			t.Fatal(lang, err)
		}
	}
}

func TestListDirectoryPlan(t *testing.T) {
	for _, command := range []string{"ls /boot/grub", "ls -la /boot/grub", "ls -lah -- /boot/grub/", "ls -1 -A '/boot/grub'"} {
		p, err := classify(Request{Command: command})
		if err != nil || !p.ReadOnly || p.User != Account || p.Action != "query" || p.Target != "/boot/grub" || p.Argv[0] != "/usr/bin/ls" || p.Argv[len(p.Argv)-1] != p.Target {
			t.Errorf("%q: %+v %v", command, p, err)
		}
	}
	for _, command := range []string{"ls", "ls .", "ls /bootleg", "ls /boot/../root", "ls /root", "ls /etc/ssh", "ls /boot /usr/bin", "ls -R /boot", "ls -L /boot", "ls /boot | cat", "ls /boot > /etc/motd", "ls $(whoami)", "cat /boot/grub/grub.cfg"} {
		if _, err := classify(Request{Command: command}); err == nil {
			t.Errorf("unsafe %q", command)
		}
	}
}

func TestApprovalBeforeEffect(t *testing.T) {
	requireOutputRoot(t)
	ctx := context.Background()
	raw := []byte(`{"command":"echo hello > /var/lib/ely-agent/test"}`)
	plan, err := Prepare(ctx, raw)
	if err != nil {
		t.Fatal(err)
	}
	s := &Service{}
	consume := func() error { t.Fatal("unexpected admission"); return nil }
	for _, grant := range []*Approval{nil, {User: "u", Session: "s", Epoch: "e", Digest: plan.Digest, ExpiresAt: time.Now().Add(-time.Second).Format(time.RFC3339Nano)}, {User: "u", Session: "s", Epoch: "e", Digest: "different", ExpiresAt: time.Now().Add(time.Minute).Format(time.RFC3339Nano)}} {
		if _, err := s.Execute(ctx, raw, Dispatch{Run: "run", ID: "id", Plan: &plan, Human: grant, Consume: consume}); err == nil {
			t.Fatal("admitted")
		}
	}
}

func TestProcessOwnership(t *testing.T) {
	s := &Service{jobs: map[string]*process{"id": {run: "parent", status: "running"}}}
	if _, err := s.Output(t.Context(), "other", "id", true); err == nil {
		t.Fatal("cross-run cancellation")
	}
	if _, err := s.Output(t.Context(), "parent", "id", false); err != nil {
		t.Fatal(err)
	}
}

func TestCancellationWaitsForExit(t *testing.T) {
	child, cancel := context.WithCancel(t.Context())
	defer cancel()
	j := &process{run: "r", status: "running", cancel: cancel, done: make(chan struct{})}
	s := Service{jobs: map[string]*process{"id": j}}
	ctx, timeout := context.WithTimeout(t.Context(), 0)
	defer timeout()
	if _, err := s.Output(ctx, "r", "id", true); !errors.Is(err, ErrUnconfirmed) || !errors.Is(err, context.DeadlineExceeded) || child.Err() == nil {
		t.Fatalf("missing cancellation evidence: %v", err)
	}
	if j.status != "running" {
		t.Fatal("reported stopped before exit")
	}
	close(j.done)
}

func TestApprovedActionRequiresCurrentAccount(t *testing.T) {
	requireOutputRoot(t)
	raw := []byte(`{"command":"echo hello > /var/lib/ely-agent/invalid-identity"}`)
	plan, err := Prepare(t.Context(), raw)
	if err != nil {
		t.Fatal(err)
	}
	d := Dispatch{Run: "r", ID: "id", Plan: &plan, Human: &Approval{User: "u", Session: "s", Epoch: "e", Digest: plan.Digest, ExpiresAt: time.Now().Add(time.Minute).Format(time.RFC3339Nano)}, Consume: func() error { t.Fatal("admitted absent or changed account"); return nil }}
	for _, cred := range []*syscall.Credential{nil, {Uid: 65534, Gid: 65534}} {
		if _, err := (&Service{cred: cred}).Execute(t.Context(), raw, d); err == nil {
			t.Fatal("invalid account")
		}
	}
	if _, err := os.Stat(plan.Target); !os.IsNotExist(err) {
		t.Fatal("unexpected write", err)
	}
}

func TestOutputRequiresActiveApproval(t *testing.T) {
	if os.Geteuid() != 0 {
		t.Skip("root-owned fixture")
	}
	dir := t.TempDir()
	id, err := directoryIdentity(dir)
	if err != nil {
		t.Fatal(err)
	}
	p := Plan{OutputFile: filepath.Join(dir, "report"), Directory: id}
	if err := publishOutput(p, []byte("data"), func() error { return context.Canceled }); !errors.Is(err, context.Canceled) {
		t.Fatal(err)
	}
	if _, err := os.Stat(p.OutputFile); !os.IsNotExist(err) {
		t.Fatal("published without authorization", err)
	}
	if err := publishOutput(p, []byte("data"), func() error { return nil }); err != nil {
		t.Fatal(err)
	}
	if data, err := os.ReadFile(p.OutputFile); err != nil || string(data) != "data" {
		t.Fatal(string(data), err)
	}
}

func requireOutputRoot(t *testing.T) {
	t.Helper()
	if os.Geteuid() != 0 || os.Getenv("ELYSIAN_DOCKER") != "1" {
		t.Skip("isolated Linux test container")
	}
	if err := os.MkdirAll(outputRoot, 0755); err != nil {
		t.Fatal(err)
	}
}

func TestScriptBindingAndOutputScope(t *testing.T) {
	for _, r := range []Request{{Script: "pass", Interpreter: "python", ReadDir: "/etc"}, {Script: "pass", Interpreter: "python", OutputFile: "/tmp/out"}, {Script: "pass", Interpreter: "python", OutputFile: inputRoot}, {Script: "pass", Interpreter: "python", OutputFile: outputRoot + "/x", Background: true}} {
		if _, err := classify(r); err == nil {
			t.Fatalf("unexpected scope: %+v", r)
		}
	}
	if _, err := os.Stat("/usr/bin/python3"); err != nil {
		t.Skip(err)
	}
	raw := []byte(`{"script":"print(1)","interpreter":"python","args":["a"]}`)
	plan, err := Prepare(t.Context(), raw)
	if err != nil {
		t.Fatal(err)
	}
	grant := &Approval{User: "u", Session: "s", Epoch: "e", Digest: plan.Digest, ExpiresAt: time.Now().Add(time.Minute).Format(time.RFC3339Nano)}
	for _, changed := range []string{strings.Replace(string(raw), "print(1)", "print(2)", 1), strings.Replace(string(raw), "[\"a\"]", "[\"b\"]", 1)} {
		if _, err := (Dispatch{Run: "run", ID: "id", Plan: &plan, Human: grant}).Resolve(t.Context(), []byte(changed)); err == nil {
			t.Fatal("accepted changed script")
		}
	}
}

func TestPinnedOutputAndPermission(t *testing.T) {
	if os.Geteuid() != 0 {
		t.Skip("root-owned fixture")
	}
	root := t.TempDir()
	dir := filepath.Join(root, "outputs")
	if err := os.Mkdir(dir, 0755); err != nil {
		t.Fatal(err)
	}
	path := filepath.Join(dir, "report")
	identity, err := directoryIdentity(dir)
	if err != nil {
		t.Fatal(err)
	}
	file, pinned, err := pinDirectory(path, identity)
	if err != nil {
		t.Fatal(err)
	}
	defer file.Close()
	s := Service{}
	if err := s.perform(t.Context(), Plan{Action: "replace", Target: path, Identity: "new", Directory: identity, After: "hello"}, &process{}, nil); err != nil {
		t.Fatal(err)
	}
	if err := createOutput(pinned, []byte("second")); !os.IsExist(err) {
		t.Fatal(err)
	}
	data, err := os.ReadFile(path)
	if err != nil || string(data) != "hello" {
		t.Fatal(string(data), err)
	}
	id, err := fileIdentity(path)
	if err != nil {
		t.Fatal(err)
	}
	if err := os.Rename(path, path+".first"); err != nil {
		t.Fatal(err)
	}
	if err := createOutput(path, []byte("changed")); err != nil {
		t.Fatal(err)
	}
	if err := s.perform(t.Context(), Plan{Action: "chmod", After: "644", Target: path, Directory: identity, Identity: id}, &process{}, nil); !errors.Is(err, errScope) {
		t.Fatalf("replaced file: %v", err)
	}
	info, err := os.Stat(path)
	if err != nil || info.Mode().Perm() != 0600 {
		t.Fatal(info, err)
	}
	if err := os.Rename(dir, dir+"-old"); err != nil {
		t.Fatal(err)
	}
	if err := os.Mkdir(dir, 0755); err != nil {
		t.Fatal(err)
	}
	if _, _, err := pinDirectory(path, identity); err == nil {
		t.Fatal("accepted replacement directory")
	}
}
func TestHostQueryCredentialsAndCancellation(t *testing.T) {
	if os.Geteuid() != 0 || os.Getenv("ELYSIAN_DOCKER") != "1" {
		t.Skip("isolated Linux test container")
	}
	s := Service{cred: &syscall.Credential{Uid: 65534, Gid: 65534}}
	out := &process{}
	if err := s.run(t.Context(), Plan{Action: "host-query", Argv: []string{"/usr/bin/id", "-u"}}, out); err != nil || strings.TrimSpace(out.buf.String()) != "65534" {
		t.Fatal(out.buf.String(), err)
	}
	child, cancel := context.WithCancel(t.Context())
	defer cancel()
	other, stop := context.WithCancel(t.Context())
	defer stop()
	done := make(chan struct{})
	s.jobs = map[string]*process{"one": {run: "one", cancel: cancel, done: done, status: "running"}, "two": {run: "two", cancel: stop}}
	go func(j *process) {
		<-child.Done()
		j.mu.Lock()
		j.status = "cancelled"
		j.mu.Unlock()
		close(done)
	}(s.jobs["one"])
	if result, err := s.Output(t.Context(), "one", "one", true); err != nil || result.(map[string]any)["status"] != "cancelled" || other.Err() != nil {
		t.Fatal("cancel not scoped", err)
	}
	s.StopRun("two")
	if other.Err() == nil || s.jobs["two"] != nil {
		t.Fatal("leaked process")
	}
	if _, err := s.jobs["one"].Write(make([]byte, 65537)); err != nil || !s.jobs["one"].truncated || s.jobs["one"].buf.Len() != 65536 {
		t.Fatal("unbounded output")
	}
}
