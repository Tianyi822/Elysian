package harness

import (
	"bytes"
	"context"
	"encoding/json"
	"errors"
	"mime/multipart"
	"net/http"
	"net/http/httptest"
	"os"
	"path/filepath"
	"runtime"
	"sync/atomic"
	"testing"

	"elysian/server/internal/agent/harness/model"
	"elysian/server/internal/agent/harness/toolbridge"
	"elysian/server/internal/agent/harness/worker"
	"elysian/server/internal/agent/tools"
	filetools "elysian/server/internal/agent/tools/files"
	"elysian/server/internal/files"
	"elysian/server/internal/security"

	"github.com/go-chi/chi/v5"
)

func agentHTTPJSON[T any](t *testing.T, handler http.Handler, method, path string, input any, status int) T {
	t.Helper()
	var body []byte
	if input != nil {
		var err error
		body, err = json.Marshal(input)
		if err != nil {
			t.Fatal(err)
		}
	}
	response := runtimeRouteRequest(handler, method, path, string(body))
	if response.Code != status {
		t.Fatalf("%s %s 返回 %d，期望 %d：%s", method, path, response.Code, status, response.Body.String())
	}
	var result T
	if err := json.Unmarshal(response.Body.Bytes(), &result); err != nil {
		t.Fatalf("%s %s 回执无效：%v", method, path, err)
	}
	return result
}

func uploadAgentImageHTTP(t *testing.T, handler http.Handler, png []byte) MessageAttachment {
	t.Helper()
	var body bytes.Buffer
	writer := multipart.NewWriter(&body)
	part, err := writer.CreateFormFile("file", "测试.png")
	if err != nil {
		t.Fatal(err)
	}
	if _, err := part.Write(png); err != nil {
		t.Fatal(err)
	}
	if err := writer.Close(); err != nil {
		t.Fatal(err)
	}
	req := httptest.NewRequest("POST", "http://localhost/api/agent/attachments", &body)
	req.Header.Set("Origin", "http://localhost")
	req.Header.Set("Content-Type", writer.FormDataContentType())
	router := chi.NewRouter()
	router.Mount("/api/agent", handler)
	response := httptest.NewRecorder()
	router.ServeHTTP(response, req)
	var uploaded struct{ Items []MessageAttachment }
	if response.Code != http.StatusCreated || json.Unmarshal(response.Body.Bytes(), &uploaded) != nil || len(uploaded.Items) != 1 || uploaded.Items[0].ID == "" {
		t.Fatalf("图片上传回执无效：%d %s", response.Code, response.Body.String())
	}
	return uploaded.Items[0]
}

// 真实 Harness、SQLite/JSONL、HTTP 路由和 worker 子进程；替身只提供受控模型响应。
func TestWebHTTPImagesEditsHistoryAndCancellation(t *testing.T) {
	bridge, extensions, _ := httpFileIntegrationTools(t)
	var sawImage atomic.Bool
	var block atomic.Bool
	var blockedInference atomic.Bool
	var ask atomic.Bool
	m, s, _ := agentManager(t, func(ctx context.Context, _ model.Profile, request model.Request) (model.Response, error) {
		if request.ToolChoice == "store_working_memory" {
			return usageReply(memoryReply(request), 20, 10), nil
		}
		if block.Load() {
			blockedInference.Store(true)
			<-ctx.Done()
			return model.Response{}, ctx.Err()
		}
		if ask.CompareAndSwap(true, false) {
			return userInputReply(questionFixture), nil
		}
		for _, message := range request.Messages {
			if len(message.Images) > 0 {
				sawImage.Store(true)
			}
		}
		response := usageReply(finalReply("实际内核公开答复"), 100, 20)
		response.Reasoning = "历史完整思考"
		zero := 0
		response.Usage.CachedTokens = &zero
		return response, nil
	}, func(d *Deps) {
		d.Tools, d.Catalog = bridge, extensions
		d.Spawn = func(ctx context.Context) (worker.Process, error) {
			return worker.Spawn(ctx, worker.Options{Path: os.Args[0], Args: []string{"-test.run=^TestRuntimeWorkerHelper$"}, Env: []string{"HOME=/tmp", "ELYSIAN_RUNTIME_TEST_CHILD=1"}})
		}
	})
	router := m.Router()
	sessionPath := "/sessions/" + s.ID
	agentHTTPJSON[Session](t, router, "PUT", sessionPath+"/title", RenameSessionInput{Title: "Web 对话"}, http.StatusOK)
	session := agentHTTPJSON[Session](t, router, "GET", sessionPath, nil, http.StatusOK)
	if session.Title != "Web 对话" {
		t.Fatalf("会话标题未更新：%+v", session)
	}
	secret := "controlled-provider"
	profile, err := m.deps.Profiles.Create(model.Input{Provider: model.ProviderOpenAICompatible, APIFormat: model.FormatChatCompletions, BaseURL: "http://127.0.0.1:9/v1", Model: "image-model", ContextTokens: 65536, OutputTokens: 4096, Capabilities: model.Capabilities{Text: true, Tools: true, Image: true, Source: "manual"}, Active: true, Credential: &secret})
	if err != nil {
		t.Fatal(err)
	}
	agentHTTPJSON[Session](t, router, "PUT", sessionPath+"/model", SwitchModelInput{ModelProfileID: profile.ID, ModelRevision: profile.Revision}, http.StatusOK)
	raw := testPNGBytes(t, 2, 3)
	image := uploadAgentImageHTTP(t, router, raw)
	first := agentHTTPJSON[Run](t, router, "POST", sessionPath+"/tasks", AgentInput{
		RequestID: "web-image-first", Content: "查看图片", Attachments: []AttachmentRef{{ID: image.ID}},
		AuthorizationMode: "on-demand", ExtensionMode: "enabled",
	}, http.StatusAccepted)
	finished := runtimeFinished(t, m, first.ID)
	if finished.Status != StateSucceeded || !sawImage.Load() {
		t.Fatalf("图片未到实际内核：%+v", finished)
	}
	found := agentHTTPJSON[Page[Run]](t, router, "GET", "/runs?sessionId="+s.ID+"&requestId=web-image-first", nil, http.StatusOK)
	if len(found.Items) != 1 || found.Items[0].ID != first.ID {
		t.Fatalf("精确 pending 回读失败：%+v", found)
	}
	messages := agentHTTPJSON[Page[Message]](t, router, "GET", sessionPath+"/messages", nil, http.StatusOK)
	var user Message
	for _, msg := range messages.Items {
		if msg.Role == "user" {
			user = msg
		}
	}
	if len(user.Attachments) != 1 {
		t.Fatal("公开消息未带图片引用")
	}
	exported := runtimeRouteRequest(router, "GET", "/attachments/"+image.ID, "")
	if exported.Code != http.StatusOK || !bytes.Equal(raw, exported.Body.Bytes()) {
		t.Fatal("已发送图片无法导出")
	}
	continuePath := "/tasks/" + first.TaskID + "/runs"
	edited := agentHTTPJSON[Run](t, router, "POST", continuePath, AgentInput{
		RequestID: "web-edit", Content: "编辑后的图片问题", ReplaceMessageID: user.ID,
		Attachments: []AttachmentRef{{ID: image.ID}}, AuthorizationMode: "on-demand", ExtensionMode: "enabled",
	}, http.StatusAccepted)
	if done := runtimeFinished(t, m, edited.ID); done.Status != StateSucceeded {
		t.Fatalf("编辑失败：%+v", done)
	}
	public := agentHTTPJSON[Page[Message]](t, router, "GET", sessionPath+"/messages", nil, http.StatusOK)
	for _, msg := range public.Items {
		if msg.ID == user.ID {
			t.Fatal("被替换轮次重新混入 Web 公开历史")
		}
	}
	requests := agentHTTPJSON[Page[ModelRequestRecord]](t, router, "GET", "/runs/"+first.ID+"/model-requests", nil, http.StatusOK)
	foundReasoning := false
	for _, request := range requests.Items {
		if request.Response != nil && request.Response.Reasoning == "历史完整思考" {
			foundReasoning = true
		}
	}
	if !foundReasoning {
		t.Fatal("旧 Run 完整思考无法回读")
	}
	timeline := agentHTTPJSON[ChatTimelineSnapshot](t, router, "GET", "/runs/"+edited.ID+"/timeline", nil, http.StatusOK)
	if timeline.Usage.ActualTokens == nil {
		t.Fatalf("实际用量未返回：%+v", timeline)
	}
	block.Store(true)
	running := agentHTTPJSON[Run](t, router, "POST", continuePath, AgentInput{RequestID: "web-cancel", Content: "等待并取消"}, http.StatusAccepted)
	runtimeEventually(t, blockedInference.Load)
	agentHTTPJSON[Run](t, router, "POST", "/runs/"+running.ID+"/cancel", struct{}{}, http.StatusAccepted)
	if done := runtimeFinished(t, m, running.ID); done.Status != StateCancelled {
		t.Fatalf("取消未收敛：%+v", done)
	}
	runtimeEventually(t, func() bool { return m.Info().Agent.Available })
	block.Store(false)
	ask.Store(true)
	waiting := agentHTTPJSON[Run](t, router, "POST", continuePath, AgentInput{RequestID: "web-input", Content: "请确认范围"}, http.StatusAccepted)
	question := waitUserInput(t, m, waiting.ID)
	receipt := agentHTTPJSON[UserInputReceipt](t, router, "POST", "/runs/"+waiting.ID+"/user-inputs/"+question.ID+"/answer", AnswerUserInput{
		RequestID: "web-answer", Answers: map[string]UserInputAnswer{"scope": {OptionID: "panel"}, "period": {Text: "最近一次采样"}},
	}, http.StatusOK)
	if receipt.UserInput.Status != "answered" || receipt.Run.ID != waiting.ID {
		t.Fatalf("澄清回答未续接原 Run：%+v", receipt)
	}
	if done := runtimeFinished(t, m, waiting.ID); done.Status != StateSucceeded {
		t.Fatalf("澄清未完成：%+v", done)
	}
}

// 文件门面、能力目录和授权检查沿用生产实现，只写容器内的隔离业务目录。
func httpFileIntegrationTools(t *testing.T) (*toolbridge.Bridge, *Extensions, string) {
	t.Helper()
	if runtime.GOOS != "linux" || os.Geteuid() != 0 {
		t.Skip("真实文件授权验收要求 Linux root 测试容器")
	}
	mount, err := os.MkdirTemp("/var/lib", "ely-http-integration-")
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { _ = os.RemoveAll(mount) })
	root := filepath.Join(mount, "business")
	if err = os.Mkdir(root, 0700); err != nil {
		t.Fatal(err)
	}
	facade, err := files.NewAgentFacade(files.Deps{Available: true, Accounts: security.NewSystemAccounts()}, files.AgentOptions{
		Authorize: func(ctx context.Context) error { return tools.ConsumeBackend(ctx, tools.DispatchID(ctx)) },
		ResolveRoot: func(ctx context.Context, _ string, _ bool) (files.AgentRootAuthorization, error) {
			op, ok := tools.Payload(ctx).(Operation)
			if !ok || op.FileRoot == nil || op.Authorization == nil {
				return files.AgentRootAuthorization{}, errors.New("缺少文件派发授权")
			}
			identity := op.FileRoot
			return files.AgentRootAuthorization{Path: identity.Path, Writable: identity.Writable, Device: identity.Device, Inode: identity.Inode}, nil
		},
	})
	if err != nil {
		t.Fatal(err)
	}
	bridge, err := toolbridge.NewWithPlugins(nil, filetools.Plugin(filetools.Deps{Facade: facade}, filetools.Config{}))
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() {
		if err := bridge.Close(context.Background()); err != nil {
			t.Error(err)
		}
	})
	extensions := &Extensions{MountRoot: mount, InspectFileRoot: func(_ context.Context, path string, write bool) (FileRootIdentity, error) {
		identity, err := files.InspectAgentRoot(files.AgentRoot{Path: path, Writable: write})
		return FileRootIdentity{Path: identity.Path, Writable: identity.Writable, Device: identity.Device, Inode: identity.Inode}, err
	}}
	return bridge, extensions, root
}

func TestWebHTTPApprovalDispatchesRealFileToolWithoutSessionAuthorization(t *testing.T) {
	for _, mode := range []string{"ask", "assist", "full"} {
		t.Run(mode, func(t *testing.T) {
			ctx := context.Background()
			bridge, extensions, root := httpFileIntegrationTools(t)
			var count atomic.Int32
			m, s, _ := agentManager(t, func(_ context.Context, _ model.Profile, r model.Request) (model.Response, error) {
				if r.ToolChoice == "store_working_memory" {
					return memoryReply(r), nil
				}
				if missingOperationTools(r, "file_write") {
					return searchReply("file_write"), nil
				}
				if count.Add(1) == 1 {
					args, _ := json.Marshal(map[string]string{"root": root, "path": "approved.txt", "content": "只在明确批准后写入", "expected": "missing"})
					return model.Response{FinishReason: "tool_calls", ToolCalls: []model.ToolCall{{ID: "write", Name: "file_write", Arguments: args}}}, nil
				}
				return finalReply("文件已写入"), nil
			}, func(d *Deps) {
				d.Tools, d.Catalog = bridge, extensions
				d.Spawn = func(ctx context.Context) (worker.Process, error) {
					return worker.Spawn(ctx, worker.Options{Path: os.Args[0], Args: []string{"-test.run=^TestRuntimeWorkerHelper$"}, Env: []string{"HOME=/tmp", "ELYSIAN_RUNTIME_TEST_CHILD=1"}})
				}
			})
			router := m.Router()
			run := agentHTTPJSON[Run](t, router, "POST", "/sessions/"+s.ID+"/tasks", AgentInput{
				RequestID: "web-real-approval", Content: "写入隔离测试文件", AuthorizationMode: "on-demand",
				ExtensionMode: "enabled", PermissionMode: PermissionMode(mode),
			}, http.StatusAccepted)
			approvalsPath := "/approvals?runId=" + run.ID
			if mode != "full" {
				approval := waitingApproval(t, m, run.ID)
				if _, err := os.Stat(filepath.Join(root, "approved.txt")); !os.IsNotExist(err) {
					t.Fatal("批准前已执行写操作")
				}
				approvals := agentHTTPJSON[[]Approval](t, router, "GET", approvalsPath, nil, http.StatusOK)
				if len(approvals) != 1 || approvals[0].Access == nil {
					t.Fatalf("Web 未读到授权卡：%+v", approvals)
				}
				access := approvals[0].Access
				agentHTTPJSON[Approval](t, router, "POST", "/approvals/"+approval.ID+"/access-decision", AccessDecision{
					RequestID: "web-allow-file", ExpectedRevision: access.Revision, ExpectedDigest: access.Digest, Decision: "once",
				}, http.StatusOK)
			} else {
				if done := runtimeFinished(t, m, run.ID); done.Status != StateSucceeded {
					t.Fatalf("完全开放未执行: %+v", done)
				}
				approvals := agentHTTPJSON[[]Approval](t, router, "GET", approvalsPath, nil, http.StatusOK)
				if len(approvals) != 0 {
					t.Fatalf("完全开放仍询问：%+v", approvals)
				}
			}
			if done := runtimeFinished(t, m, run.ID); done.Status != StateSucceeded {
				t.Fatalf("真实工具未完成：%+v", done)
			}
			raw, err := os.ReadFile(filepath.Join(root, "approved.txt"))
			if err != nil || string(raw) != "只在明确批准后写入" {
				t.Fatalf("真实文件结果错误：%q %v", raw, err)
			}
			if rows, err := m.SessionAuthorizations(ctx, s.ID); err != nil || len(rows) != 0 {
				t.Fatalf("逐次审批不应创建会话授权: %+v %v", rows, err)
			}
			calls := agentHTTPJSON[Page[Call]](t, router, "GET", "/runs/"+run.ID+"/calls", nil, http.StatusOK)
			found := false
			for _, call := range calls.Items {
				if call.Tool == "file_write" && call.Status == "succeeded" {
					found = true
				}
			}
			if !found {
				t.Fatalf("工具回执不可回读：%+v", calls)
			}
		})
	}
}
