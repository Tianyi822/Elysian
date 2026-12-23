package hostexec

import (
	"context"
	"errors"
	"os"
	"os/exec"
	"path/filepath"
	"slices"
	"syscall"
	"testing"
	"time"
)

// 测试二进制只在下方空测试根中扮演 useradd。
func simulateUseradd(args []string) int {
	if !slices.Equal(args, []string{"--system", "--user-group", "--no-create-home", "--home-dir", "/nonexistent", "--shell", "/usr/sbin/nologin", Account}) {
		return 2
	}
	if _, err := os.Stat("/etc/passwd"); !os.IsNotExist(err) {
		return 9
	}
	for file, body := range map[string]string{
		"passwd": "ely-agent:x:989:988::/nonexistent:/usr/sbin/nologin\n",
		"group":  "ely-agent:x:988:\n",
		"shadow": "ely-agent:!:::::::\n",
	} {
		if err := os.WriteFile("/etc/"+file, []byte(body), 0600); err != nil {
			return 1
		}
	}
	return 0
}

func TestHostAccountLifecycle(t *testing.T) {
	if os.Getenv("ELY_TEST_ACCOUNT") != "1" {
		if os.Geteuid() != 0 || os.Getenv("ELYSIAN_DOCKER") != "1" {
			t.Skip("isolated Linux test container")
		}
		root := t.TempDir()
		for _, name := range []string{"etc", "dev", "usr/sbin"} {
			if err := os.MkdirAll(filepath.Join(root, name), 0755); err != nil {
				t.Fatal(err)
			}
		}
		if err := os.WriteFile(filepath.Join(root, "dev/null"), nil, 0666); err != nil {
			t.Fatal(err)
		}
		// 空测试根没有动态加载器和 libc。只为 chroot 内的进程按发布配置静态编译。
		exe := filepath.Join(root, "test")
		build := exec.CommandContext(t.Context(), "go", "test", "-c", "-o", exe, ".")
		build.Env = append(os.Environ(), "CGO_ENABLED=0")
		if out, err := build.CombinedOutput(); err != nil {
			t.Fatalf("编译隔离账号测试程序失败：%v\n%s", err, out)
		}
		if err := os.Link(exe, filepath.Join(root, "usr/sbin/useradd")); err != nil {
			t.Fatal(err)
		}
		cmd := exec.Command("/test", "-test.run=^TestHostAccountLifecycle$")
		cmd.SysProcAttr = &syscall.SysProcAttr{Chroot: root}
		cmd.Dir = "/"
		cmd.Env = []string{"ELY_TEST_ACCOUNT=1"}
		if out, err := cmd.CombinedOutput(); err != nil {
			t.Fatalf("%v: %s", err, out)
		}
		return
	}
	if os.Args[0] != "/test" {
		t.Fatal("missing isolated test root")
	}
	cred, err := ensureAccount(t.Context())
	if err != nil || cred.Uid != 989 || cred.Gid != 988 {
		t.Fatal(cred, err)
	}
	if _, err = ensureAccount(t.Context()); err != nil {
		t.Fatal("repeat startup", err)
	}
	s := Service{cred: cred}
	raw := []byte(`{"command":"echo approved > /var/lib/ely-agent/report"}`)
	p, err := Prepare(t.Context(), raw)
	if err != nil {
		t.Fatal(err)
	}
	d := Dispatch{ID: "id", Run: "run", Plan: &p, Human: &Approval{Digest: p.Digest, Session: "s", Epoch: "e", User: "admin", ExpiresAt: time.Now().Add(time.Minute).Format(time.RFC3339Nano)}, Consume: func() error { return context.Canceled }}
	if _, err = s.Execute(t.Context(), raw, d); !errors.Is(err, context.Canceled) {
		t.Fatal("expected dispatch to reach the ticket gate", err)
	}
	if _, err = os.Stat(p.Target); !os.IsNotExist(err) {
		t.Fatal("changed despite cancellation", err)
	}
	if err = os.WriteFile("/etc/group", []byte("ely-agent:x:988:\ndocker:x:989:ely-agent\n"), 0600); err != nil {
		t.Fatal(err)
	}
	if s.verifyIdentity() == nil {
		t.Fatal("accepted supplementary group")
	}
	if err = os.WriteFile("/etc/group", []byte("ely-agent:x:988:\n"), 0600); err != nil {
		t.Fatal(err)
	}
	if err = os.WriteFile(marker, []byte("999:998"), 0600); err != nil {
		t.Fatal(err)
	}
	if s.verifyIdentity() == nil {
		t.Fatal("accepted replaced marker")
	}
	if err = os.Remove(marker); err != nil {
		t.Fatal(err)
	}
	if _, err = ensureAccount(t.Context()); err == nil {
		t.Fatal("adopted a conflicting account")
	}
	if _, err = os.Stat(marker); !errors.Is(err, os.ErrNotExist) {
		t.Fatal("unexpected marker", err)
	}
}
