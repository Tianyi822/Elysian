package hostexec

import (
	"errors"
	"fmt"
	"path/filepath"
	"regexp"
	"slices"
	"strconv"
	"strings"
)

// The descriptor, planner and argument errors use the same ordered catalog.
// A fixed command accepts only the listed argv, including the empty variant.
type querySpec struct {
	name  string
	usage string
	host  bool
	fixed []string
}

var queries = []querySpec{
	{"uname", "", false, []string{"", "-a", "-r", "-m", "-s"}},
	{"hostname", "", false, []string{""}},
	{"uptime", "", true, []string{"", "-s", "-p"}},
	{"whoami", "", false, []string{""}},
	{"nproc", "", false, []string{""}},
	{"pwd", "", false, []string{""}},
	{"id", "", false, []string{"", "-u", "-g", "-G"}},
	{"groups", "", false, []string{""}},
	{"arch", "", false, []string{""}},
	{"date", "", false, []string{"", "-u"}},
	{"ls", "[-aAlh1] DIR", false, nil},
	{"stat", "PATH", false, nil},
	{"du", "(-sh|-h --max-depth=1) DIR", false, nil},
	{"cat", "FILE", false, nil},
	{"head", "[-n 1..1000] FILE", false, nil},
	{"tail", "[-n 1..1000] FILE", false, nil},
	{"wc", "(-l|-c|-w) FILE", false, nil},
	{"grep", "(-F|-Fi) TEXT FILE", false, nil},
	{"sha256sum", "FILE", false, nil},
	{"readlink", "PATH", false, nil},
	{"realpath", "PATH", false, nil},
	{"basename", "PATH", false, nil},
	{"dirname", "PATH", false, nil},
	{"free", "", true, []string{"", "-h", "-m", "-g", "-w"}},
	{"lscpu", "", true, []string{""}},
	{"vmstat", "[间隔秒 次数]", true, nil},
	{"iostat", "[-x] [间隔秒 次数]", true, nil},
	{"df", "[-h|-i|-hT] [PATH]", true, nil},
	{"lsblk", "", true, []string{""}},
	{"findmnt", "[--target PATH]", true, nil},
	{"ps", "", true, []string{""}},
	{"pgrep", "-x NAME", true, nil},
	{"ss", "", true, []string{"-lntu", "-s"}},
	{"ip", "", true, []string{"addr show", "-br addr", "link show", "route show"}},
	{"systemctl", "(status|is-active|is-enabled|is-failed) UNIT.service 或 list-units|list-unit-files|list-timers", true, nil},
	{"dpkg-query", "-W [PACKAGE]", true, nil},
}

func (q querySpec) syntax() string {
	if q.fixed == nil {
		return q.name + " " + q.usage
	}
	if q.fixed[0] != "" {
		return q.name + " (" + strings.Join(q.fixed, "|") + ")"
	}
	if len(q.fixed) == 1 {
		return q.name
	}
	return q.name + " [" + strings.Join(q.fixed[1:], "|") + "]"
}

func QueryScope() string {
	var names []string
	for _, q := range queries {
		names = append(names, q.syntax())
	}
	return "Linux 只读命令支持 " + strings.Join(names, "、") + "。采样间隔 1–10 秒，次数 1–10，间隔乘次数最多 30 秒。" +
		directoryScope() + "。正文仅限 " + strings.Join(publicFiles, "、") + " 和 " + inputRoot + " 内的普通文件。允许一条只读命令通过 | 接 grep、head、tail 或 wc，第二段仅从标准输入读取，不带文件路径。禁止动态展开及复合命令。"
}

var processName = regexp.MustCompile("^[a-zA-Z0-9_][a-zA-Z0-9_.+-]*$")
var packageName = regexp.MustCompile("^[a-z0-9][a-z0-9+.-]*(:[a-z0-9-]+)?$")

func queryPlan(p Plan) (Plan, error) {
	a := p.Argv
	i := slices.IndexFunc(queries, func(q querySpec) bool { return q.name == a[0] })
	if i < 0 {
		return p, errScope
	}
	q := queries[i]
	usage := fmt.Errorf("支持的只读用法为 %s", q.syntax())
	if q.host {
		p.Action = "host-query"
	}
	if q.fixed != nil && !slices.ContainsFunc(q.fixed, func(v string) bool { return slices.Equal(a[1:], strings.Fields(v)) }) {
		return p, usage
	}
	switch q.name {
	case "ls", "stat", "du", "cat", "sha256sum", "head", "tail", "grep", "wc", "readlink", "realpath":
		var err error
		a, p.Target, err = fileQuery(a, usage)
		if err != nil {
			return p, err
		}
	case "basename", "dirname":
		if len(a) != 2 || a[1] == "" {
			return p, usage
		}
		a = []string{q.name, "--", a[1]}
	case "vmstat", "iostat":
		args := a[1:]
		if q.name == "iostat" && len(args) > 0 && args[0] == "-x" {
			args = args[1:]
		}
		if len(args) > 0 {
			if len(args) != 2 {
				return p, usage
			}
			delay, count := positive(args[0], 10), positive(args[1], 10)
			if delay == 0 || count == 0 || delay*count > 30 {
				return p, errors.New("采样间隔和次数各为 1–10，总计最多 30 秒")
			}
		}
	case "df", "findmnt":
		args := a[1:]
		if q.name == "df" {
			if len(args) > 0 && slices.Contains([]string{"-h", "-i", "-hT"}, args[0]) {
				args = args[1:]
			}
		} else {
			a = []string{"findmnt", "--output", "TARGET,FSTYPE,MAJ:MIN"}
			if len(args) > 0 {
				if len(args) != 2 || args[0] != "--target" {
					return p, usage
				}
				a = append(a, args...)
				args = args[1:]
			}
		}
		if len(args) > 0 {
			if len(args) != 1 || !metadataPath(args[0]) {
				return p, usage
			}
			p.Target = args[0]
			// A user path needs the isolated launcher's pinned descriptor.
			p.Action = "query"
		}
	case "lsblk":
		a = []string{"lsblk", "--output", "NAME,SIZE,TYPE,MOUNTPOINT"}
	case "ps":
		a = []string{"ps", "-eo", "pid,uid,stat,comm,pcpu,pmem"}
	case "pgrep":
		if len(a) != 3 || a[1] != "-x" || !processName.MatchString(a[2]) {
			return p, usage
		}
		a[2] = regexp.QuoteMeta(a[2])
	case "systemctl":
		switch {
		case len(a) == 2 && slices.Contains([]string{"list-units", "list-unit-files", "list-timers"}, a[1]):
			a = append(a, "--no-pager", "--no-legend", "--plain", "--full")
			if a[1] != "list-timers" {
				a = append(a, "--type=service")
			}
		case len(a) == 3 && unit.MatchString(a[2]):
			p.Target, p.Action = a[2], "service-status"
			switch a[1] {
			case "status":
				a = []string{"systemctl", "show", "--no-pager", "--property=Id,LoadState,ActiveState,SubState,MainPID", p.Target}
			case "is-active", "is-enabled", "is-failed":
				a = append(a, "--no-pager")
			default:
				return p, usage
			}
		default:
			return p, usage
		}
	case "dpkg-query":
		if len(a) < 2 || len(a) > 3 || a[1] != "-W" || len(a) == 3 && !packageName.MatchString(a[2]) {
			return p, usage
		}
		a = append([]string{"dpkg-query", "-W", "-f=${db:Status-Abbrev}\t${binary:Package}\t${Version}\n"}, a[2:]...)
	}
	a[0] = "/usr/bin/" + q.name
	p.Argv = a
	return p, nil
}

func positive(s string, max int) int {
	n, err := strconv.Atoi(s)
	if err != nil || n < 1 || n > max || strconv.Itoa(n) != s {
		return 0
	}
	return n
}

// The same arguments serve a file query and the stdin-only second stage.
func filterArgs(a []string) ([]string, error) {
	switch a[0] {
	case "head", "tail":
		if len(a) == 1 || len(a) == 3 && a[1] == "-n" && positive(a[2], 1000) > 0 {
			return a, nil
		}
	case "wc":
		if len(a) == 2 && slices.Contains([]string{"-c", "-w", "-l"}, a[1]) {
			return a, nil
		}
	case "grep":
		if len(a) == 3 && (a[1] == "-F" || a[1] == "-Fi") && a[2] != "" && !strings.ContainsAny(a[2], "\r\n") {
			return []string{"grep", a[1], "--", a[2]}, nil
		}
	}
	return nil, errors.New("仅支持 head 或 tail [-n 1..1000]、wc -l/-w/-c、grep -F/-Fi 字面文本，管道第二段不带路径")
}

var publicFiles = []string{
	"/etc/os-release", "/usr/lib/os-release", "/etc/debian_version", "/etc/hostname",
	"/proc/version", "/proc/meminfo", "/proc/loadavg", "/proc/uptime", "/proc/cpuinfo",
	"/proc/stat", "/proc/filesystems", "/proc/swaps", "/proc/diskstats",
}
var listLevels = []string{"/", "/usr", "/var", "/etc"}
var listRoots = []string{"/boot", "/usr/bin", "/usr/sbin", "/usr/lib", "/usr/share", "/usr/include", "/usr/src", "/etc/systemd/system", inputRoot}

func directoryScope() string {
	return "路径使用单个绝对路径。ls 支持 " + strings.Join(listLevels, "、") + " 本身，以及 " + strings.Join(listRoots, "、") + " 及其下级目录；du 仅支持 " + strings.Join(listRoots, "、") + " 及其下级目录；stat 等元数据查询还可查看 " + strings.Join(listLevels, "、") + " 的直接子项"
}

func withinTree(path string) bool {
	return slices.ContainsFunc(listRoots, func(root string) bool { return path == root || strings.HasPrefix(path, root+"/") })
}

func metadataPath(path string) bool {
	return filepath.IsAbs(path) && filepath.Clean(path) == path && (slices.Contains(listLevels, filepath.Dir(path)) || slices.Contains(publicFiles, path) || withinTree(path))
}

func fileQuery(a []string, usage error) ([]string, string, error) {
	if len(a) < 2 || !filepath.IsAbs(a[len(a)-1]) {
		return nil, "", usage
	}
	path := a[len(a)-1]
	if a[0] == "ls" || a[0] == "du" {
		path = strings.TrimRight(path, "/")
		if path == "" {
			path = "/"
		}
	}
	if !metadataPath(path) {
		return nil, "", errors.New(directoryScope())
	}
	args := a[1 : len(a)-1]
	switch a[0] {
	case "ls":
		if !slices.Contains(listLevels, path) && !withinTree(path) {
			return nil, "", errors.New(directoryScope())
		}
		for i, flag := range args {
			if flag == "--" && i == len(args)-1 {
				break
			}
			if len(flag) < 2 || flag[0] != '-' || strings.Trim(flag[1:], "aAlh1") != "" {
				return nil, "", usage
			}
		}
	case "du":
		if !withinTree(path) || !(slices.Equal(args, []string{"-sh"}) || slices.Equal(args, []string{"-h", "--max-depth=1"})) {
			return nil, "", usage
		}
		a = slices.Insert(a, 1, "-x")
	case "stat", "realpath", "readlink":
		if len(args) != 0 {
			return nil, "", usage
		}
		if a[0] == "realpath" {
			a = []string{"realpath", "-s", path}
		}
	default:
		if !slices.Contains(publicFiles, path) && !strings.HasPrefix(path, inputRoot+"/") {
			return nil, "", errors.New("文件正文仅限公开系统文件和 " + inputRoot + " 下的普通文件")
		}
		if a[0] != "cat" && a[0] != "sha256sum" {
			filter, err := filterArgs(a[:len(a)-1])
			if err != nil {
				return nil, "", err
			}
			a = append(filter, path)
		} else if len(args) != 0 {
			return nil, "", usage
		}
	}
	a[len(a)-1] = path
	return a, path, nil
}
