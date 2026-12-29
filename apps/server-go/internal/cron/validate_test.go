package cron

import (
	"context"
	"errors"
	"os"
	"path/filepath"
	"strings"
	"testing"

	"elysian/server/internal/contract"
	"elysian/server/internal/seam"
)

type fakeSystemAccounts struct {
	records map[string]seam.PasswdRecord
	err     error
}

func (f fakeSystemAccounts) PasswdAll(context.Context) ([]seam.PasswdRecord, error) {
	if f.err != nil {
		return nil, f.err
	}
	out := make([]seam.PasswdRecord, 0, len(f.records))
	for _, r := range f.records {
		out = append(out, r)
	}
	return out, nil
}

func (f fakeSystemAccounts) PasswdByName(_ context.Context, name string) (*seam.PasswdRecord, error) {
	if f.err != nil {
		return nil, f.err
	}
	r, ok := f.records[name]
	if !ok {
		return nil, nil
	}
	copyRec := r
	return &copyRec, nil
}

func testAccounts() fakeSystemAccounts {
	return fakeSystemAccounts{
		records: map[string]seam.PasswdRecord{
			"root":           {Name: "root", UID: 0, GID: 0, Home: "/root", Shell: "/bin/bash"},
			"ops":            {Name: "ops", UID: 1001, GID: 1001, Home: "/home/ops", Shell: "/bin/bash"},
			"nobody":         {Name: "nobody", UID: 65534, GID: 65534, Home: "/nonexistent", Shell: "/usr/sbin/nologin"},
			"www-data":       {Name: "www-data", UID: 33, GID: 33, Home: "/var/www", Shell: "/usr/sbin/nologin"},
			"ely-agent":      {Name: "ely-agent", UID: 997, GID: 997, Home: "/nonexistent", Shell: "/usr/sbin/nologin"},
			"elysian-sqlite": {Name: "elysian-sqlite", UID: 2001, GID: 2001, Home: "/home/elysian-sqlite", Shell: "/usr/sbin/nologin"},
			"elysian":        {Name: "elysian", UID: 998, GID: 998, Home: "/var/lib/elysian", Shell: "/usr/sbin/nologin"},
		},
	}
}

func fakeLookupBin(name string) (string, error) {
	switch name {
	case "bash", "sh", "python3":
		return "/usr/bin/" + name, nil
	default:
		return "", errors.New("executable file not found")
	}
}

func intPtr(v int) *int    { return &v }
func boolPtr(v bool) *bool { return &v }

func baseInlineInput() JobMutationInput {
	return JobMutationInput{
		Name:     "每日清理",
		Enabled:  boolPtr(true),
		Schedule: "0 3 * * *",
		Payload: contract.CronPayload{
			Mode:    "inline",
			Runtime: "bash",
			Content: "echo ok",
		},
	}
}

func TestValidateJobInputDefaultsAndSuccess(t *testing.T) {
	got, err := ValidateJobInput(context.Background(), baseInlineInput(), nil, testAccounts(), fakeLookupBin)
	if err != nil {
		t.Fatalf("unexpected error: %v", err)
	}
	if got.RunAs != "root" {
		t.Fatalf("default runAs = %q, want root", got.RunAs)
	}
	if got.TimeoutSeconds != 600 {
		t.Fatalf("default timeoutSeconds = %d, want 600", got.TimeoutSeconds)
	}
	if got.OverlapPolicy != "skip" {
		t.Fatalf("default overlapPolicy = %q, want skip", got.OverlapPolicy)
	}
	if got.Env == nil || len(got.Env) != 0 {
		t.Fatalf("expected non-nil empty env slice, got %#v", got.Env)
	}
}

func TestValidateJobInputPayloadAndBounds(t *testing.T) {
	scriptPath := filepath.Join(t.TempDir(), "run.sh")
	if err := os.WriteFile(scriptPath, []byte("#!/bin/sh\necho hi\n"), 0o755); err != nil {
		t.Fatal(err)
	}
	nonExecPath := filepath.Join(t.TempDir(), "plain.sh")
	if err := os.WriteFile(nonExecPath, []byte("echo hi\n"), 0o644); err != nil {
		t.Fatal(err)
	}

	t.Run("valid file mode with interpreter", func(t *testing.T) {
		in := baseInlineInput()
		in.Payload = contract.CronPayload{
			Mode:        "file",
			FilePath:    nonExecPath,
			Interpreter: "sh",
			Args:        []string{"--dry-run"},
		}
		got, err := ValidateJobInput(context.Background(), in, nil, testAccounts(), fakeLookupBin)
		if err != nil {
			t.Fatalf("unexpected error: %v", err)
		}
		if got.Payload.FilePath != nonExecPath || got.Payload.Interpreter != "sh" {
			t.Fatalf("unexpected payload: %+v", got.Payload)
		}
	})

	t.Run("valid executable file mode without interpreter", func(t *testing.T) {
		in := baseInlineInput()
		in.Payload = contract.CronPayload{
			Mode:     "file",
			FilePath: scriptPath,
		}
		got, err := ValidateJobInput(context.Background(), in, nil, testAccounts(), fakeLookupBin)
		if err != nil {
			t.Fatalf("unexpected error: %v", err)
		}
		if got.Payload.Args == nil {
			t.Fatal("expected non-nil args slice for file mode")
		}
	})

	tooManyArgs := make([]string, 65)
	for i := range tooManyArgs {
		tooManyArgs[i] = "a"
	}

	cases := []struct {
		name   string
		mutate func(*JobMutationInput)
	}{
		{"empty name", func(in *JobMutationInput) { in.Name = "   " }},
		{"name over 80 runes", func(in *JobMutationInput) { in.Name = strings.Repeat("任", 81) }},
		{"desc over 500 runes", func(in *JobMutationInput) { in.Description = strings.Repeat("说", 501) }},
		{"invalid schedule", func(in *JobMutationInput) { in.Schedule = "0 0 31 2 *" }},
		{"inline with filePath", func(in *JobMutationInput) { in.Payload.FilePath = scriptPath }},
		{"inline with args", func(in *JobMutationInput) { in.Payload.Args = []string{"x"} }},
		{"inline with interpreter", func(in *JobMutationInput) { in.Payload.Interpreter = "sh" }},
		{"inline missing runtime", func(in *JobMutationInput) { in.Payload.Runtime = "" }},
		{"inline unavailable runtime", func(in *JobMutationInput) { in.Payload.Runtime = "node" }},
		{"inline empty content", func(in *JobMutationInput) { in.Payload.Content = "  \n" }},
		{"inline content over 64 KiB", func(in *JobMutationInput) { in.Payload.Content = strings.Repeat("x", 64*1024+1) }},
		{"file with content", func(in *JobMutationInput) {
			in.Payload = contract.CronPayload{Mode: "file", FilePath: scriptPath, Content: "echo bad"}
		}},
		{"file with runtime", func(in *JobMutationInput) {
			in.Payload = contract.CronPayload{Mode: "file", FilePath: scriptPath, Runtime: "bash"}
		}},
		{"file relative path", func(in *JobMutationInput) {
			in.Payload = contract.CronPayload{Mode: "file", FilePath: "relative/run.sh"}
		}},
		{"file path with nul", func(in *JobMutationInput) {
			in.Payload = contract.CronPayload{Mode: "file", FilePath: "/tmp/a\x00b.sh"}
		}},
		{"file path with newline", func(in *JobMutationInput) {
			in.Payload = contract.CronPayload{Mode: "file", FilePath: "/tmp/a\nb.sh"}
		}},
		{"file non-exec without interpreter", func(in *JobMutationInput) {
			in.Payload = contract.CronPayload{Mode: "file", FilePath: nonExecPath}
		}},
		{"file missing", func(in *JobMutationInput) {
			in.Payload = contract.CronPayload{Mode: "file", FilePath: filepath.Join(t.TempDir(), "missing.sh")}
		}},
		{"file args over 64", func(in *JobMutationInput) {
			in.Payload = contract.CronPayload{Mode: "file", FilePath: scriptPath, Args: tooManyArgs}
		}},
		{"file arg over 4 KiB", func(in *JobMutationInput) {
			in.Payload = contract.CronPayload{Mode: "file", FilePath: scriptPath, Args: []string{strings.Repeat("a", 4097)}}
		}},
		{"timeout below 5", func(in *JobMutationInput) { in.TimeoutSeconds = intPtr(4) }},
		{"timeout above 86400", func(in *JobMutationInput) { in.TimeoutSeconds = intPtr(86401) }},
		{"invalid overlapPolicy", func(in *JobMutationInput) { in.OverlapPolicy = "queue" }},
		{"relative workingDir", func(in *JobMutationInput) { in.WorkingDir = "tmp/work" }},
		{"invalid mode", func(in *JobMutationInput) { in.Payload.Mode = "docker" }},
	}

	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			in := baseInlineInput()
			tc.mutate(&in)
			if _, err := ValidateJobInput(context.Background(), in, nil, testAccounts(), fakeLookupBin); err == nil {
				t.Fatalf("expected error for %s, got nil", tc.name)
			}
		})
	}
}

func TestValidateJobInputRunAs(t *testing.T) {
	t.Run("regular UID 1001 allowed", func(t *testing.T) {
		in := baseInlineInput()
		in.RunAs = "ops"
		got, err := ValidateJobInput(context.Background(), in, nil, testAccounts(), fakeLookupBin)
		if err != nil {
			t.Fatalf("unexpected error: %v", err)
		}
		if got.RunAs != "ops" {
			t.Fatalf("got runAs %q, want ops", got.RunAs)
		}
	})

	for _, user := range []string{"ely-agent", "elysian-sqlite", "elysian", "www-data", "nobody", "missing-user"} {
		t.Run("reject "+user, func(t *testing.T) {
			in := baseInlineInput()
			in.RunAs = user
			if _, err := ValidateJobInput(context.Background(), in, nil, testAccounts(), fakeLookupBin); err == nil {
				t.Fatalf("expected error for runAs=%q", user)
			}
		})
	}

	t.Run("reject bare-metal elysian with trailing slash home", func(t *testing.T) {
		accounts := testAccounts()
		accounts.records["elysian"] = seam.PasswdRecord{
			Name:  "elysian",
			UID:   1005,
			GID:   1005,
			Home:  "/var/lib/elysian/",
			Shell: "/bin/bash",
		}
		in := baseInlineInput()
		in.RunAs = "elysian"
		if _, err := ValidateJobInput(context.Background(), in, nil, accounts, fakeLookupBin); err == nil {
			t.Fatal("expected bare-metal elysian with trailing slash home to be rejected")
		}
		runner := NewHostRunner(accounts, nil).(*HostRunner)
		if _, err := runner.resolveAccount(context.Background(), "elysian"); err == nil {
			t.Fatal("expected HostRunner.resolveAccount to reject bare-metal elysian with trailing slash home")
		}
	})
}

func TestValidateJobInputEnvAndSecretSemantics(t *testing.T) {
	t.Run("invalid env key rejected", func(t *testing.T) {
		in := baseInlineInput()
		in.Env = []contract.CronEnvInput{{Key: "1BAD", Value: "v", Secret: false}}
		if _, err := ValidateJobInput(context.Background(), in, nil, testAccounts(), fakeLookupBin); err == nil {
			t.Fatal("expected error for invalid env key")
		}
	})

	t.Run("protected runtime env keys rejected", func(t *testing.T) {
		for _, key := range []string{
			"HOME", "USER", "LOGNAME",
			"LD_PRELOAD", "LD_LIBRARY_PATH", "LD_AUDIT",
			"BASH_ENV", "ENV", "NODE_OPTIONS",
			"PYTHONPATH", "PYTHONSTARTUP",
		} {
			in := baseInlineInput()
			in.Env = []contract.CronEnvInput{{Key: key, Value: "override", Secret: false}}
			if _, err := ValidateJobInput(context.Background(), in, nil, testAccounts(), fakeLookupBin); err == nil {
				t.Fatalf("expected protected env key %s to be rejected", key)
			}
		}
	})

	t.Run("create rejects replace env action", func(t *testing.T) {
		in := baseInlineInput()
		in.Env = []contract.CronEnvInput{{Key: "API_TOKEN", Value: "val-1234", Secret: true, Action: "replace"}}
		if _, err := ValidateJobInput(context.Background(), in, nil, testAccounts(), fakeLookupBin); err == nil {
			t.Fatal("expected replace action on create to be rejected")
		}
	})

	t.Run("agent cannot submit secret env on create", func(t *testing.T) {
		in := baseInlineInput()
		in.ForAgent = true
		in.Env = []contract.CronEnvInput{{Key: "API_TOKEN", Value: "secret-1234", Secret: true}}
		if _, err := ValidateJobInput(context.Background(), in, nil, testAccounts(), fakeLookupBin); err == nil {
			t.Fatal("expected error when agent submits secret env")
		}
	})

	existing := &StoredJob{
		ID:      "job-1",
		Enabled: true,
		Env: []StoredEnv{
			{Key: "API_TOKEN", Value: "orig-secret-value", Secret: true},
			{Key: "DB_PASS", Value: "old-pass-value", Secret: true},
			{Key: "OLD_PLAIN", Value: "plain", Secret: false},
			{Key: "REMOVE_ME", Value: "drop-me-secret", Secret: true},
		},
	}

	t.Run("已有敏感键即使提交了新值也必须明确动作", func(t *testing.T) {
		in := baseInlineInput()
		in.Env = []contract.CronEnvInput{{Key: "API_TOKEN", Secret: true, Value: "changed"}}
		if _, err := ValidateJobInput(context.Background(), in, existing, testAccounts(), fakeLookupBin); err == nil {
			t.Fatal("缺少 replace 不得覆盖已有敏感值")
		}
	})

	t.Run("web update keep replace remove semantics", func(t *testing.T) {
		in := baseInlineInput()
		in.Env = []contract.CronEnvInput{
			{Key: "API_TOKEN", Secret: true, Action: "keep"},
			{Key: "DB_PASS", Value: "new-pass-value", Secret: true, Action: "replace"},
			{Key: "REMOVE_ME", Secret: true, Action: "remove"},
			{Key: "NEW_PLAIN", Value: "hello", Secret: false},
		}
		got, err := ValidateJobInput(context.Background(), in, existing, testAccounts(), fakeLookupBin)
		if err != nil {
			t.Fatalf("unexpected error: %v", err)
		}
		byKey := map[string]StoredEnv{}
		for _, e := range got.Env {
			byKey[e.Key] = e
		}
		if len(byKey) != 3 {
			t.Fatalf("expected 3 env entries, got %+v", got.Env)
		}
		if e := byKey["API_TOKEN"]; !e.Secret || e.Value != "orig-secret-value" {
			t.Fatalf("API_TOKEN not kept: %+v", e)
		}
		if e := byKey["DB_PASS"]; !e.Secret || e.Value != "new-pass-value" {
			t.Fatalf("DB_PASS not replaced: %+v", e)
		}
		if _, exists := byKey["REMOVE_ME"]; exists {
			t.Fatalf("REMOVE_ME should have been removed: %+v", got.Env)
		}
		if e := byKey["NEW_PLAIN"]; e.Secret || e.Value != "hello" {
			t.Fatalf("NEW_PLAIN unexpected: %+v", e)
		}
	})

	t.Run("agent update preserves existing secrets and rejects touching them", func(t *testing.T) {
		in := baseInlineInput()
		in.ForAgent = true
		in.Env = []contract.CronEnvInput{
			{Key: "NEW_PLAIN", Value: "world", Secret: false},
		}
		got, err := ValidateJobInput(context.Background(), in, existing, testAccounts(), fakeLookupBin)
		if err != nil {
			t.Fatalf("unexpected error: %v", err)
		}
		byKey := map[string]StoredEnv{}
		for _, e := range got.Env {
			byKey[e.Key] = e
		}
		if byKey["API_TOKEN"].Value != "orig-secret-value" || !byKey["API_TOKEN"].Secret {
			t.Fatalf("expected API_TOKEN preserved, got %+v", byKey["API_TOKEN"])
		}
		if byKey["DB_PASS"].Value != "old-pass-value" || byKey["REMOVE_ME"].Value != "drop-me-secret" {
			t.Fatalf("expected all existing secrets preserved, got %+v", got.Env)
		}

		// Attempting to overwrite existing secret as plaintext must fail for agent.
		in.Env = []contract.CronEnvInput{{Key: "API_TOKEN", Value: "override", Secret: false}}
		if _, err := ValidateJobInput(context.Background(), in, existing, testAccounts(), fakeLookupBin); err == nil {
			t.Fatal("expected error when agent tries to overwrite existing secret env")
		}
	})

	t.Run("web update rejects silent secret to plaintext downgrade", func(t *testing.T) {
		for _, action := range []string{"", "replace"} {
			in := baseInlineInput()
			in.Env = []contract.CronEnvInput{{Key: "API_TOKEN", Value: "downgraded", Secret: false, Action: action}}
			if _, err := ValidateJobInput(context.Background(), in, existing, testAccounts(), fakeLookupBin); err == nil {
				t.Fatalf("expected silent secret-to-plaintext downgrade (action=%q) to be rejected", action)
			}
		}
	})
}

func TestUpdatedJobRejectsNewEmptySecret(t *testing.T) {
	if _, err := validateEnv([]contract.CronEnvInput{{Key: "NEW", Secret: true}}, &StoredJob{}, false); err == nil {
		t.Fatal("新增空密钥应拒绝")
	}
}
