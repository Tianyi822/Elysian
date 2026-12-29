package cron

import (
	"bytes"
	"context"
	"crypto/sha256"
	"encoding/hex"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"net/http"
	"net/http/httptest"
	"os"
	"path/filepath"
	"reflect"
	"strings"
	"sync"
	"testing"
	"time"

	"elysian/server/internal/contract"
	"elysian/server/internal/seam"
	"elysian/server/internal/shared"
)

const testOrigin = "http://localhost:48100"
const testHost = "localhost:48100"

func allowAgent(context.Context) error { return nil }

func denyAgent(context.Context) error { return errors.New("未授权的 Agent 派发") }

func newTestStack(t *testing.T, opts func(*Deps)) (*Stack, string, string) {
	t.Helper()
	dir := t.TempDir()
	dbPath := filepath.Join(dir, "cron.sqlite")
	logsDir := filepath.Join(dir, "logs")
	fixedNow := time.Date(2026, 12, 28, 10, 0, 0, 0, time.UTC)
	deps := Deps{
		Available:      true,
		DBPath:         dbPath,
		LogsDir:        logsDir,
		AgentAuthorize: allowAgent,
		Now:            func() time.Time { return fixedNow },
		lookupBin:      func(string) (string, error) { return "/bin/sh", nil },
	}
	if opts != nil {
		opts(&deps)
	}
	stack, err := Assemble(deps)
	if err != nil {
		t.Fatalf("Assemble failed: %v", err)
	}
	t.Cleanup(func() {
		ctx, cancel := context.WithTimeout(context.Background(), 3*time.Second)
		defer cancel()
		if err := stack.Close(ctx); err != nil {
			t.Errorf("stack.Close failed: %v", err)
		}
	})
	return stack, dbPath, logsDir
}

func doJSONRequest(handler http.Handler, method, target string, body any) *httptest.ResponseRecorder {
	var reader io.Reader
	if body != nil {
		raw, err := json.Marshal(body)
		if err != nil {
			panic(err)
		}
		reader = bytes.NewReader(raw)
	}
	req := httptest.NewRequest(method, target, reader)
	req.Host = testHost
	if method != http.MethodGet && method != http.MethodHead {
		req.Header.Set("Origin", testOrigin)
	}
	if body != nil {
		req.Header.Set("Content-Type", "application/json")
	}
	rec := httptest.NewRecorder()
	handler.ServeHTTP(rec, req)
	return rec
}

func recomputeDigestForTest(t *testing.T, plan *contract.CronPlan) string {
	t.Helper()
	cp := *plan
	cp.Digest = ""
	raw, err := shared.MarshalJSON(cp)
	if err != nil {
		t.Fatalf("MarshalJSON failed: %v", err)
	}
	sum := sha256.Sum256(raw)
	return hex.EncodeToString(sum[:])
}

func TestUnavailableReturns503AndFailsClosed(t *testing.T) {
	stack, err := Assemble(Deps{
		Available:      false,
		AgentAuthorize: allowAgent,
	})
	if err != nil {
		t.Fatalf("Assemble unavailable failed: %v", err)
	}
	t.Cleanup(func() { _ = stack.Close(context.Background()) })

	if stack.Agent.Available() {
		t.Fatal("expected Agent.Available() == false")
	}

	endpoints := [][2]string{
		{http.MethodGet, "/jobs"},
		{http.MethodPost, "/jobs"},
		{http.MethodGet, "/jobs/abc"},
		{http.MethodPut, "/jobs/abc"},
		{http.MethodPatch, "/jobs/abc/enabled"},
		{http.MethodDelete, "/jobs/abc"},
		{http.MethodPost, "/preview"},
		{http.MethodPost, "/jobs/abc/run"},
		{http.MethodGet, "/jobs/abc/runs"},
		{http.MethodGet, "/jobs/abc/runs/r1/logs?offset=0"},
		{http.MethodPost, "/jobs/abc/runs/r1/cancel"},
		{http.MethodGet, "/unknown"},
	}
	for _, ep := range endpoints {
		rec := doJSONRequest(stack.Router, ep[0], ep[1], nil)
		if rec.Code != http.StatusServiceUnavailable {
			t.Fatalf("%s %s: expected 503, got %d (%s)", ep[0], ep[1], rec.Code, rec.Body.String())
		}
		var errBody map[string]string
		if err := json.Unmarshal(rec.Body.Bytes(), &errBody); err != nil || errBody["error"] == "" {
			t.Fatalf("%s %s: expected JSON error body, got %s", ep[0], ep[1], rec.Body.String())
		}
	}

	ctx := context.Background()
	if _, err := stack.Agent.List(ctx, AgentListQuery{}); err == nil {
		t.Fatal("expected List to fail when unavailable")
	}
	if _, err := stack.Agent.PreparePlan(ctx, "cron_create", []byte(`{}`)); err == nil {
		t.Fatal("expected PreparePlan to fail when unavailable")
	}
}

func TestHTTPFullLifecycleAndSecretRedaction(t *testing.T) {
	started := make(chan StoredJob, 1)
	gate := make(chan struct{})
	runner := newFakeRunner(func(ctx context.Context, job StoredJob, _ string, logPath string, _ func(int64, bool)) RunResult {
		_ = os.MkdirAll(filepath.Dir(logPath), 0o700)
		_ = os.WriteFile(logPath, []byte("line-1\nline-2\n"), 0o600)
		select {
		case started <- job:
		default:
		}
		select {
		case <-ctx.Done():
			msg := "执行已取消"
			return RunResult{Status: "cancelled", ErrorSummary: &msg, LogBytes: 14}
		case <-gate:
			code := 0
			return RunResult{Status: "succeeded", ExitCode: &code, LogBytes: 14}
		}
	})

	stack, _, _ := newTestStack(t, func(d *Deps) {
		d.runner = runner
	})

	// 1. Empty list emits [] not null.
	listRec := doJSONRequest(stack.Router, http.MethodGet, "/jobs", nil)
	if listRec.Code != http.StatusOK {
		t.Fatalf("GET /jobs failed: %d %s", listRec.Code, listRec.Body.String())
	}
	if !strings.Contains(listRec.Body.String(), `"jobs":[]`) {
		t.Fatalf("expected non-null empty jobs slice, got %s", listRec.Body.String())
	}

	// 2. Create job with secret env.
	const secretVal = "super-secret-value-9876"
	createBody := map[string]any{
		"name":        "每日同步",
		"description": "测试任务",
		"enabled":     true,
		"schedule":    "*/5 * * * *",
		"payload": map[string]any{
			"mode":    "inline",
			"runtime": "sh",
			"content": "echo hello",
		},
		"runAs":          "root",
		"workingDir":     "/tmp",
		"timeoutSeconds": 120,
		"overlapPolicy":  "skip",
		"env": []map[string]any{
			{"key": "API_TOKEN", "value": secretVal, "secret": true},
			{"key": "APP_ENV", "value": "prod", "secret": false},
		},
	}
	createRec := doJSONRequest(stack.Router, http.MethodPost, "/jobs", createBody)
	if createRec.Code != http.StatusCreated {
		t.Fatalf("POST /jobs expected 201, got %d %s", createRec.Code, createRec.Body.String())
	}
	if strings.Contains(createRec.Body.String(), secretVal) {
		t.Fatalf("POST /jobs leaked secret value: %s", createRec.Body.String())
	}
	var created contract.ScheduledJob
	if err := json.Unmarshal(createRec.Body.Bytes(), &created); err != nil {
		t.Fatalf("unmarshal created job failed: %v", err)
	}
	if created.ID == "" {
		t.Fatal("expected generated UUID id")
	}

	// 3. List & Get must not expose secret value.
	listRec = doJSONRequest(stack.Router, http.MethodGet, "/jobs", nil)
	if listRec.Code != http.StatusOK || strings.Contains(listRec.Body.String(), secretVal) {
		t.Fatalf("GET /jobs failed or leaked secret: %d %s", listRec.Code, listRec.Body.String())
	}
	getRec := doJSONRequest(stack.Router, http.MethodGet, "/jobs/"+created.ID, nil)
	if getRec.Code != http.StatusOK || strings.Contains(getRec.Body.String(), secretVal) {
		t.Fatalf("GET /jobs/{id} failed or leaked secret: %d %s", getRec.Code, getRec.Body.String())
	}
	var fetched contract.ScheduledJob
	if err := json.Unmarshal(getRec.Body.Bytes(), &fetched); err != nil {
		t.Fatalf("unmarshal fetched job failed: %v", err)
	}
	foundSecret := false
	for _, env := range fetched.Env {
		if env.Key == "API_TOKEN" {
			foundSecret = true
			if !env.Secret || !env.HasValue || env.Value != nil {
				t.Fatalf("unexpected secret env view: %+v", env)
			}
		}
	}
	if !foundSecret {
		t.Fatalf("expected API_TOKEN in fetched env: %+v", fetched.Env)
	}

	// 4. PUT with keep preserves existing secret value.
	updateBody := map[string]any{
		"name":        "每日同步-已更新",
		"description": "保留原密钥",
		"enabled":     true,
		"schedule":    "*/10 * * * *",
		"payload": map[string]any{
			"mode":    "inline",
			"runtime": "sh",
			"content": "echo updated",
		},
		"runAs":          "root",
		"workingDir":     "/tmp",
		"timeoutSeconds": 180,
		"overlapPolicy":  "skip",
		"env": []map[string]any{
			{"key": "API_TOKEN", "secret": true, "action": "keep"},
			{"key": "APP_ENV", "value": "staging", "secret": false},
		},
	}
	putRec := doJSONRequest(stack.Router, http.MethodPut, "/jobs/"+created.ID, updateBody)
	if putRec.Code != http.StatusOK {
		t.Fatalf("PUT /jobs/{id} failed: %d %s", putRec.Code, putRec.Body.String())
	}
	if strings.Contains(putRec.Body.String(), secretVal) {
		t.Fatalf("PUT /jobs/{id} leaked secret: %s", putRec.Body.String())
	}

	// 5. PATCH enabled.
	patchRec := doJSONRequest(stack.Router, http.MethodPatch, "/jobs/"+created.ID+"/enabled", map[string]any{"enabled": false})
	if patchRec.Code != http.StatusOK {
		t.Fatalf("PATCH enabled=false failed: %d %s", patchRec.Code, patchRec.Body.String())
	}
	var toggled contract.ScheduledJob
	if err := json.Unmarshal(patchRec.Body.Bytes(), &toggled); err != nil {
		t.Fatalf("unmarshal toggled failed: %v", err)
	}
	if toggled.Enabled || toggled.NextRunAt != nil {
		t.Fatalf("expected disabled job with nil nextRunAt, got %+v", toggled)
	}

	// 6. Preview returns 3 future timestamps.
	previewRec := doJSONRequest(stack.Router, http.MethodPost, "/preview", map[string]any{"expression": "0 * * * *"})
	if previewRec.Code != http.StatusOK {
		t.Fatalf("POST /preview failed: %d %s", previewRec.Code, previewRec.Body.String())
	}
	var preview contract.CronPreviewReport
	if err := json.Unmarshal(previewRec.Body.Bytes(), &preview); err != nil {
		t.Fatalf("unmarshal preview failed: %v", err)
	}
	if len(preview.NextRuns) != 3 || preview.Timezone == "" {
		t.Fatalf("unexpected preview report: %+v", preview)
	}

	// 7. Manual run, verify secret preserved to runner, list runs, read logs, cancel, delete.
	runRec := doJSONRequest(stack.Router, http.MethodPost, "/jobs/"+created.ID+"/run", nil)
	if runRec.Code != http.StatusAccepted {
		t.Fatalf("POST /run expected 202, got %d %s", runRec.Code, runRec.Body.String())
	}
	var run contract.ScheduledRun
	if err := json.Unmarshal(runRec.Body.Bytes(), &run); err != nil {
		t.Fatalf("unmarshal run failed: %v", err)
	}
	if run.Status != "running" || run.Trigger != "manual" {
		t.Fatalf("unexpected run: %+v", run)
	}

	select {
	case executedJob := <-started:
		preserved := false
		for _, env := range executedJob.Env {
			if env.Key == "API_TOKEN" && env.Secret && env.Value == secretVal {
				preserved = true
			}
		}
		if !preserved {
			t.Fatalf("expected secret env value preserved for runner, got %+v", executedJob.Env)
		}
	case <-time.After(2 * time.Second):
		t.Fatal("timed out waiting for fakeRunner to start")
	}

	runsRec := doJSONRequest(stack.Router, http.MethodGet, "/jobs/"+created.ID+"/runs", nil)
	if runsRec.Code != http.StatusOK {
		t.Fatalf("GET /runs failed: %d %s", runsRec.Code, runsRec.Body.String())
	}
	var runsResp struct {
		Runs []contract.ScheduledRun `json:"runs"`
	}
	if err := json.Unmarshal(runsRec.Body.Bytes(), &runsResp); err != nil || len(runsResp.Runs) != 1 {
		t.Fatalf("unexpected runs response: %s (%v)", runsRec.Body.String(), err)
	}

	logsRec := doJSONRequest(stack.Router, http.MethodGet, "/jobs/"+created.ID+"/runs/"+run.ID+"/logs?offset=0", nil)
	if logsRec.Code != http.StatusOK {
		t.Fatalf("GET /logs failed: %d %s", logsRec.Code, logsRec.Body.String())
	}
	if logsRec.Header().Get("Cache-Control") != "no-store" {
		t.Fatalf("expected Cache-Control: no-store on logs, got %q", logsRec.Header().Get("Cache-Control"))
	}
	var logsPage contract.CronRunLogsPage
	if err := json.Unmarshal(logsRec.Body.Bytes(), &logsPage); err != nil {
		t.Fatalf("unmarshal logs failed: %v", err)
	}
	if strings.Join(logsPage.Lines, "") != "line-1\nline-2\n" || logsPage.Next != 14 || logsPage.Total != 14 {
		t.Fatalf("unexpected logs page: %+v", logsPage)
	}

	// Cancel running run.
	cancelRec := doJSONRequest(stack.Router, http.MethodPost, "/jobs/"+created.ID+"/runs/"+run.ID+"/cancel", nil)
	if cancelRec.Code != http.StatusOK {
		t.Fatalf("POST /cancel failed: %d %s", cancelRec.Code, cancelRec.Body.String())
	}
	waitForCondition(t, 2*time.Second, "run cancelled", func() bool {
		rec := doJSONRequest(stack.Router, http.MethodGet, "/jobs/"+created.ID+"/runs", nil)
		var resp struct {
			Runs []contract.ScheduledRun `json:"runs"`
		}
		_ = json.Unmarshal(rec.Body.Bytes(), &resp)
		return len(resp.Runs) == 1 && resp.Runs[0].Status == "cancelled"
	})

	// Delete job.
	delRec := doJSONRequest(stack.Router, http.MethodDelete, "/jobs/"+created.ID, nil)
	if delRec.Code != http.StatusOK || !strings.Contains(delRec.Body.String(), `"ok":true`) {
		t.Fatalf("DELETE /jobs/{id} failed: %d %s", delRec.Code, delRec.Body.String())
	}
	close(gate)
}

func TestRouterGuardsBodyLimitAndNotFound(t *testing.T) {
	stack, _, _ := newTestStack(t, nil)

	// Cross-origin write rejected with 403.
	req := httptest.NewRequest(http.MethodPost, "/preview", bytes.NewReader([]byte(`{"expression":"* * * * *"}`)))
	req.Host = testHost
	req.Header.Set("Origin", "http://evil.example")
	req.Header.Set("Content-Type", "application/json")
	rec := httptest.NewRecorder()
	stack.Router.ServeHTTP(rec, req)
	if rec.Code != http.StatusForbidden {
		t.Fatalf("expected 403 for cross-origin POST, got %d %s", rec.Code, rec.Body.String())
	}

	// 新建和编辑允许更大的载体，其他端点仍受小请求预算约束。
	huge := map[string]any{
		"name":     "too-big",
		"schedule": "* * * * *",
		"payload": map[string]any{
			"mode":    "inline",
			"runtime": "sh",
			"content": strings.Repeat("a", 130*1024),
		},
	}
	rec = doJSONRequest(stack.Router, http.MethodPost, "/preview", huge)
	if rec.Code != http.StatusRequestEntityTooLarge {
		t.Fatalf("expected 413 for >128KiB body, got %d %s", rec.Code, rec.Body.String())
	}

	// Unknown route inside domain returns JSON 404.
	rec = doJSONRequest(stack.Router, http.MethodGet, "/no-such-route", nil)
	if rec.Code != http.StatusNotFound {
		t.Fatalf("expected 404, got %d %s", rec.Code, rec.Body.String())
	}
	var errResp map[string]string
	if err := json.Unmarshal(rec.Body.Bytes(), &errResp); err != nil || errResp["error"] == "" {
		t.Fatalf("expected JSON 404 error body, got %s", rec.Body.String())
	}
}

func TestRouterUsesPanelToolsAndBypassesForSecretWrites(t *testing.T) {
	stack, _, _ := newTestStack(t, nil)

	var mu sync.Mutex
	var calls []string
	var lastArgs map[string]any
	fakePanel := func(_ context.Context, name string, args map[string]any) (any, error) {
		mu.Lock()
		calls = append(calls, name)
		lastArgs = args
		mu.Unlock()
		switch name {
		case "cron_list":
			return contract.ScheduledJobListReport{Jobs: []contract.ScheduledJob{}, Timezone: "UTC"}, nil
		case "cron_get":
			return contract.ScheduledJob{ID: "job-1", Env: []contract.CronEnvView{}}, nil
		case "cron_toggle":
			return contract.ScheduledJob{ID: "job-1", Enabled: false, Env: []contract.CronEnvView{}}, nil
		case "cron_delete":
			return map[string]bool{"ok": true}, nil
		case "cron_run_now":
			return contract.ScheduledRun{ID: "run-1", JobID: "job-1", Status: "running"}, nil
		case "cron_runs_list":
			return []contract.ScheduledRun{}, nil
		case "cron_run_logs":
			return contract.CronRunLogsPage{Lines: []string{}, Status: "succeeded"}, nil
		case "cron_run_cancel":
			return contract.ScheduledRun{ID: "run-1", JobID: "job-1", Status: "cancelled"}, nil
		default:
			return nil, fmt.Errorf("unexpected tool call: %s", name)
		}
	}

	callWithPanel := func(method, target string, body any) *httptest.ResponseRecorder {
		var reader io.Reader
		if body != nil {
			raw, _ := json.Marshal(body)
			reader = bytes.NewReader(raw)
		}
		req := httptest.NewRequest(method, target, reader)
		req.Host = testHost
		if method != http.MethodGet {
			req.Header.Set("Origin", testOrigin)
		}
		if body != nil {
			req.Header.Set("Content-Type", "application/json")
		}
		req = req.WithContext(seam.WithPanelTools(req.Context(), fakePanel))
		rec := httptest.NewRecorder()
		stack.Router.ServeHTTP(rec, req)
		return rec
	}

	// Secret create MUST bypass panelTools so plaintext never enters tool args.
	createRec := callWithPanel(http.MethodPost, "/jobs", map[string]any{
		"name":     "secret-job",
		"schedule": "0 * * * *",
		"payload":  map[string]any{"mode": "inline", "runtime": "sh", "content": "echo hi"},
		"env":      []map[string]any{{"key": "SECRET_KEY", "value": "top-secret-1234", "secret": true}},
	})
	if createRec.Code != http.StatusCreated {
		t.Fatalf("POST /jobs with secret failed: %d %s", createRec.Code, createRec.Body.String())
	}
	var created contract.ScheduledJob
	_ = json.Unmarshal(createRec.Body.Bytes(), &created)

	// Secret update MUST also bypass panelTools.
	putRec := callWithPanel(http.MethodPut, "/jobs/"+created.ID, map[string]any{
		"name":     "secret-job-2",
		"schedule": "0 * * * *",
		"payload":  map[string]any{"mode": "inline", "runtime": "sh", "content": "echo hi"},
		"env":      []map[string]any{{"key": "SECRET_KEY", "value": "new-secret-5678", "secret": true, "action": "replace"}},
	})
	if putRec.Code != http.StatusOK {
		t.Fatalf("PUT /jobs/{id} with secret failed: %d %s", putRec.Code, putRec.Body.String())
	}

	if len(calls) != 0 {
		t.Fatalf("expected secret create/update to bypass panelTools, got calls=%v args=%v", calls, lastArgs)
	}

	// Shared endpoints route through panelTools.
	checks := []struct {
		method string
		path   string
		body   any
		want   int
	}{
		{http.MethodGet, "/jobs", nil, http.StatusOK},
		{http.MethodGet, "/jobs/job-1", nil, http.StatusOK},
		{http.MethodPatch, "/jobs/job-1/enabled", map[string]any{"enabled": false}, http.StatusOK},
		{http.MethodPost, "/jobs/job-1/run", nil, http.StatusAccepted},
		{http.MethodGet, "/jobs/job-1/runs", nil, http.StatusOK},
		{http.MethodGet, "/jobs/job-1/runs/run-1/logs?offset=0", nil, http.StatusOK},
		{http.MethodPost, "/jobs/job-1/runs/run-1/cancel", nil, http.StatusOK},
		{http.MethodDelete, "/jobs/job-1", nil, http.StatusOK},
	}
	for _, ch := range checks {
		rec := callWithPanel(ch.method, ch.path, ch.body)
		if rec.Code != ch.want {
			t.Fatalf("%s %s: expected %d, got %d (%s)", ch.method, ch.path, ch.want, rec.Code, rec.Body.String())
		}
	}

	expectedCalls := []string{
		"cron_list", "cron_get", "cron_toggle", "cron_run_now",
		"cron_runs_list", "cron_run_logs", "cron_run_cancel", "cron_delete",
	}
	if !reflect.DeepEqual(calls, expectedCalls) {
		t.Fatalf("expected panelTools calls %v, got %v", expectedCalls, calls)
	}
}

func TestAgentFacadeBoundsAndRedaction(t *testing.T) {
	stack, _, logsDir := newTestStack(t, nil)
	ctx := context.Background()

	// Seed 205 jobs directly via store to verify 200 cap + truncated.
	for i := 0; i < 205; i++ {
		job := StoredJob{
			ID:             fmt.Sprintf("00000000-0000-4000-8000-%012d", i),
			Name:           fmt.Sprintf("job-%03d", i),
			Enabled:        i%2 == 0,
			Schedule:       "0 * * * *",
			Payload:        contract.CronPayload{Mode: "inline", Runtime: "sh", Content: "echo ok"},
			RunAs:          "root",
			TimeoutSeconds: 60,
			OverlapPolicy:  "skip",
			Env: []StoredEnv{
				{Key: "TOKEN", Value: "secret-value-0000", Secret: true},
				{Key: "MODE", Value: "dev", Secret: false},
			},
			CreatedAt: fmt.Sprintf("2026-12-28T10:00:%02d.%06dZ", i/100, i%100),
			UpdatedAt: fmt.Sprintf("2026-12-28T10:00:%02d.%06dZ", i/100, i%100),
		}
		if err := stack.service.store.CreateJob(job); err != nil {
			t.Fatalf("seed job %d failed: %v", i, err)
		}
	}

	listed, err := stack.Agent.List(ctx, AgentListQuery{})
	if err != nil {
		t.Fatalf("Agent.List failed: %v", err)
	}
	if len(listed.Jobs) != 200 || !listed.Truncated {
		t.Fatalf("expected 200 truncated jobs, got len=%d truncated=%v", len(listed.Jobs), listed.Truncated)
	}

	rawList, _ := json.Marshal(listed)
	if bytes.Contains(rawList, []byte("echo ok")) || bytes.Contains(rawList, []byte("TOKEN")) {
		t.Fatal("列表不应携带脚本或环境变量")
	}

	// Filter query returns subset without truncation.
	enabledTrue := true
	filtered, err := stack.Agent.List(ctx, AgentListQuery{Enabled: &enabledTrue, Query: "job-002"})
	if err != nil {
		t.Fatalf("Agent.List filtered failed: %v", err)
	}
	if len(filtered.Jobs) != 1 || filtered.Truncated {
		t.Fatalf("expected 1 non-truncated match, got len=%d truncated=%v", len(filtered.Jobs), filtered.Truncated)
	}

	// Get only returns secretEnvKeys and omits secret entries from job.Env.
	jobID := "00000000-0000-4000-8000-000000000000"
	detail, err := stack.Agent.Get(ctx, jobID)
	if err != nil {
		t.Fatalf("Agent.Get failed: %v", err)
	}
	if !reflect.DeepEqual(detail.SecretEnvKeys, []string{"TOKEN"}) {
		t.Fatalf("expected secretEnvKeys=[TOKEN], got %v", detail.SecretEnvKeys)
	}
	rawDetail, _ := json.Marshal(detail)
	if strings.Contains(string(rawDetail), "secret-value-0000") {
		t.Fatalf("Agent.Get leaked secret value: %s", string(rawDetail))
	}
	for _, e := range detail.Job.Env {
		if e.Secret {
			t.Fatalf("expected secret env omitted from AgentJobDetail.Job.Env, got %+v", detail.Job.Env)
		}
	}

	// Seed 55 runs to verify RunsList cap at 50.
	for i := 0; i < 55; i++ {
		runID := fmt.Sprintf("10000000-0000-4000-8000-%012d", i)
		_, _, err := stack.service.store.CreateRun(StoredRun{
			ID:        runID,
			JobID:     jobID,
			Trigger:   "scheduled",
			Status:    "succeeded",
			StartedAt: fmt.Sprintf("2026-12-28T10:%02d:00.000000Z", i),
		}, "")
		if err != nil {
			t.Fatalf("seed run %d failed: %v", i, err)
		}
	}
	runsRes, err := stack.Agent.RunsList(ctx, jobID, 100)
	if err != nil {
		t.Fatalf("Agent.RunsList failed: %v", err)
	}
	if len(runsRes.Runs) != 50 {
		t.Fatalf("expected RunsList capped at 50, got %d", len(runsRes.Runs))
	}

	// Write > 32 KiB log and verify Agent.RunLogs caps at 32 KiB and sets truncated=true.
	runID := "10000000-0000-4000-8000-000000000000"
	logPath := filepath.Join(logsDir, jobID, runID+".log")
	if err := os.MkdirAll(filepath.Dir(logPath), 0o700); err != nil {
		t.Fatalf("mkdir log dir failed: %v", err)
	}
	line := strings.Repeat("x", 1023) + "\n"
	content := strings.Repeat(line, 40) // 40 KiB
	if err := os.WriteFile(logPath, []byte(content), 0o600); err != nil {
		t.Fatalf("write log failed: %v", err)
	}
	logsPage, err := stack.Agent.RunLogs(ctx, jobID, runID, 0)
	if err != nil {
		t.Fatalf("Agent.RunLogs failed: %v", err)
	}
	if !logsPage.Truncated || logsPage.Next != 32<<10 || logsPage.Total != int64(len(content)) {
		t.Fatalf("expected 32KiB truncated window, got next=%d total=%d truncated=%v", logsPage.Next, logsPage.Total, logsPage.Truncated)
	}
	restPage, err := stack.Agent.RunLogs(ctx, jobID, runID, logsPage.Next)
	if err != nil {
		t.Fatalf("Agent.RunLogs second page failed: %v", err)
	}
	if restPage.Truncated || restPage.Next != restPage.Total {
		t.Fatalf("expected final page untruncated, got next=%d total=%d truncated=%v", restPage.Next, restPage.Total, restPage.Truncated)
	}
}

func TestCronLogUTF8Windows(t *testing.T) {
	stack, _, logs := newTestStack(t, nil)
	store := stack.service.store
	job := newTestJob("aaaaaaaa", false, "skip", store.now())
	if err := store.CreateJob(job); err != nil {
		t.Fatal(err)
	}
	run, _, err := store.CreateRun(StoredRun{JobID: job.ID, Trigger: "scheduled", Status: "running"}, "")
	if err != nil {
		t.Fatal(err)
	}
	path := filepath.Join(logs, job.ID, run.ID+".log")
	if err := os.MkdirAll(filepath.Dir(path), 0o700); err != nil {
		t.Fatal(err)
	}
	write := func(content string) {
		t.Helper()
		if err := os.WriteFile(path, []byte(content), 0o600); err != nil {
			t.Fatal(err)
		}
	}
	read := func(offset int64, agent bool) contract.CronRunLogsPage {
		t.Helper()
		var raw []byte
		if agent {
			page, err := stack.Agent.RunLogs(t.Context(), job.ID, run.ID, offset)
			if err != nil {
				t.Fatal(err)
			}
			raw, err = json.Marshal(page)
			if err != nil {
				t.Fatal(err)
			}
		} else {
			url := fmt.Sprintf("/jobs/%s/runs/%s/logs?offset=%d", job.ID, run.ID, offset)
			rec := doJSONRequest(stack.Router, "GET", url, nil)
			if rec.Code != 200 {
				t.Fatal(rec.Code)
			}
			raw = rec.Body.Bytes()
		}
		var page contract.CronRunLogsPage
		if err := json.Unmarshal(raw, &page); err != nil {
			t.Fatal(err)
		}
		return page
	}
	if page := read(0, false); page.Next != 0 || page.Lines == nil || len(page.Lines) != 0 {
		t.Fatal("空日志应返回空数组")
	}
	for _, window := range []int64{DefaultHTTPLogWindowBytes, AgentLogWindowBytes} {
		agent := window == AgentLogWindowBytes
		for _, char := range []string{"é", "中", "🕒"} {
			for split := 1; split < len(char); split++ {
				prefix := strings.Repeat("a", int(window)-split)
				content := prefix + char + "\r\nend"
				write(content)
				first := read(0, agent)
				last := read(first.Next, agent)
				if first.Next != int64(len(prefix)) || first.Truncated != agent || last.Truncated ||
					last.Next != int64(len(content)) || last.Total != last.Next || strings.Join(append(first.Lines, last.Lines...), "") != content {
					t.Errorf("窗口 %d，%s 第 %d 字节跨页，偏移 %d → %d", window, char, split, first.Next, last.Next)
				}
			}
		}
	}
	write("ok\n\xe4\xb8")
	if page := read(0, false); page.Next != 3 || page.Total != 5 || !reflect.DeepEqual(page.Lines, []string{"ok\n"}) {
		t.Errorf("运行中应保留未写完的字符 %+v", page)
	}
	if page := read(3, false); page.Next != 3 || len(page.Lines) != 0 {
		t.Errorf("未追加时不得越过半个字符 %+v", page)
	}
	write("ok\n中")
	if page := read(3, false); page.Next != 6 || strings.Join(page.Lines, "") != "中" {
		t.Errorf("追加后续读不符 %+v", page)
	}
	run.Status, run.LogTruncated, run.LogBytes = "succeeded", true, MaxRunLogBytes
	if err := store.FinishRun(run); err != nil {
		t.Fatal(err)
	}
	write(strings.Repeat("a", int(MaxRunLogBytes)-3) + "\xffx\xe4")
	if page := read(MaxRunLogBytes-3, false); page.Next != MaxRunLogBytes || !page.Truncated || strings.Join(page.Lines, "") != "�x�" {
		t.Errorf("终态非法字节与截断尾部应替换并推进偏移 %+v", page)
	}
}

func TestAgentFacadePreparePlanAndDriftProtection(t *testing.T) {
	stack, _, _ := newTestStack(t, nil)
	ctx := context.Background()

	// 1. cron_create plan with full script, 3 nextRuns, sorted non-secret env, deterministic digest.
	createArgs, _ := json.Marshal(map[string]any{
		"name":     "清理临时文件",
		"schedule": "0 */2 * * *",
		"payload": map[string]any{
			"mode":    "inline",
			"runtime": "bash",
			"content": "find /tmp -type f -mtime +7 -delete",
		},
		"runAs":          "root",
		"workingDir":     "/tmp",
		"timeoutSeconds": 300,
		"overlapPolicy":  "skip",
		"env": []map[string]any{
			{"key": "Z_MODE", "value": "strict", "secret": false},
			{"key": "DRY_RUN", "value": "1", "secret": false},
		},
	})
	createPlan, err := stack.Agent.PreparePlan(ctx, "cron_create", createArgs)
	if err != nil {
		t.Fatalf("PreparePlan(cron_create) failed: %v", err)
	}
	if createPlan.Action != "cron_create" || createPlan.Content != "find /tmp -type f -mtime +7 -delete" {
		t.Fatalf("unexpected create plan: %+v", createPlan)
	}
	wantEnv := []contract.CronPlanEnv{
		{Key: "DRY_RUN", Value: "1"},
		{Key: "Z_MODE", Value: "strict"},
	}
	if !reflect.DeepEqual(createPlan.Env, wantEnv) {
		t.Fatalf("expected sorted plan env %+v, got %+v", wantEnv, createPlan.Env)
	}
	if len(createPlan.NextRuns) != 3 {
		t.Fatalf("expected 3 nextRuns, got %v", createPlan.NextRuns)
	}
	if got := recomputeDigestForTest(t, createPlan); createPlan.Digest != got {
		t.Fatalf("digest mismatch: plan=%s recomputed=%s", createPlan.Digest, got)
	}
	tamperedEnvPlan := *createPlan
	tamperedEnvPlan.Env = []contract.CronPlanEnv{
		{Key: "DRY_RUN", Value: "0"},
		{Key: "Z_MODE", Value: "strict"},
	}
	if createPlan.Digest == recomputeDigestForTest(t, &tamperedEnvPlan) {
		t.Fatal("expected cron_create Digest to bind Env values")
	}
	reversedEnvArgs, _ := json.Marshal(map[string]any{
		"name":     "清理临时文件",
		"schedule": "0 */2 * * *",
		"payload": map[string]any{
			"mode":    "inline",
			"runtime": "bash",
			"content": "find /tmp -type f -mtime +7 -delete",
		},
		"runAs":          "root",
		"workingDir":     "/tmp",
		"timeoutSeconds": 300,
		"overlapPolicy":  "skip",
		"env": []map[string]any{
			{"key": "DRY_RUN", "value": "1", "secret": false},
			{"key": "Z_MODE", "value": "strict", "secret": false},
		},
	})
	createPlan2, err := stack.Agent.PreparePlan(ctx, "cron_create", reversedEnvArgs)
	if err != nil || createPlan2.Digest != createPlan.Digest {
		t.Fatalf("expected deterministic digest across env ordering, got %s vs %s (err=%v)", createPlan.Digest, createPlan2.Digest, err)
	}

	// Reject secret env in Agent cron_create plan.
	secretCreateArgs, _ := json.Marshal(map[string]any{
		"name":     "禁止密钥",
		"schedule": "0 * * * *",
		"payload":  map[string]any{"mode": "inline", "runtime": "sh", "content": "echo hi"},
		"env":      []map[string]any{{"key": "PWD", "value": "abc123", "secret": true}},
	})
	if _, err := stack.Agent.PreparePlan(ctx, "cron_create", secretCreateArgs); err == nil {
		t.Fatal("expected PreparePlan(cron_create) to reject secret env")
	}

	// Seed a job with a secret env via domain service.
	created, err := stack.service.Create(ctx, JobMutationInput{
		Name:     "原任务",
		Schedule: "0 * * * *",
		Payload:  contract.CronPayload{Mode: "inline", Runtime: "sh", Content: "echo v1"},
		Env:      []contract.CronEnvInput{{Key: "API_SECRET", Value: "keep-me-secret-123", Secret: true}},
	})
	if err != nil {
		t.Fatalf("seed Create failed: %v", err)
	}

	// 2. cron_update plan includes ExpectedUpdatedAt and Diffs without secret values.
	updateArgs, _ := json.Marshal(map[string]any{
		"id":       created.ID,
		"name":     "新任务",
		"schedule": "*/30 * * * *",
		"payload":  map[string]any{"mode": "inline", "runtime": "sh", "content": "echo v2"},
		"env":      []map[string]any{{"key": "FLAG", "value": "on"}},
	})
	updatePlan, err := stack.Agent.PreparePlan(ctx, "cron_update", updateArgs)
	if err != nil {
		t.Fatalf("PreparePlan(cron_update) failed: %v", err)
	}
	if updatePlan.ExpectedUpdatedAt != created.UpdatedAt {
		t.Fatalf("expected ExpectedUpdatedAt=%s, got %s", created.UpdatedAt, updatePlan.ExpectedUpdatedAt)
	}
	if len(updatePlan.Diffs) < 3 {
		t.Fatalf("expected field diffs in cron_update plan, got %+v", updatePlan.Diffs)
	}
	rawPlan, _ := json.Marshal(updatePlan)
	if strings.Contains(string(rawPlan), "keep-me-secret-123") {
		t.Fatalf("cron_update plan leaked secret value: %s", string(rawPlan))
	}
	if got := recomputeDigestForTest(t, updatePlan); updatePlan.Digest != got {
		t.Fatalf("update plan digest mismatch: %s vs %s", updatePlan.Digest, got)
	}

	// 3. Other 4 write/control tool plans.
	enabledFalse := false
	toggleArgs, _ := json.Marshal(map[string]any{"id": created.ID, "enabled": enabledFalse})
	togglePlan, err := stack.Agent.PreparePlan(ctx, "cron_toggle", toggleArgs)
	if err != nil || togglePlan.Action != "cron_toggle" || togglePlan.Content != "echo v1" || togglePlan.Digest != recomputeDigestForTest(t, togglePlan) {
		t.Fatalf("PreparePlan(cron_toggle) invalid: %+v (%v)", togglePlan, err)
	}
	toggleWithoutContent := *togglePlan
	toggleWithoutContent.Content = ""
	if togglePlan.Digest == recomputeDigestForTest(t, &toggleWithoutContent) {
		t.Fatal("expected cron_toggle Digest to include Content")
	}
	delArgs, _ := json.Marshal(map[string]any{"id": created.ID})
	delPlan, err := stack.Agent.PreparePlan(ctx, "cron_delete", delArgs)
	if err != nil || delPlan.Action != "cron_delete" || delPlan.Digest != recomputeDigestForTest(t, delPlan) {
		t.Fatalf("PreparePlan(cron_delete) invalid: %+v (%v)", delPlan, err)
	}
	runArgs, _ := json.Marshal(map[string]any{"id": created.ID, "requestId": "req-1"})
	runPlan, err := stack.Agent.PreparePlan(ctx, "cron_run_now", runArgs)
	if err != nil || runPlan.Action != "cron_run_now" || runPlan.Digest != recomputeDigestForTest(t, runPlan) {
		t.Fatalf("PreparePlan(cron_run_now) invalid: %+v (%v)", runPlan, err)
	}
	seededRun, _, err := stack.service.store.CreateRun(StoredRun{
		JobID:   created.ID,
		Trigger: "agent",
		Status:  "running",
	}, "")
	if err != nil {
		t.Fatalf("seed run failed: %v", err)
	}
	cancelArgs, _ := json.Marshal(map[string]any{"id": created.ID, "runId": seededRun.ID})
	cancelPlan, err := stack.Agent.PreparePlan(ctx, "cron_run_cancel", cancelArgs)
	if err != nil || cancelPlan.Action != "cron_run_cancel" || cancelPlan.RunID != seededRun.ID || cancelPlan.PayloadMode == "" || cancelPlan.TimeoutSeconds == 0 || cancelPlan.OverlapPolicy == "" || cancelPlan.Digest != recomputeDigestForTest(t, cancelPlan) {
		t.Fatalf("PreparePlan(cron_run_cancel) invalid: %+v (%v)", cancelPlan, err)
	}

	// 4. Applying Agent.Update with matching ExpectedUpdatedAt succeeds and preserves secret env.
	patch, err := DecodeAgentUpdate(updateArgs)
	if err != nil {
		t.Fatal(err)
	}
	updated, err := stack.Agent.Update(ctx, patch, updatePlan.ExpectedUpdatedAt)
	if err != nil {
		t.Fatalf("Agent.Update with valid expectedUpdatedAt failed: %v", err)
	}
	storedAfter, ok, err := stack.service.store.GetJob(created.ID)
	if err != nil || !ok {
		t.Fatalf("GetJob after update failed: %v", err)
	}
	hasSecret := false
	for _, e := range storedAfter.Env {
		if e.Key == "API_SECRET" && e.Secret && e.Value == "keep-me-secret-123" {
			hasSecret = true
		}
	}
	if !hasSecret {
		t.Fatalf("expected secret env preserved after Agent.Update, got %+v", storedAfter.Env)
	}
	if updated.UpdatedAt == created.UpdatedAt {
		t.Fatalf("expected strictly advanced UpdatedAt even under frozen clock, got %s", updated.UpdatedAt)
	}

	// 5. Drift rejection: stale expectedUpdatedAt must fail closed with exact Chinese message.
	_, err = stack.Agent.Update(ctx, patch, updatePlan.ExpectedUpdatedAt)
	if err == nil || !strings.Contains(err.Error(), "定时任务在审批期间已被修改，本次变更未执行") {
		t.Fatalf("expected drift conflict error, got: %v", err)
	}

	// PreparePlan(cron_update) also rejects an explicitly stale expectedUpdatedAt.
	stalePlanArgs, _ := json.Marshal(map[string]any{
		"id":                created.ID,
		"name":              "过期计划",
		"schedule":          "*/30 * * * *",
		"payload":           map[string]any{"mode": "inline", "runtime": "sh", "content": "echo stale"},
		"expectedUpdatedAt": updatePlan.ExpectedUpdatedAt,
	})
	if _, err := stack.Agent.PreparePlan(ctx, "cron_update", stalePlanArgs); err == nil || !strings.Contains(err.Error(), "定时任务在审批期间已被修改，本次变更未执行") {
		t.Fatalf("expected PreparePlan drift conflict error, got: %v", err)
	}

	// PreparePlan(cron_run_cancel) rejects finished runs early.
	finishedRun, _, err := stack.service.store.CreateRun(StoredRun{
		JobID:   created.ID,
		Trigger: "agent",
		Status:  "succeeded",
	}, "")
	if err != nil {
		t.Fatalf("seed finished run failed: %v", err)
	}
	finishedCancelArgs, _ := json.Marshal(map[string]any{"id": created.ID, "runId": finishedRun.ID})
	if _, err := stack.Agent.PreparePlan(ctx, "cron_run_cancel", finishedCancelArgs); err == nil {
		t.Fatal("expected PreparePlan(cron_run_cancel) to reject non-running run")
	}
}

func TestAgentFacadeRunNowIdempotency(t *testing.T) {
	runner := newFakeRunner(func(ctx context.Context, _ StoredJob, _ string, _ string, _ func(int64, bool)) RunResult {
		<-ctx.Done()
		msg := "已取消"
		return RunResult{Status: "cancelled", ErrorSummary: &msg}
	})
	stack, _, _ := newTestStack(t, func(d *Deps) { d.runner = runner })
	ctx := context.Background()

	job, err := stack.Agent.Create(ctx, JobMutationInput{
		Name:     "幂等测试",
		Schedule: "0 * * * *",
		Payload:  contract.CronPayload{Mode: "inline", Runtime: "sh", Content: "sleep 10"},
	})
	if err != nil {
		t.Fatalf("Agent.Create failed: %v", err)
	}
	first, err := stack.Agent.RunNow(ctx, job.ID, "idem-key-1")
	if err != nil {
		t.Fatalf("first RunNow failed: %v", err)
	}
	// 面板仅按原标识核实，未命中也不能启动第二个进程。
	for _, key := range []string{"missing", "idem-key-1"} {
		rec := doJSONRequest(stack.Router, http.MethodGet, "/jobs/"+job.ID+"/run-request?requestId="+key, nil)
		var reply struct {
			Run *contract.ScheduledRun `json:"run"`
		}
		if rec.Code != 200 || json.Unmarshal(rec.Body.Bytes(), &reply) != nil ||
			(key == "missing" && reply.Run != nil) || (key != "missing" && (reply.Run == nil || reply.Run.ID != first.ID)) {
			t.Fatal("原请求核实不符", rec.Code)
		}
	}
	if runs, err := stack.service.store.ListRuns(job.ID, 50); err != nil || len(runs) != 1 {
		t.Fatal("只读核实改变了执行次数", err)
	}
	second, err := stack.Agent.RunNow(ctx, job.ID, "idem-key-1")
	if err != nil {
		t.Fatalf("second RunNow failed: %v", err)
	}
	if first.ID != second.ID || first.Trigger != "agent" {
		t.Fatalf("expected idempotent agent run replay, got first=%+v second=%+v", first, second)
	}
}

func TestAgentFacadeDeniedWithoutAuthorize(t *testing.T) {
	for _, tc := range []struct {
		name string
		auth func(context.Context) error
	}{
		{name: "nil authorize", auth: nil},
		{name: "rejecting authorize", auth: denyAgent},
	} {
		t.Run(tc.name, func(t *testing.T) {
			stack, _, _ := newTestStack(t, func(d *Deps) { d.AgentAuthorize = tc.auth })
			ctx := context.Background()
			if _, err := stack.Agent.List(ctx, AgentListQuery{}); err == nil {
				t.Error("List should fail")
			}
			if _, err := stack.Agent.Get(ctx, "id"); err == nil {
				t.Error("Get should fail")
			}
			if _, err := stack.Agent.RunsList(ctx, "id", 10); err == nil {
				t.Error("RunsList should fail")
			}
			if _, err := stack.Agent.RunLogs(ctx, "id", "run", 0); err == nil {
				t.Error("RunLogs should fail")
			}
			if _, err := stack.Agent.Create(ctx, JobMutationInput{}); err == nil {
				t.Error("Create should fail")
			}
			if _, err := stack.Agent.Update(ctx, AgentUpdate{ID: "id"}, ""); err == nil {
				t.Error("Update should fail")
			}
			if _, err := stack.Agent.Toggle(ctx, "id", true); err == nil {
				t.Error("Toggle should fail")
			}
			if err := stack.Agent.Delete(ctx, "id"); err == nil {
				t.Error("Delete should fail")
			}
			if _, err := stack.Agent.RunNow(ctx, "id", "r1"); err == nil {
				t.Error("RunNow should fail")
			}
			if _, err := stack.Agent.RunCancel(ctx, "id", "r1"); err == nil {
				t.Error("RunCancel should fail")
			}
			// PreparePlan 在审批前由装配层调用（此时尚未签发单次派发票据），仅在未注入 AgentAuthorize 时拒绝。
			if tc.auth == nil {
				if _, err := stack.Agent.PreparePlan(ctx, "cron_create", []byte(`{}`)); err == nil {
					t.Error("PreparePlan should fail when AgentAuthorize is nil")
				}
			}
		})
	}
}

func TestAssembleRecoversInterruptedRuns(t *testing.T) {
	dir := t.TempDir()
	dbPath := filepath.Join(dir, "cron.sqlite")
	logsDir := filepath.Join(dir, "logs")
	fixedNow := time.Date(2026, 12, 28, 12, 0, 0, 0, time.UTC)

	seedStore, err := OpenStore(dbPath, logsDir, func() time.Time { return fixedNow })
	if err != nil {
		t.Fatalf("OpenStore failed: %v", err)
	}
	jobID := "22222222-2222-4222-8222-222222222222"
	runID := "33333333-3333-4333-8333-333333333333"
	if err := seedStore.CreateJob(StoredJob{
		ID:             jobID,
		Name:           "遗留任务",
		Enabled:        false,
		Schedule:       "0 * * * *",
		Payload:        contract.CronPayload{Mode: "inline", Runtime: "sh", Content: "echo ok"},
		RunAs:          "root",
		TimeoutSeconds: 60,
		OverlapPolicy:  "skip",
		Env:            []StoredEnv{},
	}); err != nil {
		t.Fatalf("CreateJob failed: %v", err)
	}
	if _, _, err := seedStore.CreateRun(StoredRun{
		ID:        runID,
		JobID:     jobID,
		Trigger:   "scheduled",
		Status:    "running",
		StartedAt: formatTimestamp(fixedNow.Add(-time.Minute)),
	}, ""); err != nil {
		t.Fatalf("CreateRun failed: %v", err)
	}
	_ = seedStore.Close()

	stack, err := Assemble(Deps{
		Available:      true,
		DBPath:         dbPath,
		LogsDir:        logsDir,
		AgentAuthorize: allowAgent,
		Now:            func() time.Time { return fixedNow },
	})
	if err != nil {
		t.Fatalf("Assemble failed: %v", err)
	}
	defer func() { _ = stack.Close(context.Background()) }()

	run, ok, err := stack.service.store.GetRun(jobID, runID)
	if err != nil || !ok {
		t.Fatalf("GetRun failed: %v", err)
	}
	if run.Status != "interrupted" || run.ErrorSummary == nil || *run.ErrorSummary != InterruptedReason {
		t.Fatalf("expected interrupted run after Assemble, got %+v", run)
	}
}

func TestCronScheduleTimezone(t *testing.T) {
	original := time.Local
	defer func() { time.Local = original }()
	for _, tc := range []struct{ zone, from, first, second string }{
		{"UTC", "2026-02-28T23:00:00Z", "2026-02-28T23:30:00Z", "2026-03-01T00:30:00Z"},
		{"Asia/Shanghai", "2026-02-28T15:00:00Z", "2026-02-28T23:30:00+08:00", "2026-03-01T00:30:00+08:00"},
		{"America/New_York", "2026-03-08T06:00:00Z", "2026-03-08T01:30:00-05:00", "2026-03-08T03:30:00-04:00"},
		{"America/New_York", "2026-11-01T05:00:00Z", "2026-11-01T01:30:00-04:00", "2026-11-01T01:30:00-05:00"},
	} {
		t.Run(tc.zone+tc.from, func(t *testing.T) {
			loc, err := time.LoadLocation(tc.zone)
			if err != nil {
				t.Fatal(err)
			}
			time.Local = loc
			instant, _ := time.Parse(time.RFC3339, tc.from)
			stack, _, _ := newTestStack(t, func(d *Deps) { d.Now = func() time.Time { return instant.In(loc) } })
			plan, err := stack.Agent.PreparePlan(t.Context(), "cron_create", []byte(`{"name":"校时","schedule":"30 * * * *","payload":{"mode":"inline","runtime":"sh","content":"echo ok"}}`))
			if err != nil {
				t.Fatal(err)
			}
			preview, err := stack.service.Preview(t.Context(), plan.Schedule)
			if err != nil || plan.Timezone != tc.zone || preview.Timezone != tc.zone || len(plan.NextRuns) != 3 || !reflect.DeepEqual(preview.NextRuns, plan.NextRuns) || plan.NextRuns[0] != tc.first || plan.NextRuns[1] != tc.second {
				t.Fatalf("审批时区 %q，预览 %+v，错误 %v", plan.Timezone, preview, err)
			}
			job := newTestJob("timezone", true, "skip", instant)
			job.Schedule = plan.Schedule
			if err := stack.service.store.CreateJob(job); err != nil {
				t.Fatal(err)
			}
			list, err := stack.service.List(t.Context())
			if err != nil || list.Timezone != tc.zone || len(list.Jobs) != 1 || list.Jobs[0].NextRunAt == nil || *list.Jobs[0].NextRunAt != tc.first {
				t.Fatal("列表与预览不一致", err)
			}
			entries, _ := stack.service.sched.recomputeEntries(instant.In(loc), nil)
			if !entries[job.ID].next.Equal(instant.Add(30 * time.Minute)) {
				t.Fatal("调度器下次时间与预览不一致")
			}
			for i, raw := range plan.NextRuns {
				at, err := time.Parse(time.RFC3339, raw)
				if err != nil || !at.Equal(instant.Add(30*time.Minute+time.Duration(i)*time.Hour)) {
					t.Fatalf("第 %d 次触发的绝对时刻不符 %s", i+1, raw)
				}
			}
		})
	}
}

func TestCronUnnamedLocalZone(t *testing.T) {
	original := time.Local
	defer func() { time.Local = original }()
	data, err := os.ReadFile("/usr/share/zoneinfo/America/New_York")
	if err != nil {
		t.Fatal(err)
	}
	loc, err := time.LoadLocationFromTZData("Local", data)
	if err != nil {
		t.Fatal(err)
	}
	time.Local = loc
	run := StoredRun{StartedAt: "2026-11-01T05:30:00Z"}
	finish := "2026-11-01T06:30:00Z"
	run.FinishedAt = &finish
	got := ToContractRun(run)
	if localTimezone() != "Local" || got.StartedAt != "2026-11-01T01:30:00-04:00" || *got.FinishedAt != "2026-11-01T01:30:00-05:00" || ToContractRunSummary(&run).StartedAt != got.StartedAt {
		t.Fatalf("时间偏移不符 %+v", got)
	}
	if run.StartedAt != "2026-11-01T05:30:00Z" || *run.FinishedAt != "2026-11-01T06:30:00Z" {
		t.Fatal("历史投影修改了原始 UTC 值")
	}
	time.Local = time.FixedZone("CST", 8*3600)
	if localTimezone() != "Local" || ToContractRun(run).StartedAt != "2026-11-01T13:30:00+08:00" {
		t.Fatal("含糊的缩写应由服务器提供逐时刻偏移")
	}
}

func TestAgentJobProjectionBudget(t *testing.T) {
	job := contract.ScheduledJob{ID: "j1", Name: "测试 <&>", Enabled: true, Payload: contract.CronPayload{Mode: "file", Args: []string{strings.Repeat("\x01", 64<<10)}}}
	item := SummarizeJob(job)
	list := AgentListResult{Jobs: []AgentJobSummary{item, item}, Timezone: "+08:00"}
	all, _ := json.Marshal(list)
	for _, test := range []struct {
		budget, count int
		cut           bool
	}{{len(all), 2, false}, {len(all) - 1, 1, true}, {80, 0, true}} {
		out, cut := list.ProjectToolResult(test.budget)
		b, err := json.Marshal(out)
		var result AgentListResult
		if err != nil || len(b) > test.budget || json.Unmarshal(b, &result) != nil || len(result.Jobs) != test.count || result.Truncated != test.cut || cut != test.cut {
			t.Fatalf("预算 %d 返回 %d 字节，截断 %v，条数 %d", test.budget, len(b), cut, len(result.Jobs))
		}
	}
	list.Truncated = true
	if _, cut := list.ProjectToolResult(256 << 10); !cut {
		t.Fatal("条数截断未传递")
	}
	detail := AgentJobDetail{Job: job}
	out, cut := detail.ProjectToolResult(256 << 10)
	raw, _ := json.Marshal(out)
	if !cut || !bytes.Contains(raw, []byte(`"truncated":true`)) || !bytes.Contains(raw, []byte(`"id":"j1"`)) || len(raw) > 256<<10 {
		t.Fatal("超大详情未返回可识别的摘要")
	}
	if _, cut := item.ProjectToolResult(512); cut {
		t.Fatal("大文件参数不应影响写入摘要")
	}
}

func TestAgentPartialUpdate(t *testing.T) {
	stack, _, _ := newTestStack(t, nil)
	ctx := t.Context()
	in := baseInlineInput()
	timeout := 123
	in.TimeoutSeconds = &timeout
	in.OverlapPolicy = "allow"
	in.WorkingDir = "/tmp"
	in.Description = "原备注"
	in.Env = []contract.CronEnvInput{{Key: "A", Value: "one"}, {Key: "B", Value: "two"}, {Key: "TOKEN", Secret: true, Value: "sensitive-fixture"}}
	job, err := stack.service.Create(ctx, in)
	if err != nil {
		t.Fatal(err)
	}
	prefix := `{"id":"` + job.ID + `"`
	for _, raw := range []string{`}`, `,"enabled":null}`, `,"runAs":""}`, `,"name":"a","name":"b"}`, `,"other":true}`, `,"payload":{"mode":"inline"}}`, `,"env":[{"key":"TOKEN","action":"remove"}]}`, `,"env":[{"key":"A"}]}`, `,"env":[{"key":"A","value":null}]}`, `,"env":[{"key":"A","action":"remove","value":"1"}]}`, `,"env":[{"key":"A","value":"1"},{"key":"A","value":"2"}]}`, `,"description":"原备注"}`} {
		if _, err := stack.Agent.PreparePlan(ctx, "cron_update", []byte(prefix+raw)); err == nil {
			t.Errorf("意外接受 %s", raw)
		}
	}
	raw := []byte(prefix + `,"name":"只改名称"}`)
	plan, err := stack.Agent.PreparePlan(ctx, "cron_update", raw)
	if err != nil {
		t.Fatal(err)
	}
	if len(plan.Diffs) != 1 || plan.Diffs[0].Field != "name" || len(plan.Env) != 2 || plan.RunAs != job.RunAs || plan.TimeoutSeconds != timeout || plan.WorkingDir != "/tmp" || plan.OverlapPolicy != "allow" {
		t.Fatal(plan)
	}
	raw = []byte(prefix + `,"env":[{"key":"A","value":"one\nB=two"},{"key":"B","action":"remove"}]}`)
	plan, err = stack.Agent.PreparePlan(ctx, "cron_update", raw)
	if err != nil || len(plan.Diffs) != 1 || plan.Diffs[0].Field != "env" || strings.Contains(plan.Diffs[0].After, "\n") || len(plan.Env) != 1 {
		t.Fatal(plan, err)
	}
	data, _ := json.Marshal(plan)
	if strings.Contains(string(data), "sensitive-fixture") {
		t.Fatal("审批计划含密钥")
	}
}

func TestCronDisabledCreatePlanBindsDescription(t *testing.T) {
	stack, _, _ := newTestStack(t, nil)
	raw := []byte(`{"name":"备份","enabled":false,"description":"仅手动","schedule":"0 0 * * *","payload":{"mode":"inline","runtime":"sh","content":"echo ok"}}`)
	plan, err := stack.Agent.PreparePlan(t.Context(), "cron_create", raw)
	if err != nil || len(plan.NextRuns) != 0 || plan.Description != "仅手动" {
		t.Fatal(plan, err)
	}
	plan.Description = ""
	if recomputeDigestForTest(t, plan) == plan.Digest {
		t.Fatal("备注没有绑定到审批摘要")
	}
}
