package firewall

import (
	"context"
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
	for range 2 {
		source, err := os.Open(next)
		if err != nil {
			t.Fatal(err)
		}
		pending, err := stageDockerHelper(dir, source, uint32(os.Getuid()))
		_ = source.Close()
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
	source, err := os.Open(current)
	if err != nil {
		t.Fatal(err)
	}
	defer source.Close()
	if pending, err := stageDockerHelper(dir, source, uint32(os.Getuid())); err != nil || pending {
		t.Fatalf("the same binary should require no handoff: %v %v", pending, err)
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
		d := &dockerFirewall{run: func(_ context.Context, _ string, command string, args ...string) (string, error) {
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
