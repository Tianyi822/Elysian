package cron

import (
	"context"
	"os"
	"path/filepath"
	"strings"
	"testing"
	"time"

	"elysian/server/internal/contract"
	"elysian/server/internal/seam"
)

type stubAccounts struct {
	records map[string]*seam.PasswdRecord
	err     error
}

func (s *stubAccounts) PasswdAll(_ context.Context) ([]seam.PasswdRecord, error) {
	if s.err != nil {
		return nil, s.err
	}
	out := make([]seam.PasswdRecord, 0, len(s.records))
	for _, r := range s.records {
		out = append(out, *r)
	}
	return out, nil
}

func (s *stubAccounts) PasswdByName(_ context.Context, name string) (*seam.PasswdRecord, error) {
	if s.err != nil {
		return nil, s.err
	}
	return s.records[name], nil
}

func testRootAccounts() seam.SystemAccounts {
	return &stubAccounts{
		records: map[string]*seam.PasswdRecord{
			"root": {Name: "root", UID: 0, GID: 0, Home: "/root", Shell: "/bin/sh"},
		},
	}
}

func TestHostRunnerInlineCleanEnvAndRedaction(t *testing.T) {
	t.Setenv("ELYSIAN_PANEL_LEAK_TEST", "should-not-leak")
	logPath := filepath.Join(t.TempDir(), "runs", "run-1.log")
	runner := NewHostRunner(testRootAccounts())

	job := StoredJob{
		ID:             "job-1",
		Name:           "inline-env",
		Enabled:        true,
		Schedule:       "* * * * *",
		Payload:        contract.CronPayload{Mode: "inline", Runtime: "sh", Content: "echo out:$CUSTOM_VAL\necho err:$API_SECRET >&2\necho leak:$ELYSIAN_PANEL_LEAK_TEST\necho home:$HOME user:$USER logname:$LOGNAME\nenv | sort"},
		RunAs:          "root",
		WorkingDir:     t.TempDir(),
		TimeoutSeconds: 10,
		OverlapPolicy:  "skip",
		Env: []StoredEnv{
			{Key: "CUSTOM_VAL", Value: "hello-world", Secret: false},
			{Key: "API_SECRET", Value: "sk-live-secret-9988", Secret: true},
		},
	}

	var progressBytes int64
	res := runner.Execute(context.Background(), job, "run-1", logPath, func(bytes int64, _ bool) {
		progressBytes = bytes
	})
	if res.Status != "succeeded" {
		t.Fatalf("status=%s err=%v", res.Status, res.ErrorSummary)
	}
	if res.ExitCode == nil || *res.ExitCode != 0 {
		t.Fatalf("exitCode=%v, want 0", res.ExitCode)
	}
	if res.LogTruncated {
		t.Fatal("unexpected truncation")
	}

	data, err := os.ReadFile(logPath)
	if err != nil {
		t.Fatalf("read log: %v", err)
	}
	text := string(data)
	if res.LogBytes != int64(len(data)) {
		t.Fatalf("LogBytes=%d, fileLen=%d", res.LogBytes, len(data))
	}
	_ = progressBytes

	if !strings.Contains(text, "out:hello-world") {
		t.Fatalf("missing stdout custom env: %q", text)
	}
	if !strings.Contains(text, "err:***") {
		t.Fatalf("missing redacted stderr: %q", text)
	}
	if strings.Contains(text, "sk-live-secret-9988") {
		t.Fatalf("secret leaked in log: %q", text)
	}
	if !strings.Contains(text, "leak:\n") || strings.Contains(text, "should-not-leak") {
		t.Fatalf("panel process env leaked into child: %q", text)
	}
	if !strings.Contains(text, "user:root logname:root") {
		t.Fatalf("missing base env vars: %q", text)
	}
	if strings.Contains(text, "ELYSIAN_PANEL_LEAK_TEST=") {
		t.Fatalf("env dump contains panel var: %q", text)
	}
}

func TestHostRunnerFileArgsNoShellExpansion(t *testing.T) {
	dir := t.TempDir()
	scriptPath := filepath.Join(dir, "echo-args.sh")
	markerPath := filepath.Join(dir, "pwned")
	script := "#!/bin/sh\nfor a in \"$@\"; do printf 'ARG=[%s]\\n' \"$a\"; done\n"
	if err := os.WriteFile(scriptPath, []byte(script), 0o755); err != nil {
		t.Fatalf("write script: %v", err)
	}

	logPath := filepath.Join(dir, "run.log")
	runner := NewHostRunner(testRootAccounts())

	evilArg := "hello world; touch " + markerPath + " $(id)"
	quotedArg := "it's \"quoted\" $HOME"
	job := StoredJob{
		ID:      "job-file",
		Name:    "file-args",
		Enabled: true,
		Payload: contract.CronPayload{
			Mode:     "file",
			FilePath: scriptPath,
			Args:     []string{evilArg, quotedArg},
		},
		RunAs:          "root",
		WorkingDir:     dir,
		TimeoutSeconds: 10,
	}

	res := runner.Execute(context.Background(), job, "run-file", logPath, nil)
	if res.Status != "succeeded" {
		t.Fatalf("status=%s err=%v", res.Status, res.ErrorSummary)
	}
	if _, err := os.Stat(markerPath); !os.IsNotExist(err) {
		t.Fatalf("shell injection executed! marker stat err=%v", err)
	}
	data, err := os.ReadFile(logPath)
	if err != nil {
		t.Fatalf("read log: %v", err)
	}
	text := string(data)
	if !strings.Contains(text, "ARG=["+evilArg+"]") {
		t.Fatalf("evilArg altered: %q", text)
	}
	if !strings.Contains(text, "ARG=["+quotedArg+"]") {
		t.Fatalf("quotedArg altered: %q", text)
	}
}

func TestHostRunnerFileWithInterpreter(t *testing.T) {
	dir := t.TempDir()
	scriptPath := filepath.Join(dir, "script.sh")
	if err := os.WriteFile(scriptPath, []byte("printf 'HI:%s\\n' \"$1\"\n"), 0o644); err != nil {
		t.Fatalf("write script: %v", err)
	}
	logPath := filepath.Join(dir, "run.log")
	runner := NewHostRunner(testRootAccounts())
	job := StoredJob{
		ID:             "job-interp",
		Payload:        contract.CronPayload{Mode: "file", FilePath: scriptPath, Interpreter: "sh", Args: []string{"arg with space"}},
		RunAs:          "root",
		WorkingDir:     dir,
		TimeoutSeconds: 10,
	}
	res := runner.Execute(context.Background(), job, "run-interp", logPath, nil)
	if res.Status != "succeeded" {
		t.Fatalf("status=%s err=%v", res.Status, res.ErrorSummary)
	}
	data, _ := os.ReadFile(logPath)
	if string(data) != "HI:arg with space\n" {
		t.Fatalf("unexpected log: %q", string(data))
	}
}

func TestHostRunnerKillsGrandchildProcessGroupOnCancelAndTimeout(t *testing.T) {
	cases := []struct {
		name       string
		script     string
		timeoutCtx time.Duration
		cancelAt   time.Duration
		wantStatus string
	}{
		{
			name:       "cancel kills grandchild",
			script:     "sleep 30 &\necho $! > " + "%PIDFILE%" + "\nwait\n",
			cancelAt:   150 * time.Millisecond,
			wantStatus: "cancelled",
		},
		{
			name:       "timeout kills grandchild ignoring SIGTERM",
			script:     "trap '' TERM\n(trap '' TERM; sleep 30) &\necho $! > " + "%PIDFILE%" + "\nwait\n",
			timeoutCtx: 200 * time.Millisecond,
			wantStatus: "timed_out",
		},
	}

	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			dir := t.TempDir()
			pidFile := filepath.Join(dir, "child.pid")
			logPath := filepath.Join(dir, "run.log")
			content := strings.ReplaceAll(tc.script, "%PIDFILE%", pidFile)

			runner := NewHostRunner(testRootAccounts())
			job := StoredJob{
				ID:             "job-pgid",
				Payload:        contract.CronPayload{Mode: "inline", Runtime: "sh", Content: content},
				RunAs:          "root",
				WorkingDir:     dir,
				TimeoutSeconds: 30,
			}

			ctx := context.Background()
			var cancel context.CancelFunc
			if tc.timeoutCtx > 0 {
				ctx, cancel = context.WithTimeout(ctx, tc.timeoutCtx)
				defer cancel()
			} else {
				ctx, cancel = context.WithCancel(ctx)
				time.AfterFunc(tc.cancelAt, cancel)
			}

			start := time.Now()
			res := runner.Execute(ctx, job, "run-pgid", logPath, nil)
			elapsed := time.Since(start)

			if res.Status != tc.wantStatus {
				t.Fatalf("status=%s, want %s (err=%v)", res.Status, tc.wantStatus, res.ErrorSummary)
			}
			if res.ExitCode != nil {
				t.Fatalf("expected nil exitCode on %s, got %v", tc.wantStatus, *res.ExitCode)
			}
			if elapsed > 6*time.Second {
				t.Fatalf("Execute took %v; grandchild process group was not killed promptly", elapsed)
			}

			// Verify grandchild PID is gone (allow brief kernel reap window).
			rawPID, err := os.ReadFile(pidFile)
			if err != nil {
				t.Fatalf("read child pidfile: %v", err)
			}
			pidStr := strings.TrimSpace(string(rawPID))
			if pidStr == "" {
				t.Fatal("empty grandchild pid")
			}
			deadline := time.Now().Add(2 * time.Second)
			for time.Now().Before(deadline) {
				if _, statErr := os.Stat(filepath.Join("/proc", pidStr)); os.IsNotExist(statErr) {
					return
				}
				time.Sleep(25 * time.Millisecond)
			}
			t.Fatalf("grandchild pid %s still alive in /proc after Execute returned", pidStr)
		})
	}
}

func TestHostRunnerRejectsReservedAndMissingAccount(t *testing.T) {
	logPath := filepath.Join(t.TempDir(), "run.log")
	accounts := &stubAccounts{
		records: map[string]*seam.PasswdRecord{
			"ely-agent": {Name: "ely-agent", UID: 1001, GID: 1001, Home: "/var/lib/ely-agent", Shell: "/usr/sbin/nologin"},
		},
	}
	runner := NewHostRunner(accounts)

	for _, runAs := range []string{"ely-agent", "missing-user"} {
		job := StoredJob{
			ID:             "job-bad-user",
			Payload:        contract.CronPayload{Mode: "inline", Runtime: "sh", Content: "echo hi"},
			RunAs:          runAs,
			TimeoutSeconds: 10,
		}
		res := runner.Execute(context.Background(), job, "run-bad", logPath, nil)
		if res.Status != "failed" || res.ErrorSummary == nil {
			t.Fatalf("runAs=%s expected failed status with summary, got %+v", runAs, res)
		}
	}
}

func TestHostRunnerNonZeroExitCode(t *testing.T) {
	logPath := filepath.Join(t.TempDir(), "run.log")
	runner := NewHostRunner(testRootAccounts())
	job := StoredJob{
		ID:             "job-exit",
		Payload:        contract.CronPayload{Mode: "inline", Runtime: "sh", Content: "echo oops; exit 42"},
		RunAs:          "root",
		WorkingDir:     t.TempDir(),
		TimeoutSeconds: 10,
	}
	res := runner.Execute(context.Background(), job, "run-exit", logPath, nil)
	if res.Status != "failed" {
		t.Fatalf("status=%s, want failed", res.Status)
	}
	if res.ExitCode == nil || *res.ExitCode != 42 {
		t.Fatalf("exitCode=%v, want 42", res.ExitCode)
	}
}
