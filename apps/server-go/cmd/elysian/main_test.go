package main

import (
	"encoding/json"
	"errors"
	"os"
	"os/exec"
	"path/filepath"
	"strings"
	"testing"

	"elysian/server/internal/paths"
)

func TestStartupFailureClosesLogs(t *testing.T) {
	dir := t.TempDir()
	blocker := filepath.Join(dir, "blocked-config")
	if err := os.WriteFile(blocker, nil, 0o600); err != nil {
		t.Fatal(err)
	}
	prevArgs, prevPaths, prevLogs := os.Args, paths.Default, paths.LogsDir
	t.Cleanup(func() { os.Args, paths.Default, paths.LogsDir = prevArgs, prevPaths, prevLogs })
	os.Args = []string{"elysian"}
	paths.LogsDir = filepath.Join(dir, "logs")
	paths.Default.PlatformLogsDir = filepath.Join(paths.LogsDir, "platform")
	paths.Default.LogsSqlite = filepath.Join(dir, "logs.sqlite")
	paths.Default.PanelCredentials = filepath.Join(blocker, "credentials.json")
	t.Setenv("ELYSIAN_DOCKER", "0")
	t.Setenv("ELYSIAN_BARE_METAL", "0")
	t.Setenv("ELYSIAN_AUTH_DEV", "0")
	if err := run(); err == nil || !strings.Contains(err.Error(), "首启凭据保障失败") {
		t.Fatalf("应在日志库打开后因凭据路径不可用而退出：%v", err)
	}
	if _, err := os.Stat(paths.Default.LogsSqlite); err != nil {
		t.Fatalf("启动失败前未打开真实日志库：%v", err)
	}
	const fdDir = "/proc/self/fd"
	fds, err := os.ReadDir(fdDir)
	if errors.Is(err, os.ErrNotExist) {
		t.Skip("检查打开的 SQLite 文件描述符需要 procfs")
	}
	if err != nil {
		t.Fatal(err)
	}
	for _, fd := range fds {
		if target, err := os.Readlink(filepath.Join(fdDir, fd.Name())); err == nil && target == paths.Default.LogsSqlite {
			t.Fatal("启动失败后仍持有日志 SQLite 文件描述符")
		}
	}
}

func TestAgentWorkerSubcommandBypassesServerAssembly(t *testing.T) {
	input, err := os.Create(filepath.Join(t.TempDir(), "input"))
	if err != nil {
		t.Fatal(err)
	}
	defer input.Close()
	output, err := os.Create(filepath.Join(t.TempDir(), "output"))
	if err != nil {
		t.Fatal(err)
	}
	defer output.Close()
	if _, err := input.WriteString("{\"version\":1,\"generation\":\"test-generation\",\"type\":\"hello\"}\n{\"version\":1,\"generation\":\"test-generation\",\"type\":\"shutdown\"}\n"); err != nil {
		t.Fatal(err)
	}
	if _, err := input.Seek(0, 0); err != nil {
		t.Fatal(err)
	}
	previousArgs, previousIn, previousOut := os.Args, os.Stdin, os.Stdout
	os.Args, os.Stdin, os.Stdout = []string{"elysian", "__agent-worker"}, input, output
	t.Cleanup(func() { os.Args, os.Stdin, os.Stdout = previousArgs, previousIn, previousOut })
	// 普通面板启动会拒绝该环境；Worker 在配置与凭据装配之前分发。
	t.Setenv("ELYSIAN_DOCKER", "1")
	t.Setenv("ELYSIAN_BARE_METAL", "1")
	if err := run(); err != nil {
		t.Fatal(err)
	}
	raw, err := os.ReadFile(output.Name())
	if err != nil {
		t.Fatal(err)
	}
	if !strings.Contains(string(raw), `"type":"ready"`) || strings.Contains(string(raw), "初始密码") {
		t.Fatalf("Worker stdout 应只有协议：%s", raw)
	}
}

func TestIsElyInvocationExactMatch(t *testing.T) {
	// busybox 式 argv0 分发：basename 必须精确等于 ely，改名副本不误入 CLI 菜单。
	cases := []struct {
		argv0 string
		want  bool
	}{
		{"/usr/local/bin/ely", true},
		{"/opt/elysian/current/elysian", false},
		{"/usr/local/bin/elysian", false},
		{"/usr/local/bin/myely", false},
		{"ely-copy", false},
		{"/usr/local/bin/ely.copy", false},
		{"", false},
	}
	for _, c := range cases {
		if got := isElyInvocation(c.argv0); got != c.want {
			t.Errorf("isElyInvocation(%q) = %v，期望 %v", c.argv0, got, c.want)
		}
	}
}

func TestElyAliasDispatchesBeforeServerAssembly(t *testing.T) {
	// ely 分发位于 config.Load 之前：互斥运行模式同时设置也不影响 ely 自身语义。
	t.Setenv("ELYSIAN_DOCKER", "1")
	t.Setenv("ELYSIAN_BARE_METAL", "1")
	outFile := filepath.Join(t.TempDir(), "out")
	f, err := os.Create(outFile)
	if err != nil {
		t.Fatal(err)
	}
	defer f.Close()
	previousArgs, previousStdout := os.Args, os.Stdout
	os.Args, os.Stdout = []string{"/usr/local/bin/ely", "--version"}, f
	t.Cleanup(func() { os.Args, os.Stdout = previousArgs, previousStdout })
	if err := run(); err != nil {
		t.Fatalf("ely --version 应成功退出：%v", err)
	}
	raw, err := os.ReadFile(outFile)
	if err != nil {
		t.Fatal(err)
	}
	if !strings.Contains(string(raw), "Elysian CLI（ely）") || !strings.Contains(string(raw), "版本：") {
		t.Fatalf("ely --version 应打印 CLI 版本：%s", raw)
	}
}

func TestElyAliasUnknownArgReturnsExitCode(t *testing.T) {
	t.Setenv("ELYSIAN_DOCKER", "1")
	t.Setenv("ELYSIAN_BARE_METAL", "1")
	outFile := filepath.Join(t.TempDir(), "out")
	f, err := os.Create(outFile)
	if err != nil {
		t.Fatal(err)
	}
	defer f.Close()
	errFile := filepath.Join(t.TempDir(), "err")
	ef, err := os.Create(errFile)
	if err != nil {
		t.Fatal(err)
	}
	defer ef.Close()
	previousArgs, previousStdout, previousStderr := os.Args, os.Stdout, os.Stderr
	os.Stdout, os.Stderr = f, ef
	t.Cleanup(func() { os.Args, os.Stdout, os.Stderr = previousArgs, previousStdout, previousStderr })
	for _, args := range [][]string{
		{"unknown-command"}, {"agent"}, {"agent", "--help"}, {"help", "agent"}, {"agent-exec-supervisor"}, {"__agent-worker"},
	} {
		os.Args = append([]string{"/usr/local/bin/ely"}, args...)
		err := run()
		var ec exitError
		if !errors.As(err, &ec) || ec.code != 2 {
			t.Fatalf("%v 应以退出码 2 拒绝：%v", args, err)
		}
	}
	raw, err := os.ReadFile(errFile)
	if err != nil {
		t.Fatal(err)
	}
	if !strings.Contains(string(raw), "用法") || strings.Contains(string(raw), "Agent 终端") {
		t.Fatalf("错误帮助应只列出现有命令：%s", raw)
	}
}

func envWithoutHome(extra ...string) []string {
	var out []string
	for _, kv := range os.Environ() {
		if strings.HasPrefix(kv, "HOME=") {
			continue
		}
		out = append(out, kv)
	}
	return append(out, extra...)
}

func TestReleaseInfoRunsWithoutHomeAndServerFailsCleanly(t *testing.T) {
	switch os.Getenv("ELYSIAN_TEST_UNSET_HOME_MODE") {
	case "release-info":
		os.Args = []string{"elysian", "release-info"}
		if err := run(); err != nil {
			t.Fatalf("无 HOME 时 release-info 应成功：%v", err)
		}
		return
	case "server":
		os.Args = []string{"elysian"}
		err := run()
		if err == nil || !strings.Contains(err.Error(), "无法解析用户主目录") {
			t.Fatalf("无 HOME 启动主服务应明确报错：%v", err)
		}
		return
	}

	exe, err := os.Executable()
	if err != nil {
		t.Fatal(err)
	}

	releaseCmd := exec.Command(exe, "-test.run=^TestReleaseInfoRunsWithoutHomeAndServerFailsCleanly$")
	releaseCmd.Env = envWithoutHome("ELYSIAN_TEST_UNSET_HOME_MODE=release-info")
	releaseOut, err := releaseCmd.CombinedOutput()
	if err != nil {
		t.Fatalf("无 HOME 执行 release-info 失败：%v\n%s", err, releaseOut)
	}
	var payload map[string]string
	foundJSON := false
	for _, line := range strings.Split(string(releaseOut), "\n") {
		line = strings.TrimSpace(line)
		if strings.HasPrefix(line, "{") && json.Unmarshal([]byte(line), &payload) == nil && payload["runtime"] == "go" {
			foundJSON = true
			break
		}
	}
	if !foundJSON {
		t.Fatalf("无 HOME 执行 release-info 未输出合法 JSON：%s", releaseOut)
	}

	serverCmd := exec.Command(exe, "-test.run=^TestReleaseInfoRunsWithoutHomeAndServerFailsCleanly$")
	serverCmd.Env = envWithoutHome("ELYSIAN_TEST_UNSET_HOME_MODE=server")
	serverOut, err := serverCmd.CombinedOutput()
	if err != nil {
		t.Fatalf("无 HOME 主服务断言失败：%v\n%s", err, serverOut)
	}
	if strings.Contains(string(serverOut), "panic:") {
		t.Fatalf("无 HOME 时不得触发 init panic：%s", serverOut)
	}
}
