package app

import (
	"bufio"
	"context"
	"encoding/json"
	"fmt"
	"net/http"
	"net/http/httptest"
	"os"
	"path/filepath"
	"reflect"
	"regexp"
	goruntime "runtime"
	"strconv"
	"strings"
	"sync/atomic"
	"testing"
	"time"

	"elysian/server/internal/agent/harness"
	"elysian/server/internal/agent/harness/model"
	"elysian/server/internal/agent/harness/worker"
	"elysian/server/internal/auth"
	"elysian/server/internal/config"
	"elysian/server/internal/contract"
	"elysian/server/internal/paths"
)

func TestMain(m *testing.M) {
	if len(os.Args) > 1 && os.Args[1] == "__agent-worker" {
		if err := worker.Serve(os.Stdin, os.Stdout, os.Stderr); err != nil {
			os.Exit(2)
		}
		os.Exit(0)
	}
	os.Exit(m.Run())
}

type cronEpochCredentialsStore struct {
	username string
	epoch    string
}

func (c cronEpochCredentialsStore) Current() (*auth.PanelCredentials, error) {
	return &auth.PanelCredentials{
		Username:          c.username,
		PasswordChangedAt: c.epoch,
	}, nil
}

func (cronEpochCredentialsStore) Update(*auth.PanelCredentials, string, string) (*auth.PanelCredentials, error) {
	return nil, nil
}

func (cronEpochCredentialsStore) Write(string) (*auth.PanelCredentials, error) {
	return nil, nil
}

func redirectCronTestPaths(t *testing.T) string {
	t.Helper()
	root := t.TempDir()
	previous := paths.Default
	previousHome := paths.ElysianHome
	previousData := paths.DataDir
	previousLogs := paths.LogsDir
	previousState := paths.StateDir
	previousBackups := paths.BackupsDir
	previousTmp := paths.TmpDir
	previousConfig := paths.ConfigDir

	paths.ElysianHome = root
	paths.DataDir = filepath.Join(root, "data")
	paths.LogsDir = filepath.Join(root, "logs")
	paths.StateDir = filepath.Join(root, "state")
	paths.BackupsDir = filepath.Join(root, "backups")
	paths.TmpDir = filepath.Join(root, "tmp")
	paths.ConfigDir = filepath.Join(root, "config")
	paths.Default = paths.ElysianPaths{
		MetricsSqlite:          filepath.Join(paths.DataDir, "metrics.sqlite"),
		FirewallSqlite:         filepath.Join(paths.DataDir, "firewall.sqlite"),
		LogsSqlite:             filepath.Join(paths.LogsDir, "logs.sqlite"),
		CronSqlite:             filepath.Join(paths.DataDir, "cron.sqlite"),
		HarnessSqlite:          filepath.Join(paths.DataDir, paths.HarnessSQLiteFilename),
		AgentModels:            filepath.Join(paths.ConfigDir, "agent", "models.json"),
		AgentSkills:            filepath.Join(paths.ConfigDir, "agent", "skills.json"),
		AgentMCPServers:        filepath.Join(paths.ConfigDir, "agent", "mcp-servers.json"),
		AgentExecution:         filepath.Join(paths.ConfigDir, "agent", "execution.json"),
		AgentRuntime:           filepath.Join(paths.ConfigDir, "agent", "runtime.json"),
		SkillPackages:          filepath.Join(paths.DataDir, "skills"),
		AgentWorkspaces:        filepath.Join(paths.DataDir, "agent-workspaces"),
		SshdLog:                filepath.Join(paths.LogsDir, "sshd.log"),
		PanelPasswordAudit:     filepath.Join(paths.LogsDir, "panel-password-audit.jsonl"),
		PlatformLogsDir:        filepath.Join(paths.LogsDir, "platform"),
		CronLogsDir:            filepath.Join(paths.LogsDir, "cron"),
		SshChangedAt:           filepath.Join(paths.StateDir, "ssh-changed-at"),
		SshRootPasswordResetAt: filepath.Join(paths.StateDir, "ssh-root-password-reset-at"),
		PanelCredentials:       filepath.Join(paths.ConfigDir, "panel-credentials.json"),
		SsoReturnOrigins:       filepath.Join(paths.ConfigDir, "sso-return-origins.json"),
		PanelSessions:          filepath.Join(paths.StateDir, "panel-sessions.json"),
		WebsiteRuntimeCatalog:  filepath.Join(paths.StateDir, "website-runtime-catalog.json"),
		KeygenWorkspace:        filepath.Join(paths.TmpDir, "ssh-keygen"),
		CronTmpDir:             filepath.Join(paths.TmpDir, "cron"),
	}

	t.Cleanup(func() {
		paths.Default = previous
		paths.ElysianHome = previousHome
		paths.DataDir = previousData
		paths.LogsDir = previousLogs
		paths.StateDir = previousState
		paths.BackupsDir = previousBackups
		paths.TmpDir = previousTmp
		paths.ConfigDir = previousConfig
	})
	return root
}

func cronAdminRequest(method, target, body, sessionID string) *http.Request {
	req := sameOriginRequest(method, target, body)
	if sessionID != "" {
		req.Header.Set("Cookie", "elysian_session="+sessionID)
	}
	return req
}

func newCronAssemblyFixture(t *testing.T, bareMetal bool) (*Runtime, string, string) {
	t.Helper()
	root := redirectCronTestPaths(t)
	sessions := auth.NewMemorySessionStore(nil)
	const epoch = "epoch-cron-assembly-test"
	session, _, err := sessions.Create(epoch, "", "admin")
	if err != nil {
		t.Fatal(err)
	}
	cfg := &config.Config{
		ListenHost:   "127.0.0.1",
		BareMetal:    bareMetal,
		MountRoot:    filepath.Join(root, "mnt"),
		DockerSocket: filepath.Join(root, "absent-docker.sock"),
	}
	if err := os.MkdirAll(cfg.MountRoot, 0o700); err != nil {
		t.Fatal(err)
	}
	runtime, err := newAssembly(cfg, nil, auth.Deps{
		Enabled:     true,
		Credentials: cronEpochCredentialsStore{username: "admin", epoch: epoch},
		Sessions:    sessions,
	})
	if err != nil {
		t.Fatalf("newAssembly 失败：%v", err)
	}
	t.Cleanup(func() {
		ctx, cancel := context.WithTimeout(context.Background(), 5*time.Second)
		defer cancel()
		_ = runtime.Close(ctx)
	})
	return runtime, session.ID, root
}

func TestCronAssemblyLocalDemoUnavailable(t *testing.T) {
	runtime, sessionID, _ := newCronAssemblyFixture(t, false)

	rec := httptest.NewRecorder()
	runtime.ServeHTTP(rec, cronAdminRequest(http.MethodGet, "/api/cron/jobs", "", sessionID))
	if rec.Code != http.StatusServiceUnavailable {
		t.Fatalf("本地演示模式 GET /api/cron/jobs 状态码 = %d，期望 503：%s", rec.Code, rec.Body.String())
	}
	if rec.Body.String() != `{"error":"定时任务服务仅在宿主机或 Linux 开发容器内可用"}` {
		t.Fatalf("本地演示模式 503 文案不符：%s", rec.Body.String())
	}
	if _, err := os.Stat(paths.Default.CronSqlite); !os.IsNotExist(err) {
		t.Fatalf("本地演示模式不应创建 cron.sqlite 或启动调度器：%v", err)
	}
	ctx, cancel := context.WithTimeout(context.Background(), 5*time.Second)
	defer cancel()
	if err := runtime.Close(ctx); err != nil {
		t.Fatalf("关闭本地演示 Runtime 失败：%v", err)
	}
}

func TestCronAssemblyHTTPFlowAuditRedactionAndClose(t *testing.T) {
	baselineGoroutines := goruntime.NumGoroutine()
	runtime, sessionID, _ := newCronAssemblyFixture(t, true)

	const secretValue = "super-secret-cron-token-98765"
	createBody := fmt.Sprintf(`{
		"name":"装配集成脱敏测试",
		"description":"验证审计与日志脱敏",
		"enabled":false,
		"schedule":"0 4 * * *",
		"payload":{"mode":"inline","runtime":"sh","content":"printf 'token=%%s\\n' \"$MY_SECRET_TOKEN\""},
		"env":[{"key":"MY_SECRET_TOKEN","value":%q,"secret":true}]
	}`, secretValue)

	rec := httptest.NewRecorder()
	runtime.ServeHTTP(rec, cronAdminRequest(http.MethodPost, "/api/cron/jobs", createBody, sessionID))
	if rec.Code != http.StatusCreated {
		t.Fatalf("POST /api/cron/jobs 状态码 = %d，期望 201：%s", rec.Code, rec.Body.String())
	}
	if strings.Contains(rec.Body.String(), secretValue) {
		t.Fatalf("创建响应不得回显敏感环境变量明文：%s", rec.Body.String())
	}
	var created contract.ScheduledJob
	if err := json.Unmarshal(rec.Body.Bytes(), &created); err != nil {
		t.Fatalf("解析创建响应失败：%v", err)
	}
	if created.ID == "" {
		t.Fatal("创建响应缺少任务 ID")
	}

	// 验证操作审计写入 category="cron" 且不含敏感环境变量值。
	auditRec := httptest.NewRecorder()
	runtime.ServeHTTP(auditRec, cronAdminRequest(http.MethodGet, "/api/logs/operation", "", sessionID))
	if auditRec.Code != http.StatusOK {
		t.Fatalf("GET /api/logs/operation 状态码 = %d：%s", auditRec.Code, auditRec.Body.String())
	}
	if strings.Contains(auditRec.Body.String(), secretValue) {
		t.Fatalf("操作审计不得包含敏感环境变量明文：%s", auditRec.Body.String())
	}
	var auditReport struct {
		Entries []struct {
			Category string `json:"category"`
			Action   string `json:"action"`
			Method   string `json:"method"`
			Path     string `json:"path"`
			Result   string `json:"result"`
		} `json:"entries"`
	}
	if err := json.Unmarshal(auditRec.Body.Bytes(), &auditReport); err != nil {
		t.Fatalf("解析操作审计失败：%v", err)
	}
	foundAudit := false
	for _, entry := range auditReport.Entries {
		if entry.Category == "cron" && entry.Method == http.MethodPost && entry.Path == "/api/cron/jobs" && entry.Result == "success" {
			foundAudit = true
			break
		}
	}
	if !foundAudit {
		t.Fatalf("未找到 category=cron 的创建操作审计：%+v", auditReport.Entries)
	}

	// 手动触发执行并等待结束。
	runRec := httptest.NewRecorder()
	runtime.ServeHTTP(runRec, cronAdminRequest(http.MethodPost, "/api/cron/jobs/"+created.ID+"/run", `{}`, sessionID))
	if runRec.Code != http.StatusAccepted {
		t.Fatalf("POST /api/cron/jobs/%s/run 状态码 = %d，期望 202：%s", created.ID, runRec.Code, runRec.Body.String())
	}
	var accepted contract.ScheduledRun
	if err := json.Unmarshal(runRec.Body.Bytes(), &accepted); err != nil {
		t.Fatalf("解析触发响应失败：%v", err)
	}
	if accepted.ID == "" {
		t.Fatal("触发响应缺少 runId")
	}

	deadline := time.Now().Add(10 * time.Second)
	var finalRun contract.ScheduledRun
	for time.Now().Before(deadline) {
		listRec := httptest.NewRecorder()
		runtime.ServeHTTP(listRec, cronAdminRequest(http.MethodGet, "/api/cron/jobs/"+created.ID+"/runs", "", sessionID))
		if listRec.Code != http.StatusOK {
			t.Fatalf("GET runs 状态码 = %d：%s", listRec.Code, listRec.Body.String())
		}
		var runsBody struct {
			Runs []contract.ScheduledRun `json:"runs"`
		}
		if err := json.Unmarshal(listRec.Body.Bytes(), &runsBody); err != nil {
			t.Fatalf("解析 runs 失败：%v", err)
		}
		if len(runsBody.Runs) > 0 && runsBody.Runs[0].ID == accepted.ID && runsBody.Runs[0].Status != "running" {
			finalRun = runsBody.Runs[0]
			break
		}
		time.Sleep(50 * time.Millisecond)
	}
	if finalRun.Status != "succeeded" {
		t.Fatalf("定时任务执行未成功：%+v", finalRun)
	}

	// 读取执行日志并验证敏感值被脱敏为 *** 且无原文。
	logRec := httptest.NewRecorder()
	runtime.ServeHTTP(logRec, cronAdminRequest(http.MethodGet, "/api/cron/jobs/"+created.ID+"/runs/"+accepted.ID+"/logs", "", sessionID))
	if logRec.Code != http.StatusOK {
		t.Fatalf("GET logs 状态码 = %d：%s", logRec.Code, logRec.Body.String())
	}
	var logPage contract.CronRunLogsPage
	if err := json.Unmarshal(logRec.Body.Bytes(), &logPage); err != nil {
		t.Fatalf("解析执行日志失败：%v", err)
	}
	joinedLogs := strings.Join(logPage.Lines, "\n")
	if strings.Contains(joinedLogs, secretValue) {
		t.Fatalf("执行日志仍含敏感环境变量原文：%q", joinedLogs)
	}
	if !strings.Contains(joinedLogs, "token=***") {
		t.Fatalf("执行日志未按预期脱敏为 ***：%q", joinedLogs)
	}

	closeCtx, cancel := context.WithTimeout(context.Background(), 5*time.Second)
	defer cancel()
	if err := runtime.Close(closeCtx); err != nil {
		t.Fatalf("Runtime.Close 失败：%v", err)
	}

	// 确认后台 goroutine 在关闭后收敛，无调度器或日志巡检泄漏。
	leakDeadline := time.Now().Add(2 * time.Second)
	for goruntime.NumGoroutine() > baselineGoroutines+2 && time.Now().Before(leakDeadline) {
		time.Sleep(25 * time.Millisecond)
	}
	if got := goruntime.NumGoroutine(); got > baselineGoroutines+2 {
		t.Fatalf("关闭 Runtime 后存在潜在 goroutine 泄漏：before=%d after=%d", baselineGoroutines, got)
	}
}

func TestCronAssemblyElyApprovalFlow(t *testing.T) {
	// 启动本地受控 OpenAI 兼容模型服务（仅替身模型响应，后端其余链路全真装配）。
	var normalTurn atomic.Int32
	var searched atomic.Bool
	var modelCalls atomic.Int32
	var lastModelError atomic.Value
	var lastToolChoice atomic.Value
	var lastToolNames atomic.Value
	revisionPattern := regexp.MustCompile(`revision=(\d+)`)
	modelServer := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		modelCalls.Add(1)
		var req struct {
			ToolChoice json.RawMessage `json:"tool_choice"`
			Tools      []struct {
				Function struct {
					Name string `json:"name"`
				} `json:"function"`
			} `json:"tools"`
			Messages []struct {
				Content json.RawMessage `json:"content"`
			} `json:"messages"`
		}
		if err := json.NewDecoder(r.Body).Decode(&req); err != nil {
			lastModelError.Store(err.Error())
			http.Error(w, err.Error(), http.StatusBadRequest)
			return
		}
		lastToolChoice.Store(string(req.ToolChoice))
		names := make([]string, 0, len(req.Tools))
		for _, tool := range req.Tools {
			names = append(names, tool.Function.Name)
		}
		lastToolNames.Store(strings.Join(names, ","))
		w.Header().Set("Content-Type", "application/json")
		if strings.Contains(string(req.ToolChoice), "store_working_memory") {
			rev := 0
			for _, msg := range req.Messages {
				if match := revisionPattern.FindStringSubmatch(string(msg.Content)); len(match) == 2 {
					rev, _ = strconv.Atoi(match[1])
				}
			}
			args, _ := json.Marshal(map[string]any{
				"expectedRevision": rev,
				"constraints":      []string{},
				"facts":            []any{},
				"todos":            []string{},
				"openQuestions":    []string{},
				"summary":          "已记录定时任务创建进度",
			})
			_ = json.NewEncoder(w).Encode(map[string]any{
				"choices": []map[string]any{{
					"index": 0,
					"message": map[string]any{
						"role":    "assistant",
						"content": nil,
						"tool_calls": []map[string]any{{
							"id":   "mem-1",
							"type": "function",
							"function": map[string]string{
								"name":      "store_working_memory",
								"arguments": string(args),
							},
						}},
					},
					"finish_reason": "tool_calls",
				}},
			})
			return
		}
		hasCronCreate := false
		hasToolSearch := false
		for _, tool := range req.Tools {
			if tool.Function.Name == "cron_create" {
				hasCronCreate = true
			}
			if tool.Function.Name == "tool_search" {
				hasToolSearch = true
			}
		}
		if hasCronCreate && normalTurn.Add(1) == 1 {
			createArgs, _ := json.Marshal(map[string]any{
				"name":     "Ely 创建的定时任务",
				"schedule": "0 3 * * *",
				"payload": map[string]any{
					"mode":    "inline",
					"runtime": "sh",
					"content": "echo ely-cron-ok",
				},
			})
			_ = json.NewEncoder(w).Encode(map[string]any{
				"choices": []map[string]any{{
					"index": 0,
					"message": map[string]any{
						"role":    "assistant",
						"content": nil,
						"tool_calls": []map[string]any{{
							"id":   "cron-call-1",
							"type": "function",
							"function": map[string]string{
								"name":      "cron_create",
								"arguments": string(createArgs),
							},
						}},
					},
					"finish_reason": "tool_calls",
				}},
			})
			return
		}
		if !hasCronCreate && hasToolSearch && string(req.ToolChoice) != `"none"` && searched.CompareAndSwap(false, true) {
			_ = json.NewEncoder(w).Encode(map[string]any{
				"choices": []map[string]any{{
					"index": 0,
					"message": map[string]any{
						"role":    "assistant",
						"content": nil,
						"tool_calls": []map[string]any{{
							"id":   "search-cron-1",
							"type": "function",
							"function": map[string]string{
								"name":      "tool_search",
								"arguments": `{"query":"cron_create"}`,
							},
						}},
					},
					"finish_reason": "tool_calls",
				}},
			})
			return
		}
		_ = json.NewEncoder(w).Encode(map[string]any{
			"choices": []map[string]any{{
				"index": 0,
				"message": map[string]any{
					"role":    "assistant",
					"content": "定时任务已创建",
				},
				"finish_reason": "stop",
			}},
		})
	}))
	defer modelServer.Close()

	// 先在隔离路径预置模型配置，再装配完整面板 Runtime。
	root := redirectCronTestPaths(t)
	modelStore, err := model.Open(paths.Default.AgentModels)
	if err != nil {
		t.Fatalf("打开模型配置失败：%v", err)
	}
	secret := "cron-test-key"
	profile, err := modelStore.Create(model.Input{
		Provider:      model.ProviderOpenAICompatible,
		APIFormat:     model.FormatChatCompletions,
		BaseURL:       modelServer.URL + "/v1",
		Model:         "cron-assembly-model",
		ContextTokens: 65536,
		OutputTokens:  4096,
		Capabilities:  model.Capabilities{Text: true, Tools: true, Source: "manual"},
		Active:        true,
		Credential:    &secret,
	})
	if err != nil {
		t.Fatalf("写入测试模型配置失败：%v", err)
	}

	sessions := auth.NewMemorySessionStore(nil)
	const epoch = "epoch-cron-ely-test"
	session, _, err := sessions.Create(epoch, "", "admin")
	if err != nil {
		t.Fatal(err)
	}
	cfg := &config.Config{
		ListenHost:   "127.0.0.1",
		BareMetal:    true,
		MountRoot:    filepath.Join(root, "mnt"),
		DockerSocket: filepath.Join(root, "absent-docker.sock"),
	}
	if err := os.MkdirAll(cfg.MountRoot, 0o700); err != nil {
		t.Fatal(err)
	}
	runtime, err := newAssembly(cfg, nil, auth.Deps{
		Enabled:     true,
		Credentials: cronEpochCredentialsStore{username: "admin", epoch: epoch},
		Sessions:    sessions,
	})
	if err != nil {
		t.Fatalf("newAssembly 失败：%v", err)
	}
	t.Cleanup(func() {
		ctx, cancel := context.WithTimeout(context.Background(), 5*time.Second)
		defer cancel()
		_ = runtime.Close(ctx)
	})

	// 创建会话并提交 full 权限模式任务。
	sessBody, _ := json.Marshal(harness.CreateSessionInput{
		Title:          "Ely 定时任务装配测试",
		ModelProfileID: profile.ID,
		ModelRevision:  profile.Revision,
	})
	sessRec := httptest.NewRecorder()
	runtime.ServeHTTP(sessRec, cronAdminRequest(http.MethodPost, "/api/agent/sessions", string(sessBody), session.ID))
	if sessRec.Code != http.StatusCreated && sessRec.Code != http.StatusOK {
		t.Fatalf("创建会话失败：%d %s", sessRec.Code, sessRec.Body.String())
	}
	var agentSession harness.Session
	if err := json.Unmarshal(sessRec.Body.Bytes(), &agentSession); err != nil {
		t.Fatalf("解析会话失败：%v", err)
	}

	taskBody, _ := json.Marshal(harness.AgentInput{
		RequestID:         "ely-cron-create-full",
		Content:           "帮我创建一个每天凌晨 3 点执行的定时任务",
		AuthorizationMode: harness.AuthorizationOnDemand,
		ExtensionMode:     "enabled",
		PermissionMode:    harness.PermissionFull,
	})
	taskRec := httptest.NewRecorder()
	runtime.ServeHTTP(taskRec, cronAdminRequest(http.MethodPost, "/api/agent/sessions/"+agentSession.ID+"/tasks", string(taskBody), session.ID))
	if taskRec.Code != http.StatusAccepted {
		t.Fatalf("提交 Ely 任务失败：%d %s", taskRec.Code, taskRec.Body.String())
	}
	var run harness.Run
	if err := json.Unmarshal(taskRec.Body.Bytes(), &run); err != nil {
		t.Fatalf("解析 Run 失败：%v", err)
	}

	// 即使在 full 模式下，cron_create 也必须停在待审批状态并冻结 5 分钟有效的 CronPlan。
	var pending harness.Approval
	var lastRun harness.Run
	var lastApprovals []harness.Approval
	waitDeadline := time.Now().Add(15 * time.Second)
	for time.Now().Before(waitDeadline) {
		appRec := httptest.NewRecorder()
		runtime.ServeHTTP(appRec, cronAdminRequest(http.MethodGet, "/api/agent/approvals?runId="+run.ID, "", session.ID))
		if appRec.Code != http.StatusOK {
			t.Fatalf("查询审批失败：%d %s", appRec.Code, appRec.Body.String())
		}
		var approvals []harness.Approval
		if err := json.Unmarshal(appRec.Body.Bytes(), &approvals); err != nil {
			t.Fatalf("解析审批列表失败：%v", err)
		}
		lastApprovals = approvals
		if len(approvals) > 0 && approvals[0].Decision == "" {
			pending = approvals[0]
			break
		}
		runRec := httptest.NewRecorder()
		runtime.ServeHTTP(runRec, cronAdminRequest(http.MethodGet, "/api/agent/runs/"+run.ID, "", session.ID))
		var current harness.Run
		if json.Unmarshal(runRec.Body.Bytes(), &current) == nil {
			lastRun = current
			if current.Status == harness.StateFailed || current.Status == harness.StateSucceeded {
				opsRec := httptest.NewRecorder()
				runtime.ServeHTTP(opsRec, cronAdminRequest(http.MethodGet, "/api/agent/runs/"+run.ID+"/operations", "", session.ID))
				t.Fatalf("运行未等待审批即结束：status=%s endReason=%s err=%+v lastToolChoice=%v lastToolNames=%v ops=%s", current.Status, current.EndReason, current.Error, lastToolChoice.Load(), lastToolNames.Load(), opsRec.Body.String())
			}
		}
		time.Sleep(50 * time.Millisecond)
	}
	if pending.ID == "" {
		t.Fatalf("超时未产生 cron_create 待审批记录：modelCalls=%d normalTurn=%d lastModelErr=%v lastRun=%+v approvals=%+v", modelCalls.Load(), normalTurn.Load(), lastModelError.Load(), lastRun, lastApprovals)
	}
	if pending.Access != nil {
		t.Fatalf("cron_create 审批不得挂长期 AccessRequest：%+v", pending.Access)
	}
	if pending.Operation.CronPlan == nil || pending.Operation.CronPlan.Action != "cron_create" || pending.Operation.CronPlan.Digest == "" {
		t.Fatalf("cron_create 审批缺少冻结 CronPlan：%+v", pending.Operation.CronPlan)
	}
	createdAt, err := time.Parse(time.RFC3339Nano, pending.CreatedAt)
	if err != nil {
		t.Fatalf("解析审批 createdAt 失败：%v", err)
	}
	expiresAt, err := time.Parse(time.RFC3339Nano, pending.ExpiresAt)
	if err != nil {
		t.Fatalf("解析审批 expiresAt 失败：%v", err)
	}
	if ttl := expiresAt.Sub(createdAt); ttl < 5*time.Minute || ttl > 5*time.Minute+5*time.Second {
		t.Fatalf("cron_create 审批有效期 = %s，期望约 5m", ttl)
	}

	// 两个独立页面在批准前完成订阅，均须收到已提交的任务变更。
	server := httptest.NewServer(runtime)
	defer server.Close()
	client := server.Client()
	client.Timeout = 20 * time.Second
	var streams []*bufio.Scanner
	for range 2 {
		req, err := http.NewRequest(http.MethodGet, server.URL+"/api/cron/events", nil)
		if err != nil {
			t.Fatal(err)
		}
		req.AddCookie(&http.Cookie{Name: "elysian_session", Value: session.ID})
		resp, err := client.Do(req)
		if err != nil {
			t.Fatal(err)
		}
		defer resp.Body.Close()
		if resp.StatusCode != http.StatusOK || !strings.HasPrefix(resp.Header.Get("Content-Type"), "text/event-stream") {
			t.Fatalf("订阅失败：%d", resp.StatusCode)
		}
		scan := bufio.NewScanner(resp.Body)
		if !scan.Scan() || !strings.HasPrefix(scan.Text(), "retry:") || !scan.Scan() {
			t.Fatal("未收到订阅初始帧", scan.Err())
		}
		streams = append(streams, scan)
	}

	// 面板登录管理员批准后，真实创建定时任务并推进运行至 succeeded。
	decideRec := httptest.NewRecorder()
	runtime.ServeHTTP(decideRec, cronAdminRequest(http.MethodPost, "/api/agent/approvals/"+pending.ID+"/decision", `{"decision":"approved"}`, session.ID))
	if decideRec.Code != http.StatusOK {
		t.Fatalf("批准 cron_create 失败：%d %s", decideRec.Code, decideRec.Body.String())
	}

	finishDeadline := time.Now().Add(15 * time.Second)
	var finalRun harness.Run
	for time.Now().Before(finishDeadline) {
		runRec := httptest.NewRecorder()
		runtime.ServeHTTP(runRec, cronAdminRequest(http.MethodGet, "/api/agent/runs/"+run.ID, "", session.ID))
		if runRec.Code != http.StatusOK {
			t.Fatalf("查询运行失败：%d %s", runRec.Code, runRec.Body.String())
		}
		if err := json.Unmarshal(runRec.Body.Bytes(), &finalRun); err != nil {
			t.Fatalf("解析运行失败：%v", err)
		}
		if finalRun.Status == harness.StateSucceeded || finalRun.Status == harness.StateFailed {
			break
		}
		time.Sleep(50 * time.Millisecond)
	}
	if finalRun.Status != harness.StateSucceeded {
		t.Fatalf("批准后 Ely 运行未成功：status=%s endReason=%s err=%+v", finalRun.Status, finalRun.EndReason, finalRun.Error)
	}

	// 经 GET /api/cron/jobs 读回真实落库的定时任务。
	jobsRec := httptest.NewRecorder()
	runtime.ServeHTTP(jobsRec, cronAdminRequest(http.MethodGet, "/api/cron/jobs", "", session.ID))
	if jobsRec.Code != http.StatusOK {
		t.Fatalf("GET /api/cron/jobs 失败：%d %s", jobsRec.Code, jobsRec.Body.String())
	}
	var report contract.ScheduledJobListReport
	if err := json.Unmarshal(jobsRec.Body.Bytes(), &report); err != nil {
		t.Fatalf("解析任务列表失败：%v", err)
	}
	found := false
	for _, job := range report.Jobs {
		if job.Name == "Ely 创建的定时任务" && job.Schedule == "0 3 * * *" {
			found = true
			break
		}
	}
	if !found {
		t.Fatalf("GET /api/cron/jobs 未读回 Ely 创建的任务：%+v", report.Jobs)
	}
	for _, scan := range streams {
		if !scan.Scan() || scan.Text() != `data: {"jobId":"`+report.Jobs[0].ID+`","kind":"created"}` {
			t.Fatal("Ely 写入通知与已提交事实不符", scan.Err())
		}
	}
	if err := runtime.DrainConnections(t.Context()); err != nil {
		t.Fatal(err)
	}
	for _, scan := range streams {
		for scan.Scan() {
			if scan.Text() != "" {
				t.Fatal("关停期间仍发送事件")
			}
		}
		if err := scan.Err(); err != nil {
			t.Fatal(err)
		}
	}
	retry := httptest.NewRecorder()
	runtime.ServeHTTP(retry, cronAdminRequest("GET", "/api/cron/events", "", session.ID))
	if retry.Code != 503 {
		t.Fatalf("排空时仍接收订阅：%d", retry.Code)
	}
}

func TestCronAssemblyLargeJobBodies(t *testing.T) {
	rt, session, _ := newCronAssemblyFixture(t, true)
	args := make([]string, 64)
	for i := range args {
		args[i] = strings.Repeat("\x01", 4096)
	}
	for i, payload := range []contract.CronPayload{
		{Mode: "file", FilePath: "/bin/sh", Args: args},
		{Mode: "inline", Runtime: "sh", Content: "echo " + strings.Repeat("\x01", 65531)},
	} {
		raw, err := json.Marshal(map[string]any{"name": fmt.Sprintf("大任务%d", i), "schedule": "0 4 * * *", "enabled": false, "payload": payload})
		if err != nil {
			t.Fatal(err)
		}
		body := string(raw) + strings.Repeat(" ", (2<<20)-len(raw))
		req := cronAdminRequest(http.MethodPost, "/api/cron/jobs", body, session)
		if i == 1 {
			req.ContentLength = -1
		}
		rec := httptest.NewRecorder()
		rt.ServeHTTP(rec, req)
		if rec.Code != 201 {
			t.Fatalf("第%d个任务在预算内返回 %d：%.140s", i, rec.Code, rec.Body.String())
		}
		var got contract.ScheduledJob
		if json.Unmarshal(rec.Body.Bytes(), &got) != nil || got.Payload.Content != payload.Content || !reflect.DeepEqual(got.Payload.Args, payload.Args) {
			t.Fatal("载体未完整回读")
		}
		req = cronAdminRequest(http.MethodPut, "/api/cron/jobs/"+got.ID, body+" ", session)
		if i == 1 {
			req.ContentLength = -1
		}
		rec = httptest.NewRecorder()
		rt.ServeHTTP(rec, req)
		if rec.Code != 413 {
			t.Fatalf("任务超过上限一字节：%d", rec.Code)
		}
	}
}
