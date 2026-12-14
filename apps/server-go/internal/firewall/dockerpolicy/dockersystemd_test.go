package dockerpolicy

import (
	"context"
	"crypto/sha256"
	"fmt"
	"os"
	"path/filepath"
	"strings"
	"testing"
)

func TestDockerWatcherHelperHandoffKeepsRollbackAcrossRetries(t *testing.T) {
	dir := t.TempDir()
	current := filepath.Join(dir, dockerHelperName)
	backup := filepath.Join(dir, dockerHelperBackup)
	write := func(name, body string) {
		t.Helper()
		if err := os.WriteFile(name, []byte(body), 0o700); err != nil {
			t.Fatal(err)
		}
	}
	check := func(name, want string) {
		t.Helper()
		data, err := os.ReadFile(name)
		if err != nil || string(data) != want {
			t.Fatalf("%s: got %q, want %q: %v", name, data, want, err)
		}
	}
	write(current, "old")
	next := filepath.Join(t.TempDir(), "next")
	write(next, "new")
	opens := 0
	image := HelperImage{Size: 3, SHA256: fmt.Sprintf("%x", sha256.Sum256([]byte("new"))), Open: func(string) (*os.File, error) {
		opens++
		return os.Open(next)
	}}
	for range 2 {
		pending, err := stageDockerHelper(dir, image, uint32(os.Getuid()))
		if opens != 1 {
			t.Fatalf("opened image %d times", opens)
		}
		if err != nil || !pending {
			t.Fatalf("staging did not retain recovery state: %v %v", pending, err)
		}
		check(current, "new")
		check(backup, "old")
	}
	if err := restoreDockerHelper(dir, uint32(os.Getuid())); err != nil {
		t.Fatal(err)
	}
	check(current, "old")
	check(backup, "old")
	if err := finishDockerHelper(dir); err != nil {
		t.Fatal(err)
	}
	dev := HelperImage{Open: func(string) (*os.File, error) { return os.Open(current) }}
	if pending, err := stageDockerHelper(dir, dev, uint32(os.Getuid())); err != nil || pending {
		t.Fatalf("the same binary should require no handoff: %v %v", pending, err)
	}
}

func TestDockerHelperReuseRequiresTrustedFile(t *testing.T) {
	dir := t.TempDir()
	current := filepath.Join(dir, dockerHelperName)
	uid := uint32(os.Getuid())
	if err := os.WriteFile(current, []byte("same"), 0700); err != nil {
		t.Fatal(err)
	}
	image := HelperImage{Size: 4, SHA256: fmt.Sprintf("%x", sha256.Sum256([]byte("same"))), Open: func(string) (*os.File, error) {
		t.Fatal("matching or untrusted file must not open the image")
		return nil, nil
	}}
	if pending, err := stageDockerHelper(dir, image, uid); err != nil || pending {
		t.Fatalf("same helper: %t %v", pending, err)
	}
	if _, err := stageDockerHelper(dir, image, uid+1); err == nil {
		t.Fatal("wrong owner")
	}
	if err := os.Chmod(current, 0755); err != nil {
		t.Fatal(err)
	}
	if _, err := stageDockerHelper(dir, image, uid); err == nil {
		t.Fatal("unsafe permissions")
	}
	if err := os.Chmod(current, 0700); err != nil {
		t.Fatal(err)
	}
	if err := os.Link(current, filepath.Join(dir, "link")); err != nil {
		t.Fatal(err)
	}
	if _, err := stageDockerHelper(dir, image, uid); err == nil {
		t.Fatal("multiple links")
	}
}

func TestDockerHelperFailedExtractionPreservesCurrent(t *testing.T) {
	dir := t.TempDir()
	current := filepath.Join(dir, dockerHelperName)
	if err := os.WriteFile(current, []byte("old"), 0700); err != nil {
		t.Fatal(err)
	}
	opens := 0
	image := HelperImage{Size: 4, SHA256: "other", Open: func(string) (*os.File, error) { opens++; return nil, os.ErrInvalid }}
	if pending, err := stageDockerHelper(dir, image, uint32(os.Getuid())); err == nil || pending || opens != 1 {
		t.Fatalf("unexpected staging: %t %d %v", pending, opens, err)
	}
	if data, err := os.ReadFile(current); err != nil || string(data) != "old" {
		t.Fatal("current changed")
	}
}

func TestDockerStartupRequiresOnlyOneShotFirewallSync(t *testing.T) {
	if !strings.Contains(dockerWatchUnit, "\nEnvironment=HOME=/var/lib/elysian\n") ||
		strings.Contains(dockerWatchUnit, "RequiredBy=") ||
		!strings.Contains(dockerLegacyUnit, "\nType=oneshot\n") ||
		!strings.Contains(dockerLegacyUnit, "\nEnvironment=HOME=/var/lib/elysian\n") ||
		strings.Contains(dockerLegacyUnit, "docker-firewall-watch") {
		t.Fatal("a Docker startup or rollback could depend on a watchdog without HOME")
	}
	for _, ignore := range []string{"no", "yes"} {
		d := &Firewall{run: func(_ context.Context, _ string, command string, args ...string) (string, error) {
			if command != "systemctl" || strings.Join(args, " ") != "show --property=ExecStartPre --value docker.service" {
				t.Fatalf("unexpected service inspection: %s %v", command, args)
			}
			return "{ path=/usr/bin/env ; argv[]=/usr/bin/env HOME=/var/lib/elysian " +
				dockerFirewallRoot + "/elysian docker-firewall-sync ; ignore_errors=" + ignore + " ; }", nil
		}}
		if err := d.verifyDockerBootHook(t.Context()); (err == nil) != (ignore == "no") {
			t.Fatalf("incorrect readiness when ignore_errors=%s: %v", ignore, err)
		}
	}
}
