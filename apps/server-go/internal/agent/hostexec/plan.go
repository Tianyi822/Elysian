// Package hostexec plans and runs bounded, non-interactive Linux operations.
package hostexec

import (
	"context"
	"crypto/sha256"
	"encoding/json"
	"errors"
	"fmt"
	"os"
	"path/filepath"
	"regexp"
	"slices"
	"strings"
	"syscall"
	"unicode/utf8"

	"mvdan.cc/sh/v3/syntax"
)

const Account = "ely-agent"
const outputRoot = "/var/lib/ely-agent"
const inputRoot = outputRoot + "/input"
const MaxContent = 16384

type Request struct {
	Command     string   `json:"command,omitempty"`
	Script      string   `json:"script,omitempty"`
	Interpreter string   `json:"interpreter,omitempty"`
	Args        []string `json:"args,omitempty"`
	ReadDir     string   `json:"readDir,omitempty"`
	OutputFile  string   `json:"outputFile,omitempty"`
	Background  bool     `json:"background,omitempty"`
}
type Plan struct {
	Request
	Action         string   `json:"action"`
	User           string   `json:"user"`
	Target         string   `json:"target"`
	Impact         string   `json:"impact"`
	ReadOnly       bool     `json:"readOnly"`
	Argv           []string `json:"argv"`
	Identity       string   `json:"identity"`
	Filter         []string `json:"filter,omitempty"`
	FilterIdentity string   `json:"filterIdentity,omitempty"`
	Directory      string   `json:"directory,omitempty"`
	PackageSHA256  string   `json:"packageSha256,omitempty"`
	Before         string   `json:"before,omitempty"`
	After          string   `json:"after,omitempty"`
	Digest         string   `json:"digest"`
}
type Approval struct {
	User      string `json:"user"`
	Session   string `json:"session"`
	Epoch     string `json:"epoch"`
	ExpiresAt string `json:"expiresAt"`
	Digest    string `json:"digest"`
}

var errScope = errors.New("终端操作范围不可验证，请使用面板工具或提交受限脚本")
var outputPath = regexp.MustCompile("^/var/lib/ely-agent/[a-zA-Z0-9_-]{1,64}([.][a-zA-Z0-9_-]+)?$")
var unit = regexp.MustCompile("^[a-zA-Z0-9_][a-zA-Z0-9_.@:-]*[.]service$")

func parseCommand(command string) (argv, filter []string, path string, err error) {
	f, err := syntax.NewParser().Parse(strings.NewReader(command), "")
	if err != nil || len(f.Stmts) != 1 {
		return nil, nil, "", errScope
	}
	st := f.Stmts[0]
	if pipe, ok := st.Cmd.(*syntax.BinaryCmd); ok {
		if pipe.Op != syntax.Pipe || st.Background || st.Negated || st.Coprocess || len(st.Redirs) != 0 || len(pipe.X.Redirs) != 0 || len(pipe.Y.Redirs) != 0 {
			return nil, nil, "", errScope
		}
		filter, _, err = staticCall(pipe.Y)
		if err != nil {
			return nil, nil, "", err
		}
		st = pipe.X
	}
	argv, path, err = staticCall(st)
	return
}

func staticCall(st *syntax.Stmt) ([]string, string, error) {
	call, ok := st.Cmd.(*syntax.CallExpr)
	if !ok || st.Background || st.Negated || st.Coprocess || len(call.Assigns) != 0 || len(call.Args) == 0 || len(st.Redirs) > 1 {
		return nil, "", errScope
	}
	var argv []string
	for _, word := range call.Args {
		if len(word.Parts) != 1 {
			return nil, "", errScope
		}
		switch part := word.Parts[0].(type) {
		case *syntax.Lit:
			if strings.ContainsAny(part.Value, "\\*?[]{}~") {
				return nil, "", errScope
			}
			argv = append(argv, part.Value)
		case *syntax.SglQuoted:
			if part.Dollar {
				return nil, "", errScope
			}
			argv = append(argv, part.Value)
		case *syntax.DblQuoted:
			if part.Dollar || len(part.Parts) != 1 {
				return nil, "", errScope
			}
			text, ok := part.Parts[0].(*syntax.Lit)
			if !ok || strings.Contains(text.Value, "\\") {
				return nil, "", errScope
			}
			argv = append(argv, text.Value)
		default:
			return nil, "", errScope
		}
	}
	var path string
	if len(st.Redirs) == 1 {
		redir := st.Redirs[0]
		if redir.N != nil || redir.Op != syntax.RdrOut || redir.Word.Lit() == "" {
			return nil, "", errScope
		}
		path = redir.Word.Lit()
	}
	return argv, path, nil
}

func classify(r Request) (Plan, error) {
	p := Plan{Request: r, User: Account, Target: "宿主机", Action: "query", Impact: "只读查询", ReadOnly: true}
	raw, _ := json.Marshal(r)
	if len(raw) > MaxContent || strings.Contains(string(raw), "\\u0000") {
		return p, errScope
	}
	if r.Script != "" {
		if r.Command != "" || len(r.Args) > 64 {
			return p, errScope
		}
		switch r.Interpreter {
		case "bash":
			p.Argv = []string{"/usr/bin/bash", "--noprofile", "--norc", "-s", "--"}
		case "python":
			p.Argv = []string{"/usr/bin/python3", "-I", "-B", "-"}
		case "node":
			p.Argv = []string{"/usr/bin/node", "--openssl-config=/dev/null", "-"}
		default:
			return p, errors.New("脚本需指定 bash、python 或 node")
		}
		p.Argv = append(p.Argv, r.Args...)
		p.Action, p.ReadOnly, p.Impact = "script", false, "隔离运行，仅读取运行库及公开系统信息，禁止联网或直接写入"
		if r.ReadDir != "" {
			if r.ReadDir != inputRoot {
				return p, errScope
			}
			p.Impact += "。额外只读目录为 " + inputRoot
		}
		if r.OutputFile != "" {
			if r.Background || !outputPath.MatchString(r.OutputFile) || r.OutputFile == inputRoot {
				return p, errScope
			}
			p.Target = r.OutputFile
			p.Impact += "。成功后面板以 root 新建指定文件，写入标准输出（最多 64 KiB，权限 0600），不覆盖已有文件"
		}
		return p, nil
	}
	if r.Command == "" || r.Interpreter != "" || len(r.Args) > 0 || r.OutputFile != "" || r.ReadDir != "" {
		return p, errors.New("请提供完整命令或脚本及解释器")
	}
	a, filter, path, err := parseCommand(r.Command)
	if err != nil {
		return p, err
	}
	p.Argv = a
	if filter != nil {
		p.Filter, err = filterArgs(filter)
		if err != nil {
			return p, err
		}
		p.Filter[0] = "/usr/bin/" + filter[0]
	}
	if path != "" || a[0] == "chmod" {
		if path == inputRoot || (a[0] == "chmod" && len(a) == 3 && a[2] == inputRoot) {
			return p, errScope
		}
		if r.Background || filter != nil {
			return p, errScope
		}
		p.User, p.ReadOnly = "root", false
		switch {
		case path != "" && len(a) == 2 && a[0] == "echo" && !strings.HasPrefix(a[1], "-") && (outputPath.MatchString(path) || path == "/etc/motd"):
			p.Action, p.Target, p.After, p.Impact = "replace", path, a[1]+"\n", "原子替换文件内容"
		case path == "" && len(a) == 3 && a[0] == "chmod" && outputPath.MatchString(a[2]) && slices.Contains([]string{"600", "640", "644"}, a[1]):
			p.Action, p.Target, p.After, p.Impact = "chmod", a[2], a[1], "变更文件权限"
		default:
			return p, errScope
		}
		return p, nil
	}
	if a[0] == "apt-get" {
		if filter != nil {
			return p, errScope
		}
		return packagePlan(p)
	}
	if a[0] == "systemctl" && len(a) > 1 && slices.Contains([]string{"start", "stop", "restart"}, a[1]) {
		if filter != nil || r.Background || len(a) != 3 || !slices.Contains([]string{"nginx.service", "caddy.service", "cron.service", "rsyslog.service"}, a[2]) {
			return p, errScope
		}
		p.Action, p.ReadOnly, p.User, p.Target, p.Impact = "service", false, "root", a[2], "服务可用性可能受影响"
		a[0] = "/usr/bin/systemctl"
		return p, nil
	}
	return queryPlan(p)
}

func directoryIdentity(path string) (string, error) {
	info, err := os.Lstat(path)
	if err != nil {
		return "", err
	}
	return trustedDirectory(info)
}
func trustedDirectory(info os.FileInfo) (string, error) {
	st := info.Sys().(*syscall.Stat_t)
	if !info.IsDir() || st.Uid != 0 || info.Mode().Perm()&0022 != 0 {
		return "", errScope
	}
	return fmt.Sprintf("%d:%d", st.Dev, st.Ino), nil
}
func programIdentity(argv []string) (string, error) {
	id, err := fileIdentity(argv[0])
	if os.IsNotExist(err) && argv[0] == "/usr/bin/ip" {
		argv[0] = "/usr/sbin/ip"
		id, err = fileIdentity(argv[0])
	}
	if os.IsNotExist(err) {
		return "", fmt.Errorf("宿主机未安装 %s，命令不可用", filepath.Base(argv[0]))
	}
	return id, err
}
func fileIdentity(path string) (string, error) {
	info, err := os.Stat(path)
	if err != nil {
		return "", err
	}
	return trustedFile(info)
}
func trustedFile(info os.FileInfo) (string, error) {
	stat := info.Sys().(*syscall.Stat_t)
	if !info.Mode().IsRegular() || stat.Uid != 0 || info.Mode().Perm()&0022 != 0 {
		return "", errScope
	}
	return fmt.Sprintf("%d:%d:%d:%d:%d", stat.Dev, stat.Ino, info.Size(), info.ModTime().UnixNano(), info.Mode()), nil
}

func Prepare(ctx context.Context, raw []byte) (Plan, error) {
	var r Request
	if err := json.Unmarshal(raw, &r); err != nil {
		return Plan{}, err
	}
	return prepareRequest(ctx, r)
}

func prepareRequest(ctx context.Context, r Request) (Plan, error) {
	p, err := classify(r)
	if err != nil {
		return p, err
	}
	switch p.Action {
	case "replace", "chmod":
		p.Directory, err = directoryIdentity(filepath.Dir(p.Target))
		if err != nil {
			return p, err
		}
		p.Identity, err = fileIdentity(p.Target)
		if os.IsNotExist(err) && p.Action == "replace" && outputPath.MatchString(p.Target) {
			p.Identity, err = "new", nil
		} else if err == nil {
			info, e := os.Lstat(p.Target)
			if e != nil || !info.Mode().IsRegular() || info.Size() > MaxContent || info.Sys().(*syscall.Stat_t).Nlink != 1 {
				return p, errScope
			}
			if p.Action == "chmod" {
				p.Before = fmt.Sprintf("%o", info.Mode().Perm())
			} else {
				data, e := os.ReadFile(p.Target)
				if e != nil || !utf8.Valid(data) {
					return p, errScope
				}
				p.Before = string(data)
			}
		}
	default:
		p.Identity, err = programIdentity(p.Argv)
		if err == nil && len(p.Filter) != 0 {
			p.FilterIdentity, err = programIdentity(p.Filter)
		}
		if err == nil && p.ReadDir != "" {
			id, e := directoryIdentity(p.ReadDir)
			if e != nil {
				return p, e
			}
			p.Identity += "/input/" + id
		}
		if err == nil && p.OutputFile != "" {
			id, e := directoryIdentity(outputRoot)
			if e != nil {
				return p, e
			}
			p.Directory = id
			if _, e := os.Lstat(p.OutputFile); !os.IsNotExist(e) {
				return p, errors.New("输出文件必须是未使用的新路径")
			}
		}
		if err == nil && p.Action == "service" {
			err = bindUnit(ctx, &p)
		}
		if err == nil && p.Action == "package" {
			err = bindPackage(ctx, &p)
		}
	}
	if err != nil {
		return p, err
	}
	canonical, _ := json.Marshal(p)
	p.Digest = fmt.Sprintf("%x", sha256.Sum256(canonical))
	return p, nil
}
