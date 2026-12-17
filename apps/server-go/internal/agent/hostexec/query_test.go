package hostexec

import (
	"encoding/json"
	"os"
	"path/filepath"
	"slices"
	"strconv"
	"strings"
	"syscall"
	"testing"
)

func TestReadOnlyCatalog(t *testing.T) {
	seen := map[string]bool{}
	for _, command := range []string{
		"uname -s", "hostname", "uptime -p", "uptime -s", "whoami", "nproc", "pwd", "id", "id -G", "groups", "arch", "date -u",
		"ls -lah /", "ls -1 /etc", "ls /var", "ls /usr", "ls -A /usr/include/linux", "ls /usr/src", "ls /etc/systemd/system/multi-user.target.wants",
		"ls -la /boot/grub", "ls /boot", "ls -1 /usr/bin",
		"stat /usr/bin/env", "stat /etc/hostname", "du -sh /boot", "du -h --max-depth=1 /usr/share",
		"cat /proc/stat", "head /etc/os-release", "tail -n 1000 /proc/filesystems", "wc -c /proc/swaps", "grep -Fi 'model name' /proc/cpuinfo",
		"sha256sum /etc/debian_version", "readlink /etc/os-release", "realpath /usr/bin/env", "basename /tmp/a", "dirname /usr/bin",
		"free -g", "free -w", "lscpu", "vmstat", "vmstat 1 3", "iostat", "iostat -x 1 3",
		"df", "df -hT", "df -i /", "lsblk", "findmnt", "findmnt --target /usr/bin",
		"ps", "pgrep -x foo.bar", "ss -s", "ss -lntu", "ip addr show", "ip -br addr", "ip route show", "ip link show",
		"systemctl status nginx.service", "systemctl status redis@cache.service", "systemctl is-active nginx.service", "systemctl is-enabled cron.service", "systemctl is-failed cron.service",
		"systemctl list-units", "systemctl list-unit-files", "systemctl list-timers", "dpkg-query -W", "dpkg-query -W libc6:arm64",
		"ls -lah /usr/bin | grep -F python", "ps | grep -F nginx", "df -h | head -n 10", "cat /proc/cpuinfo | grep -F 'model name'",
		"systemctl list-units | grep -F running", "ls -1 /usr/share | wc -l", "ip addr show | tail", "uptime | head", "id | wc -w",
	} {
		p, err := classify(Request{Command: command, Background: true})
		if err != nil || !p.ReadOnly || p.User != Account || !filepath.IsAbs(p.Argv[0]) || (len(p.Filter) > 0) != strings.Contains(command, "|") {
			t.Errorf("%q: %+v %v", command, p, err)
		}
		seen[strings.Fields(command)[0]] = true
	}
	if len(queries) != 36 || len(seen) != len(queries) {
		t.Fatalf("catalog=%d covered=%d", len(queries), len(seen))
	}
	for _, q := range queries {
		if !seen[q.name] || !strings.Contains(QueryScope(), q.syntax()) {
			t.Error(q.name)
		}
	}
	for _, path := range append(slices.Clone(publicFiles), inputRoot+"/sub/file") {
		if _, err := classify(Request{Command: "cat " + path}); err != nil {
			t.Error(path, err)
		}
	}
}

func TestQueryArguments(t *testing.T) {
	for command, want := range map[string][]string{
		"df -h":                      {"/usr/bin/df", "-h"},
		"ps":                         {"/usr/bin/ps", "-eo", "pid,uid,stat,comm,pcpu,pmem"},
		"pgrep -x foo.bar":           {"/usr/bin/pgrep", "-x", "foo\\.bar"},
		"findmnt":                    {"/usr/bin/findmnt", "--output", "TARGET,FSTYPE,MAJ:MIN"},
		"lsblk":                      {"/usr/bin/lsblk", "--output", "NAME,SIZE,TYPE,MOUNTPOINT"},
		"grep -F '-e' /etc/hostname": {"/usr/bin/grep", "-F", "--", "-e", "/etc/hostname"},
		"du -sh /usr/share":          {"/usr/bin/du", "-x", "-sh", "/usr/share"},
	} {
		p, err := classify(Request{Command: command})
		if err != nil || !slices.Equal(p.Argv, want) {
			t.Errorf("%s: %v, %v", command, p.Argv, err)
		}
	}
}

func TestQueryOutsideScope(t *testing.T) {
	for _, command := range []string{
		"ls /etc/ssh", "ls /var/lib", "ls /var/log", "ls /usr/local", "ls /home", "ls /etc/systemd/system2", "ls /usr/bin/../share",
		"cat /etc/passwd", "cat /usr/lib/a", "tail -f /proc/stat", "head -n 0 /proc/stat", "sha256sum /boot/image", "stat /root/a",
		"realpath /var/lib/elysian", "du -sh /", "du -sh /etc", "du -L /boot", "du -sh /usr/share /boot",
		"df --sync", "df /var/lib/docker", "findmnt --target /etc/ssh/key", "findmnt -o OPTIONS", "lsblk --all",
		"date -s now", "hostname changed", "id root", "vmstat 1", "vmstat 0 2", "iostat -x 10 10", "pgrep -x 'x.*'", "pgrep -x -a",
		"ps -ef", "ip route flush", "ip 'route show'", "ss -p", "dpkg-query -W '*'", "dpkg-query -W -f", "systemctl show cron.service",
		"uname | grep x", "uname | wc -l /etc/hostname", "uname | head /etc/hostname", "uname | tail -n 1001", "uname | grep -F x /etc/hostname",
		"uname | wc -c | head", "uname |& head", "uname | head &", "uname && head", "! uname | head", "uname | tail -f",
		"uname | grep -F $(id)", "uname | head > /etc/motd", "cat < /etc/hostname | head", "uname | xargs", "uname | bash",
		"systemctl stop nginx.service | head", "echo text > /etc/motd | head", "chmod 600 /var/lib/ely-agent/file | wc -l", "apt-get install jq=1.6-1 | head",
	} {
		if _, err := classify(Request{Command: command}); err == nil {
			t.Errorf("accepted %s", command)
		}
	}
}

func TestFilterDispatchBinding(t *testing.T) {
	raw := []byte("{\"command\":\"uname | head -n 1\"}")
	p, err := Prepare(t.Context(), raw)
	if err != nil {
		t.Fatal(err)
	}
	if p.FilterIdentity == "" || p.Identity == "" {
		t.Fatal("missing program identity")
	}
	d := Dispatch{Plan: &p, Run: "r", ID: "id"}
	if _, err := d.Resolve(t.Context(), raw); err != nil {
		t.Fatal(err)
	}
	for _, next := range []string{"uname | head -n 2", "uname | tail -n 1", "uname"} {
		changed, _ := json.Marshal(Request{Command: next})
		if _, err := d.Resolve(t.Context(), changed); err == nil {
			t.Error(next)
		}
	}
	if _, err := programIdentity([]string{filepath.Join(t.TempDir(), "missing")}); err == nil || !strings.Contains(err.Error(), "命令不可用") {
		t.Fatal(err)
	}
}

func TestPinnedQueryFile(t *testing.T) {
	dir := t.TempDir()
	file := dir + "/input"
	if err := os.WriteFile(file, []byte("original"), 0600); err != nil {
		t.Fatal(err)
	}
	argv := []string{"/usr/bin/cat", file}
	add := func(string, uint64) error { return nil }
	if err := pinQueryTarget(argv, add); err != nil {
		t.Fatal(err)
	}
	fd, err := strconv.Atoi(filepath.Base(argv[1]))
	if err != nil {
		t.Fatal(err)
	}
	defer syscall.Close(fd)
	if err := os.Rename(file, dir+"/old"); err != nil {
		t.Fatal(err)
	}
	if err := os.Symlink("/etc/passwd", file); err != nil {
		t.Fatal(err)
	}
	if b, err := os.ReadFile(argv[1]); err != nil || string(b) != "original" {
		t.Fatalf("read wrong target: %v", err)
	}
	if err := pinQueryTarget([]string{"/usr/bin/cat", file}, add); err == nil {
		t.Error("followed symlink")
	}
	if err := pinQueryTarget([]string{"/usr/bin/realpath", "-s", file}, add); err != nil {
		t.Error("metadata for /etc entry", err)
	}
	if err := os.Symlink(dir+"/old", dir+"/link"); err != nil {
		t.Fatal(err)
	}
	if err := pinQueryTarget([]string{"/usr/bin/realpath", "-s", dir + "/link"}, add); err == nil {
		t.Error("resolved into private directory")
	}
}

func TestDirectoryScopeMatchesQueries(t *testing.T) {
	for _, path := range listLevels {
		if _, err := classify(Request{Command: "ls " + path}); err != nil {
			t.Fatal(path, err)
		}
		if _, err := classify(Request{Command: "du -sh " + path}); err == nil {
			t.Fatal("顶层目录不允许容量遍历", path)
		}
		child := filepath.Join(path, "metadata-fixture")
		if _, err := classify(Request{Command: "stat " + child}); err != nil {
			t.Fatal(child, err)
		}
	}
	for _, root := range listRoots {
		for _, path := range []string{root, root + "/generic-subdirectory"} {
			for _, command := range []string{"ls ", "du -sh "} {
				if _, err := classify(Request{Command: command + path}); err != nil {
					t.Fatal(command, path, err)
				}
			}
		}
	}
	scope := directoryScope()
	if !strings.Contains(scope, "du 仅支持 "+strings.Join(listRoots, "、")) || !strings.Contains(scope, "的直接子项") {
		t.Fatal("目录说明与规则不一致", scope)
	}
}
