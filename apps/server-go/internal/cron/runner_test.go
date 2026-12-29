package cron

import (
	"context"
	"errors"
	"os"
	"path/filepath"
	"strings"
	"testing"
	"time"

	"elysian/server/internal/contract"
	"elysian/server/internal/seam"
)

type stubAccounts struct {
	records  map[string]*seam.PasswdRecord
	err      error
	onLookup func(ctx context.Context, name string) (*seam.PasswdRecord, error)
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

func (s *stubAccounts) PasswdByName(ctx context.Context, name string) (*seam.PasswdRecord, error) {
	if s.onLookup != nil {
		return s.onLookup(ctx, name)
	}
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
	runner := NewHostRunner(testRootAccounts(), nil)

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
	runner := NewHostRunner(testRootAccounts(), nil)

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
	runner := NewHostRunner(testRootAccounts(), nil)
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

			runner := NewHostRunner(testRootAccounts(), nil)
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
			var lastState string
			for time.Now().Before(deadline) {
				statusData, statErr := os.ReadFile(filepath.Join("/proc", pidStr, "status"))
				if os.IsNotExist(statErr) {
					return
				}
				if statErr == nil {
					for _, line := range strings.Split(string(statusData), "\n") {
						if strings.HasPrefix(line, "State:") {
							lastState = strings.TrimSpace(line)
							if strings.Contains(lastState, "Z (zombie)") || strings.Contains(lastState, "X (dead)") {
								return
							}
							break
						}
					}
				}
				time.Sleep(25 * time.Millisecond)
			}
			t.Fatalf("grandchild pid %s still alive after Execute returned (%s)", pidStr, lastState)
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
	runner := NewHostRunner(accounts, nil)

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
	runner := NewHostRunner(testRootAccounts(), nil)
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

func TestHostRunnerSanitizesPasswdLookupError(t *testing.T) {
	const rawDetail = "getent failed: /etc/nsswitch.conf permission denied"
	runner := NewHostRunner(&stubAccounts{err: errors.New(rawDetail)}, nil)
	logPath := filepath.Join(t.TempDir(), "run.log")

	for _, runAs := range []string{"root", "ops"} {
		job := StoredJob{
			ID:             "job-passwd-err",
			Payload:        contract.CronPayload{Mode: "inline", Runtime: "sh", Content: "echo hi"},
			RunAs:          runAs,
			TimeoutSeconds: 10,
		}
		res := runner.Execute(context.Background(), job, "run-passwd-err", logPath, nil)
		if res.Status != "failed" {
			t.Fatalf("runAs=%s status=%s, want failed", runAs, res.Status)
		}
		if res.ErrorSummary == nil || *res.ErrorSummary != "核验执行账号失败" {
			t.Fatalf("runAs=%s unexpected summary: %v", runAs, res.ErrorSummary)
		}
		if strings.Contains(*res.ErrorSummary, "/etc/nsswitch.conf") || strings.Contains(*res.ErrorSummary, "permission denied") {
			t.Fatalf("runAs=%s leaked upstream error: %q", runAs, *res.ErrorSummary)
		}
	}
}

func TestHostRunnerContextCancelledOrTimedOutBeforeStart(t *testing.T) {
	t.Run("pre-cancelled at entry", func(t *testing.T) {
		ctx, cancel := context.WithCancel(context.Background())
		cancel()
		logPath := filepath.Join(t.TempDir(), "run.log")
		runner := NewHostRunner(testRootAccounts(), nil)
		job := StoredJob{
			ID:             "job-precancel",
			Payload:        contract.CronPayload{Mode: "inline", Runtime: "sh", Content: "echo hi"},
			RunAs:          "root",
			TimeoutSeconds: 10,
		}
		res := runner.Execute(ctx, job, "run-precancel", logPath, nil)
		if res.Status != "cancelled" || res.ExitCode != nil {
			t.Fatalf("got status=%s exit=%v, want cancelled/nil", res.Status, res.ExitCode)
		}
		if _, err := os.Stat(logPath); !os.IsNotExist(err) {
			t.Fatalf("expected no log file created before start, stat err=%v", err)
		}
	})

	t.Run("pre-expired deadline at entry", func(t *testing.T) {
		ctx, cancel := context.WithDeadline(context.Background(), time.Now().Add(-time.Second))
		defer cancel()
		logPath := filepath.Join(t.TempDir(), "run.log")
		runner := NewHostRunner(testRootAccounts(), nil)
		job := StoredJob{
			ID:             "job-pretimeout",
			Payload:        contract.CronPayload{Mode: "inline", Runtime: "sh", Content: "echo hi"},
			RunAs:          "root",
			TimeoutSeconds: 10,
		}
		res := runner.Execute(ctx, job, "run-pretimeout", logPath, nil)
		if res.Status != "timed_out" || res.ExitCode != nil {
			t.Fatalf("got status=%s exit=%v, want timed_out/nil", res.Status, res.ExitCode)
		}
	})

	t.Run("cancelled during resolveAccount", func(t *testing.T) {
		ctx, cancel := context.WithCancel(context.Background())
		accounts := &stubAccounts{
			onLookup: func(_ context.Context, _ string) (*seam.PasswdRecord, error) {
				cancel()
				return nil, errors.New("interrupted lookup")
			},
		}
		runner := NewHostRunner(accounts, nil)
		job := StoredJob{
			ID:             "job-cancel-lookup",
			Payload:        contract.CronPayload{Mode: "inline", Runtime: "sh", Content: "echo hi"},
			RunAs:          "root",
			TimeoutSeconds: 10,
		}
		res := runner.Execute(ctx, job, "run-cancel-lookup", filepath.Join(t.TempDir(), "run.log"), nil)
		if res.Status != "cancelled" || res.ExitCode != nil {
			t.Fatalf("got status=%s exit=%v err=%v, want cancelled/nil", res.Status, res.ExitCode, res.ErrorSummary)
		}
	})

	t.Run("timed out during resolveAccount", func(t *testing.T) {
		ctx, cancel := context.WithTimeout(context.Background(), 30*time.Millisecond)
		defer cancel()
		accounts := &stubAccounts{
			onLookup: func(lookupCtx context.Context, _ string) (*seam.PasswdRecord, error) {
				<-lookupCtx.Done()
				return nil, lookupCtx.Err()
			},
		}
		runner := NewHostRunner(accounts, nil)
		job := StoredJob{
			ID:             "job-timeout-lookup",
			Payload:        contract.CronPayload{Mode: "inline", Runtime: "sh", Content: "echo hi"},
			RunAs:          "root",
			TimeoutSeconds: 10,
		}
		res := runner.Execute(ctx, job, "run-timeout-lookup", filepath.Join(t.TempDir(), "run.log"), nil)
		if res.Status != "timed_out" || res.ExitCode != nil {
			t.Fatalf("got status=%s exit=%v err=%v, want timed_out/nil", res.Status, res.ExitCode, res.ErrorSummary)
		}
	})
}

func TestRunnerWaitsForGroup(t *testing.T) {
	for _, tc := range []struct {
		name, script, status string
		cancel               bool
		timeout              int
	}{
		{"后台持有管道超过原 WaitDelay", "(sleep 1.4; echo done) &\nexit 0", "succeeded", false, 10},
		{"后台独立输出", "(sleep 0.3; echo done >done) >/dev/null 2>&1 &\nexit 7", "failed", false, 10},
		{"只让后代忽略终止", "(trap '' TERM; touch ready; sleep 0.6; touch leaked) </dev/null >/dev/null 2>&1 &\nwait", "cancelled", true, 10},
		{"主进程已退出后超时", "(trap '' TERM; sleep 1.4; touch leaked) </dev/null >/dev/null 2>&1 &\nexit 0", "timed_out", false, 1},
	} {
		t.Run(tc.name, func(t *testing.T) {
			t.Parallel()
			dir := t.TempDir()
			job := newTestJob("group-job", true, "skip", time.Now())
			job.WorkingDir = dir
			job.Payload.Content = tc.script + "\n"
			job.TimeoutSeconds = tc.timeout
			ctx, cancel := context.WithCancel(t.Context())
			defer cancel()
			if tc.cancel {
				go func() {
					for ctx.Err() == nil {
						if _, err := os.Stat(filepath.Join(dir, "ready")); err == nil {
							cancel()
							return
						}
						time.Sleep(5 * time.Millisecond)
					}
				}()
			}
			r := &HostRunner{accounts: testRootAccounts(), cancelGrace: 80 * time.Millisecond, maxLogBytes: MaxRunLogBytes}
			logPath := filepath.Join(dir, "run.log")
			result := r.Execute(ctx, job, "run", logPath, nil)
			if result.Status != tc.status {
				t.Fatalf("状态 %s，预期 %s", result.Status, tc.status)
			}
			if tc.status == "succeeded" || tc.status == "failed" {
				path, code := logPath, 0
				if tc.status == "failed" {
					path = filepath.Join(dir, "done")
					code = 7
				}
				if data, err := os.ReadFile(path); err != nil || string(data) != "done\n" || result.ExitCode == nil || *result.ExitCode != code {
					t.Fatalf("后台未排空或退出码错误 %+v %q %v", result, data, err)
				}
			} else {
				time.Sleep(700 * time.Millisecond)
				if _, err := os.Stat(filepath.Join(dir, "leaked")); !os.IsNotExist(err) {
					t.Fatal("返回后仍有同组进程写文件")
				}
			}
		})
	}
}

func TestRunnerGroupLookup(t *testing.T) {
	accounts := testAccounts()
	rec := accounts.records["ops"]
	groups := []uint32{1001, 2100}
	runner := &HostRunner{accounts: accounts, groupIDs: func(_ context.Context, name string) ([]uint32, error) {
		if name != "ops" {
			t.Fatal(name)
		}
		return groups, nil
	}}
	cred, err := runner.buildCredential(t.Context(), &rec)
	if err != nil || len(cred.Groups) != 2 || cred.Groups[1] != 2100 {
		t.Fatal(cred, err)
	}
	groups = []uint32{2000}
	if _, err := runner.buildCredential(t.Context(), &rec); err == nil {
		t.Fatal("主组不符")
	}
	groups = []uint32{1001}
	delete(accounts.records, "ops")
	if _, err := runner.buildCredential(t.Context(), &rec); err == nil {
		t.Fatal("账号已删除")
	}
	runner.groupIDs = func(context.Context, string) ([]uint32, error) { return nil, errors.New("private detail") }
	if _, err := runner.buildCredential(t.Context(), &rec); err == nil || strings.Contains(err.Error(), "private detail") {
		t.Fatal(err)
	}
}
