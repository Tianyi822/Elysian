package sqlite

import (
	"bytes"
	"context"
	"database/sql"
	"encoding/json"
	"io"
	"net/http"
	"net/http/httptest"
	"os"
	"os/exec"
	"path/filepath"
	"sync/atomic"
	"testing"
	"time"

	execconfig "elysian/server/internal/agent/execution/config"
	"elysian/server/internal/agent/harness/model"
	"elysian/server/internal/agent/harness/state"
	"elysian/server/internal/agent/tools"
	platformtools "elysian/server/internal/agent/tools/platform"
	platformdomain "elysian/server/internal/platform"
	"golang.org/x/sys/unix"
)

func TestRustPlatformToolReceiptInterop(t *testing.T) {
	t.Run("platform", func(t *testing.T) { testRustPlatformToolReceiptInterop(t, false) })
	t.Run("discovery", func(t *testing.T) { testRustPlatformToolReceiptInterop(t, true) })
}

func testRustPlatformToolReceiptInterop(t *testing.T, discovery bool) {
	const runID, sessionID, taskID = "model-fixture-run", "model-fixture-session", "sampling-task"
	ctx, cancel := context.WithTimeout(context.Background(), 30*time.Second)
	defer cancel()
	s, path := openRuntimeTestStore(t)
	registry, err := tools.NewManagedRuntime(ctx, platformtools.Plugin(
		platformtools.Deps{Facade: platformdomain.NewAgentFacade(platformdomain.Deps{})}, platformtools.Config{}))
	if err != nil {
		t.Fatal(err)
	}
	defer registry.Close(context.Background())
	var caps []Capability
	for _, descriptor := range registry.Schemas() {
		if descriptor.Name == "platform_sample" {
			parameters, err := json.Marshal(descriptor.Parameters)
			if err != nil {
				t.Fatal(err)
			}
			caps = append(caps, Capability{Name: descriptor.Name, Description: descriptor.Description, Source: "builtin",
				Metadata: descriptor.Metadata, ReadOnly: descriptor.Metadata.ReadOnly, Parameters: parameters,
				SearchNames: descriptor.SearchNames, CatalogDigest: state.DigestJSON(descriptor)})
		}
	}
	if len(caps) != 1 {
		t.Fatalf("expected one platform sampling capability, got %d", len(caps))
	}
	now := stamp(runtimeStoreTestTime)
	task := Task{ID: taskID, RequestID: "go:sampling", Kind: "agent", DriverVersion: "v2", SessionID: sessionID, CreatedAt: now}
	snapshot := CapabilitySnapshot{Environment: Environment{SessionID: sessionID}, Tools: caps, ToolLoading: "on-demand/v2"}
	tool, arguments := "platform_sample", json.RawMessage("{\"scope\":\"process\"}")
	rustTest := "tool_execution::frozen_go_platform_tool_receipt_interop"
	if discovery {
		tool, arguments = "tool_search", json.RawMessage("{\"query\":\"platform_sample\"}")
		rustTest = "tool_execution::frozen_go_tool_search_receipt_interop"
		snapshot.Tools = append(snapshot.Tools, Capability{
			Name: tool, Source: "tool-discovery", ReadOnly: true,
			Description: "按任务关键词、领域或精确工具名搜索并加载已授权工具。支持中文和英文，如容器列表、数据库、文件、日志、网站、技能、MCP、Bash。每次最多 5 项，匹配工具从下一次模型请求起可调用；搜索不执行实际操作。同一子目标最多连续搜索两次；无匹配或结果不适用时按目录摘要的 notes 能力边界判断，不要反复换词，用 nextOffset 继续分页。",
			Parameters:  json.RawMessage("{\"type\":\"object\",\"properties\":{\"query\":{\"type\":\"string\",\"minLength\":1,\"maxLength\":256},\"limit\":{\"type\":\"integer\",\"minimum\":1,\"maximum\":5},\"offset\":{\"type\":\"integer\",\"minimum\":0,\"maximum\":512}},\"required\":[\"query\"],\"additionalProperties\":false}"),
			Metadata:    tools.Metadata{Domain: "tools", Action: "search", Effect: "read", Exposure: "agent", Backend: "store", Version: "1", ReadOnly: true},
		})
		snapshot.LoadingBudget = &state.LoadingBudget{Estimator: "local-text/v1", ToolDefinitionTokens: 1024, SkillIndexTokens: 512, SkillBodyTokens: 2048}
	}
	snapshot.Digest = state.DigestJSON(snapshot)
	run := Run{ID: runID, SessionID: sessionID, TaskID: taskID, RequestID: task.RequestID, DriverVersion: "v2",
		Snapshot: &snapshot, BudgetPolicy: "resource-budget/v2", RecoveryPolicy: "evidence-recovery/v2",
		CreatedAt: now, StartedAt: now, Status: StateRunning, LastSeq: "0", HistorySeq: "0", Limits: DefaultLimits(),
		Usage: state.Usage{ModelRequests: 1}}
	err = s.write(ctx, "go-platform-model", func(tx *sql.Tx) error {
		if err := saveSession(ctx, tx, Session{ID: sessionID, Title: "fixture", CreatedAt: now, LastActivityAt: now,
			LastSeq: "0", ActiveRunID: runID}); err != nil {
			return err
		}
		body, err := json.Marshal(task)
		if err != nil {
			return err
		}
		if _, err = tx.ExecContext(ctx, "INSERT INTO tasks(id,request_id,input,document,session_id) VALUES(?,?,'{}',?,?)",
			taskID, task.RequestID, string(body), sessionID); err != nil {
			return err
		}
		body, err = json.Marshal(run)
		if err != nil {
			return err
		}
		if _, err = tx.ExecContext(ctx, "INSERT INTO runs(id,task_id,state,created_at,document,session_id,request_id) VALUES(?,?,?,?,?,?,?)",
			runID, taskID, run.Status, now, string(body), sessionID, task.RequestID); err != nil {
			return err
		}
		return saveModelRequest(ctx, tx, ModelRequestRecord{
			ID: "go-sample-model", RunID: runID, Purpose: "inference", Status: StateSucceeded, StartedAt: now, EndedAt: now,
			ToolNames: []string{tool},
			Response:  &model.Response{FinishReason: "tool_calls", ToolCalls: []model.ToolCall{{ID: "sample-call", Name: tool, Arguments: arguments}}},
		})
	})
	if err != nil {
		t.Fatal(err)
	}
	owner := recordOwner{"session", sessionID}
	_, before := readRecordLines(t, s, owner)
	if err = s.close(); err != nil {
		t.Fatal(err)
	}
	cmd := exec.CommandContext(ctx, "/rust-model-runtime", "--ignored", "--exact", rustTest)
	cmd.Env = append(os.Environ(), "ELYSIAN_TEST_MODEL_RUNTIME_GO_FILE="+path)
	if output, err := cmd.CombinedOutput(); err != nil || !bytes.Contains(output, []byte("1 passed")) {
		t.Fatalf("Rust tool settlement failed: %v\n%s", err, output)
	}
	reopened, err := openStore(path, time.Now)
	if err != nil {
		t.Fatal(err)
	}
	defer reopened.close()
	got, err := readRun(ctx, reopened.reader(ctx), runID)
	if err != nil || got.Status != StateRunning || got.Snapshot.Digest != snapshot.Digest || got.Usage.Calls != 1 ||
		got.Resume == nil || got.Resume.ResponseID != "go-sample-model" || got.Resume.CallIndex != 1 {
		t.Fatalf("Go could not read the Rust tool checkpoint: %+v, %v", got, err)
	}
	page, err := reopened.calls(ctx, runID, "0", 10)
	if err != nil || len(page.Items) != 1 {
		t.Fatalf("Go could not read the Rust tool receipt: %+v, %v", page, err)
	}
	call := page.Items[0]
	var result map[string]json.RawMessage
	if err = json.Unmarshal(call.Result, &result); err != nil || call.Status != StateSucceeded || call.ModelContent == "" ||
		got.Usage.ResultBytes != len(call.Result) {
		t.Fatalf("Go could not recover the completed tool result: %+v, %v", call, err)
	}
	if discovery {
		wantDigest, _ := json.Marshal(snapshot.Digest)
		if string(result["snapshotDigest"]) != string(wantDigest) || string(result["loaded"]) != `["platform_sample"]` ||
			string(result["retained"]) != `["platform_sample"]` || string(result["version"]) != `"on-demand/v2"` {
			t.Fatalf("Go could not recover the loaded tools: %s", call.Result)
		}
		loads, err := (&view{store: reopened}).ToolLoadHistory(ctx, runID, "tool-discovery", tool, snapshot.Digest)
		if err != nil || len(loads) != 1 {
			t.Fatalf("Go could not project discovery history: %+v, %v", loads, err)
		}
	} else if string(result["runtime"]) != `"rust"` || string(result["gcCount"]) != "null" {
		t.Fatalf("Go could not recover the original v1 sampling result: %s", call.Result)
	}
	op, err := readOperation(ctx, reopened.reader(ctx), call.OperationID)
	claims := op.ResourceClaims
	if discovery && claims == nil {
		claims = []state.ResourceClaim{}
	}
	if err != nil || op.Status != "completed" || op.DispatchID == "" || op.ArgumentsJSON != string(arguments) ||
		op.DecisionSource != "trusted-read-only" || op.ClaimsDigest == "" || op.ClaimsDigest != state.DigestJSON(claims) {
		t.Fatalf("Go could not read the Rust dispatch: %+v, %v", op, err)
	}
	var lease string
	if err = reopened.reader(ctx).QueryRowContext(ctx, "SELECT state FROM resource_leases WHERE operation_id=?", op.ID).Scan(&lease); err != nil || lease != "released" {
		t.Fatalf("operation lease was not released: %q, %v", lease, err)
	}
	_, after := readRecordLines(t, reopened, owner)
	if !bytes.HasPrefix(after, before) || len(after) <= len(before) {
		t.Fatal("Rust tool did not extend the Go record prefix")
	}
}

func TestRustFileDispatchInterop(t *testing.T) {
	ctx, cancel := context.WithTimeout(context.Background(), 30*time.Second)
	defer cancel()
	s, path := openRuntimeTestStore(t)
	now := stamp(runtimeStoreTestTime)
	root, relative := "/fixtures", "go-revision"
	rustTest := "/rust-model-runtime"
	if native := os.Getenv("ELYSIAN_TEST_MODEL_RUNTIME_RUST_BIN"); native != "" {
		rustTest = native
		root = "/private/tmp" // Direct ancestor is trusted on macOS.
		directory, err := filepath.EvalSymlinks(t.TempDir())
		if err != nil {
			t.Fatal(err)
		}
		fixture := filepath.Join(directory, "go-revision")
		body, err := os.ReadFile(os.Getenv("ELYSIAN_TEST_MODEL_RUNTIME_REVISION"))
		if err != nil {
			t.Fatal(err)
		}
		if err = os.WriteFile(fixture, body, 0600); err != nil {
			t.Fatal(err)
		}
		relative, err = filepath.Rel(root, fixture)
		if err != nil || !filepath.IsLocal(relative) || relative != filepath.Clean(relative) {
			t.Fatalf("invalid native fixture path %q: %v", relative, err)
		}
	}
	encoded, err := json.Marshal(map[string]string{"path": relative, "root": root})
	if err != nil {
		t.Fatal(err)
	}
	args := string(encoded)
	var identity unix.Stat_t
	if err := unix.Stat(root, &identity); err != nil {
		t.Fatal(err)
	}
	descriptor := tools.PublicSchema{
		Name: "file_read", Description: "读取授权业务目录内 256 KiB 以下文本及内容版本；禁止链接和敏感文件路径",
		Parameters: map[string]any{"type": "object", "additionalProperties": false, "required": []string{"root", "path"},
			"properties": map[string]any{"root": map[string]string{"type": "string"}, "path": map[string]string{"type": "string"}}},
		Metadata: tools.Metadata{Domain: "files", Action: "read", Effect: "read", Exposure: "agent", ResourceType: "filesystem",
			ResourceKeyArgument: "root", Backend: "domain", Version: "1", ReadOnly: true},
	}
	parameters, err := json.Marshal(descriptor.Parameters)
	if err != nil {
		t.Fatal(err)
	}
	capability := Capability{Name: descriptor.Name, Description: descriptor.Description, Source: "builtin",
		Metadata: descriptor.Metadata, ReadOnly: true, Parameters: parameters, CatalogDigest: state.DigestJSON(descriptor)}
	err = s.write(ctx, "go-file-dispatches", func(tx *sql.Tx) error {
		for _, name := range []string{"go-file", "go-file-revocable"} {
			mode, version, decision := state.PermissionAsk, state.PermissionPolicyVersion, "trusted-read-only"
			remembered := name == "go-file-revocable"
			if remembered {
				version, decision = "", "session-authorization"
			}
			sessionID, runID, taskID := name+"-session", name+"-run", name+"-task"
			session := Session{ID: sessionID, Title: "fixture", CreatedAt: now, LastActivityAt: now, LastSeq: "0", ActiveRunID: runID}
			task := Task{ID: taskID, RequestID: name, Kind: "agent", DriverVersion: "v2", SessionID: sessionID, CreatedAt: now}
			snapshot := CapabilitySnapshot{AuthorizationMode: "on-demand", PermissionMode: mode, PolicyVersion: version,
				Environment: Environment{SessionID: sessionID}, Tools: []Capability{capability}}
			snapshot.Digest = state.DigestJSON(snapshot)
			run := Run{ID: runID, RequestID: name, SessionID: sessionID, TaskID: taskID, DriverVersion: "v2",
				Snapshot: &snapshot, BudgetPolicy: "resource-budget/v2", RecoveryPolicy: "evidence-recovery/v2",
				CreatedAt: now, StartedAt: now, Status: StateRunning, LastSeq: "0", HistorySeq: "0", Limits: DefaultLimits()}
			if err := saveSession(ctx, tx, session); err != nil {
				return err
			}
			taskDoc, err := json.Marshal(task)
			if err != nil {
				return err
			}
			runDoc, err := json.Marshal(run)
			if err != nil {
				return err
			}
			if _, err = tx.ExecContext(ctx, "INSERT INTO tasks(id,request_id,input,document,session_id) VALUES(?,?,'{}',?,?)",
				taskID, name, string(taskDoc), sessionID); err != nil {
				return err
			}
			if _, err = tx.ExecContext(ctx, "INSERT INTO runs(id,task_id,state,created_at,document,session_id,request_id) VALUES(?,?,?,?,?,?,?)",
				runID, taskID, run.Status, now, string(runDoc), sessionID, name); err != nil {
				return err
			}
			response := ModelRequestRecord{ID: name + "-model", RunID: runID, Purpose: "inference", Status: StateSucceeded, StartedAt: now,
				EndedAt: now, Response: &model.Response{ToolCalls: []model.ToolCall{{ID: "read", Name: "file_read", Arguments: json.RawMessage(args)}}}}
			o := Operation{ID: name + "-operation", RunID: runID, TaskID: taskID, ModelRequestID: response.ID,
				ModelCallID: "read", CallID: name + "-call", Capability: capability, SnapshotDigest: snapshot.Digest,
				Status: "dispatched", DispatchID: name + "-dispatch", CreatedAt: now, DispatchedAt: now, ArgumentsJSON: args,
				PermissionMode: mode, PolicyVersion: version, Policy: decision, DecisionSource: decision,
				ResourceClaims: []state.ResourceClaim{{Kind: "filesystem", Authority: "local", Key: root, Access: "read"}},
				FileRoot:       &state.FileRootIdentity{Path: root, Device: uint64(identity.Dev), Inode: uint64(identity.Ino)},
				Access: &state.AccessRequest{Revision: 1, ScopeKey: "file:fixture", Kind: "file", Directories: []execconfig.Directory{{Path: root, Access: "ro"}},
					Network: []execconfig.NetworkEndpoint{}, PrivateCIDRs: []string{}, Resources: []execconfig.Resource{}, SessionAllowed: remembered}}
			o.ClaimsDigest = state.DigestJSON(o.ResourceClaims)
			o.Access.Digest = state.AccessDigest(o)
			o.Authorization = &state.OperationAuthorization{ID: o.ID, Digest: o.Access.Digest, Decision: "once", CreatedAt: now}
			if remembered {
				o.Authorization.Decision, o.Authorization.SessionAuthorizationID = "session", "go-remembered"
				if err = saveSessionAuthorization(ctx, tx, state.SessionAuthorization{ID: "go-remembered", SessionID: sessionID,
					Revision: 1, Status: "active", Tool: "file_read", Access: *o.Access, CreatedAt: now}); err != nil {
					return err
				}
			}
			if err = saveModelRequest(ctx, tx, response); err != nil {
				return err
			}
			if err = saveOperation(ctx, tx, o); err != nil {
				return err
			}
			if err = saveResourceLease(ctx, tx, ResourceLease{ID: o.ID, RunID: runID, OperationID: o.ID, State: "held", Claims: o.ResourceClaims}); err != nil {
				return err
			}
			if err = saveCall(ctx, tx, Call{ID: o.CallID, RunID: runID, OperationID: o.ID, Tool: "file_read", Status: StateRunning,
				ModelRequestID: response.ID, ModelCallID: "read", ArgumentsJSON: args, StartedAt: now}); err != nil {
				return err
			}
		}
		return nil
	})
	if err != nil {
		t.Fatal(err)
	}
	if err = s.close(); err != nil {
		t.Fatal(err)
	}
	cmd := exec.CommandContext(ctx, rustTest, "--ignored", "--exact", "dispatch::frozen_go_file_dispatch_interop")
	cmd.Env = append(os.Environ(), "ELYSIAN_TEST_MODEL_RUNTIME_GO_FILE="+path,
		"ELYSIAN_TEST_MODEL_RUNTIME_GO_ROOT="+root, "ELYSIAN_TEST_MODEL_RUNTIME_GO_PATH="+relative)
	if output, err := cmd.CombinedOutput(); err != nil || !bytes.Contains(output, []byte("1 passed")) {
		t.Fatalf("Rust file dispatch failed: %v\n%s", err, output)
	}
}

func TestRustChatAdmissionInterop(t *testing.T) {
	const sessionID = "model-fixture-session"
	const goImage = "\x89PNG\r\n\x1a\n"
	ctx, cancel := context.WithTimeout(context.Background(), 30*time.Second)
	defer cancel()
	s, path := openRuntimeTestStore(t)
	profilePath := filepath.Join(filepath.Dir(path), "models.json")
	profiles, err := model.Open(profilePath)
	if err != nil {
		t.Fatal(err)
	}
	key := "fixture-key"
	profile, err := profiles.Create(model.Input{Provider: model.ProviderOpenAICompatible, APIFormat: model.FormatChatCompletions,
		BaseURL: "http://127.0.0.1:1", Model: "fixture", ContextTokens: 8192, OutputTokens: 1024, Active: true,
		Capabilities: model.Capabilities{Text: true, Tools: true, Image: true, Source: "fixture"}, Credential: &key})
	if err != nil {
		t.Fatal(err)
	}
	now := stamp(runtimeStoreTestTime)
	err = s.write(ctx, "go-chat-session", func(tx *sql.Tx) error {
		if err := saveSession(ctx, tx, Session{ID: sessionID, Title: "fixture", CreatedAt: now,
			LastActivityAt: now, ModelProfileID: profile.ID, ModelRevision: 1, LastSeq: "0"}); err != nil {
			return err
		}
		_, err := tx.ExecContext(ctx, "INSERT INTO agent_attachments(id,mime_type,bytes,width,height,name,created_at,content) VALUES('go-image','image/png',?,1,1,'go.png',?,?)", len(goImage), now, []byte(goImage))
		return err
	})
	if err != nil {
		t.Fatal(err)
	}
	owner := recordOwner{"session", sessionID}
	_, goPrefix := readRecordLines(t, s, owner)
	if err = s.close(); err != nil {
		t.Fatal(err)
	}
	cmd := exec.CommandContext(ctx, "/rust-model-runtime", "--ignored", "--exact", "admission::frozen_go_chat_admission_interop")
	cmd.Env = append(os.Environ(), "ELYSIAN_TEST_MODEL_RUNTIME_GO_FILE="+path, "ELYSIAN_TEST_MODEL_RUNTIME_GO_PROFILES="+profilePath)
	if output, err := cmd.CombinedOutput(); err != nil || !bytes.Contains(output, []byte("1 passed")) {
		t.Fatalf("Rust admission failed: %v\n%s", err, output)
	}
	reopened, err := openStore(path, time.Now)
	if err != nil {
		t.Fatal(err)
	}
	defer reopened.close()
	read := reopened.reader(ctx)
	session, err := readSession(ctx, read, sessionID)
	if err != nil || session.ActiveRunID == "" || session.LastSeq != "1" {
		t.Fatalf("Go could not read the occupied Rust session: %+v, %v", session, err)
	}
	run, err := readRun(ctx, read, session.ActiveRunID)
	if err != nil || run.Status != StateQueued || run.RunNumber != 1 || run.HistorySeq != "0" || run.LastSeq != "1" ||
		run.Model == nil || run.Model.ID != profile.ID || run.Selection == nil || run.Selection.Content != "<fixture>" ||
		run.BudgetPolicy != "resource-budget/v2" || run.RecoveryPolicy != "evidence-recovery/v2" || run.Limits.ModelTimeoutSeconds != 1800 {
		t.Fatalf("Go could not read the queued Rust run: %+v, %v", run, err)
	}
	canonical := "{\"operation\":\"create-task\",\"targetId\":\"model-fixture-session\",\"content\":\"\\u003cfixture\\u003e\",\"skills\":null,\"resources\":null,\"prompts\":null,\"attachments\":[{\"id\":\"go-image\"}]}"
	duplicate, reused, err := reopened.acceptAgent(ctx, Task{}, run, canonical, "unused", true)
	if err != nil || !reused || duplicate.ID != run.ID || duplicate.Task == nil || duplicate.Task.Goal != "<fixture>" {
		t.Fatalf("Go could not reuse the Rust request: %+v, duplicate=%t, %v", duplicate, reused, err)
	}
	var message, event string
	if err = read.QueryRowContext(ctx, "SELECT document FROM messages WHERE session_id=? AND seq=1", session.ID).Scan(&message); err != nil {
		t.Fatal(err)
	}
	if err = read.QueryRowContext(ctx, "SELECT document FROM run_events WHERE run_id=? AND seq=1", run.ID).Scan(&event); err != nil {
		t.Fatal(err)
	}
	var user Message
	var queued Event
	if err = json.Unmarshal([]byte(message), &user); err != nil || user.RunID != run.ID || user.Role != "user" || user.Content != run.Input {
		t.Fatalf("Go could not read the Rust user message: %+v, %v", user, err)
	}
	if len(user.Attachments) != 1 || user.Attachments[0].ID != "go-image" {
		t.Fatalf("Go could not read the attachment in the Rust message: %+v", user.Attachments)
	}
	var boundID string
	if err = read.QueryRowContext(ctx, "SELECT session_id FROM agent_attachments WHERE id='go-image'").Scan(&boundID); err != nil || boundID != sessionID {
		t.Fatalf("Rust did not bind the Go attachment to its session: %q, %v", boundID, err)
	}
	var ownerID sql.NullString
	var mimeType string
	var content []byte
	if err = read.QueryRowContext(ctx, "SELECT session_id,mime_type,content FROM agent_attachments WHERE id='rust-image'").Scan(&ownerID, &mimeType, &content); err != nil || ownerID.Valid || mimeType != "image/jpeg" || !bytes.Equal(content, []byte{0xff, 0xd8, 0xff}) {
		t.Fatalf("Go could not read the Rust attachment: owner=%v MIME=%q content=%x err=%v", ownerID, mimeType, content, err)
	}
	if err = json.Unmarshal([]byte(event), &queued); err != nil || queued.RunID != run.ID || queued.Type != "run/queued" {
		t.Fatalf("Go could not read the Rust queue event: %+v, %v", queued, err)
	}
	_, rustFacts := readRecordLines(t, reopened, owner)
	if !bytes.HasPrefix(rustFacts, goPrefix) || len(rustFacts) <= len(goPrefix) {
		t.Fatal("Rust did not preserve and extend the Go JSONL facts")
	}
	const questionID, callID, responseID = "go-chat-question", "go-chat-call", "go-chat-response"
	err = reopened.write(ctx, "go-chat-waiting-input", func(tx *sql.Tx) error {
		call := Call{ID: callID, RunID: run.ID, Tool: "request_user_input", ModelRequestID: responseID,
			ModelCallID: "go-chat-model-call", Status: StateWaitingInput, StartedAt: now, ReservedResultBytes: run.Limits.ResultBytes}
		if err := saveCall(ctx, tx, call); err != nil {
			return err
		}
		question := UserInputRequest{ID: questionID, RunID: run.ID, ModelRequestID: responseID,
			ModelCallID: call.ModelCallID, CallID: callID, Status: "pending", CreatedAt: now,
			Questions: []UserInputQuestion{{ID: "choice", Header: "确认", Question: "继续吗？",
				Options: []UserInputOption{{ID: "yes", Label: "继续"}}}}}
		if err := saveUserInput(ctx, tx, question); err != nil {
			return err
		}
		run.Status, run.Phase = StateWaitingInput, StateWaitingInput
		return reopened.event(ctx, tx, &run, "user-input/request", callID, &call.StepIndex, nil)
	})
	if err != nil {
		t.Fatal(err)
	}
	_, waitingFacts := readRecordLines(t, reopened, owner)
	if err = reopened.close(); err != nil {
		t.Fatal(err)
	}
	cmd = exec.CommandContext(ctx, "/rust-model-runtime", "--ignored", "--exact", "admission::frozen_go_chat_control_interop")
	cmd.Env = append(os.Environ(), "ELYSIAN_TEST_MODEL_RUNTIME_GO_FILE="+path, "ELYSIAN_TEST_CHAT_RUN="+run.ID)
	if output, err := cmd.CombinedOutput(); err != nil || !bytes.Contains(output, []byte("1 passed")) {
		t.Fatalf("Rust chat control failed: %v\n%s", err, output)
	}
	afterControl, err := openStore(path, time.Now)
	if err != nil {
		t.Fatal(err)
	}
	defer afterControl.close()
	read = afterControl.reader(ctx)
	stopped, err := readRun(ctx, read, run.ID)
	if err != nil || stopped.Status != StateCancelled || stopped.Report == nil || stopped.Report.Reason != "用户已停止本轮任务" ||
		stopped.Resume == nil || stopped.Resume.ResponseID != responseID || stopped.Resume.CallIndex != 1 {
		t.Fatalf("Go could not read the Rust cancellation and resume cursor: %+v, %v", stopped, err)
	}
	var answerDoc, callDoc string
	if err = read.QueryRowContext(ctx, "SELECT document FROM user_inputs WHERE id=?", questionID).Scan(&answerDoc); err != nil {
		t.Fatal(err)
	}
	if err = read.QueryRowContext(ctx, "SELECT document FROM calls WHERE id=?", callID).Scan(&callDoc); err != nil {
		t.Fatal(err)
	}
	var answer UserInputRequest
	if err = json.Unmarshal([]byte(answerDoc), &answer); err != nil || answer.Status != "answered" ||
		answer.AnswerRequestID != "rust:answer" || answer.Answers["choice"].OptionID != "yes" {
		t.Fatalf("Go could not read the Rust answer: %+v, %v", answer, err)
	}
	var answeredCall Call
	if err = json.Unmarshal([]byte(callDoc), &answeredCall); err != nil || answeredCall.Status != StateSucceeded ||
		answeredCall.ReservedResultBytes != 0 || !json.Valid([]byte(answeredCall.ModelContent)) ||
		stopped.Usage.ResultBytes != len(answeredCall.Result) {
		t.Fatalf("Go could not read the Rust call: %+v, %v", answeredCall, err)
	}
	if err = read.QueryRowContext(ctx, "SELECT document FROM messages WHERE run_id=? AND role='assistant'", run.ID).Scan(&message); err != nil {
		t.Fatal(err)
	}
	var assistant Message
	if err = json.Unmarshal([]byte(message), &assistant); err != nil || assistant.Origin != "runtime" || assistant.RunStatus != StateCancelled {
		t.Fatalf("Go could not read the Rust terminal message: %+v, %v", assistant, err)
	}
	_, finalFacts := readRecordLines(t, afterControl, owner)
	if !bytes.HasPrefix(finalFacts, waitingFacts) || len(finalFacts) <= len(waitingFacts) {
		t.Fatal("Rust did not extend the Go user-input JSONL facts")
	}
}

func TestRustModelRuntimeInterop(t *testing.T) {
	const runID, sessionID, taskID = "model-fixture-run", "model-fixture-session", "go-model-task"
	const args = `{"n":9007199254740993,"zero":-0}`
	var requests atomic.Int64
	upstream := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		requests.Add(1)
		if r.URL.Path != "/chat/completions" || r.Header.Get("Authorization") != "Bearer fixture-key" {
			t.Error("Rust request does not use the pinned Go profile")
			w.WriteHeader(http.StatusForbidden)
			return
		}
		w.Header().Set("Content-Type", "application/json")
		_, _ = io.WriteString(w, `{"choices":[{"message":{"role":"assistant","content":"","tool_calls":[{"id":"go-model-call","type":"function","function":{"name":"lookup","arguments":"{\"n\":9007199254740993,\"zero\":-0}"}}]},"finish_reason":"tool_calls"}],"usage":{"total_tokens":23,"prompt_cache_hit_tokens":2}}`)
	}))
	defer upstream.Close()
	ctx, cancel := context.WithTimeout(context.Background(), 30*time.Second)
	defer cancel()
	s, path := openRuntimeTestStore(t)
	profilePath := filepath.Join(filepath.Dir(path), "models.json")
	profiles, err := model.Open(profilePath)
	if err != nil {
		t.Fatal(err)
	}
	key := "fixture-key"
	profile, err := profiles.Create(model.Input{Provider: model.ProviderOpenAICompatible, APIFormat: model.FormatChatCompletions,
		BaseURL: upstream.URL, Model: "fixture-model", ContextTokens: 8192, OutputTokens: 1024, Active: true,
		Capabilities: model.Capabilities{Text: true, Tools: true, Source: "fixture"}, Credential: &key})
	if err != nil {
		t.Fatal(err)
	}
	now := stamp(runtimeStoreTestTime)
	session := Session{ID: sessionID, Title: "fixture", CreatedAt: now, LastActivityAt: now, ModelProfileID: profile.ID, ModelRevision: 1, LastSeq: "0", ActiveRunID: runID}
	task := Task{ID: taskID, RequestID: "go:model", Kind: "agent", DriverVersion: "v2", SessionID: sessionID, CreatedAt: now}
	limits := DefaultLimits()
	limits.ModelTimeoutSeconds, limits.ModelResponseBytes = 5, 65536
	run := Run{ID: runID, RequestID: task.RequestID, SessionID: sessionID, TaskID: taskID, DriverVersion: "v2", Model: &profile,
		BudgetPolicy: "resource-budget/v2", RecoveryPolicy: "evidence-recovery/v2", CreatedAt: now, StartedAt: now,
		Status: StateRunning, LastSeq: "0", HistorySeq: "0", Limits: limits}
	err = s.write(ctx, "fixture-model-run", func(tx *sql.Tx) error {
		if err := saveSession(ctx, tx, session); err != nil {
			return err
		}
		taskDoc, err := json.Marshal(task)
		if err != nil {
			return err
		}
		if _, err = tx.ExecContext(ctx, "INSERT INTO tasks(id,request_id,input,document,session_id) VALUES(?,?,'{}',?,?)",
			task.ID, task.RequestID, string(taskDoc), session.ID); err != nil {
			return err
		}
		runDoc, err := json.Marshal(run)
		if err != nil {
			return err
		}
		_, err = tx.ExecContext(ctx, "INSERT INTO runs(id,task_id,state,created_at,document,session_id,request_id) VALUES(?,?,?,?,?,?,?)",
			run.ID, task.ID, run.Status, run.CreatedAt, string(runDoc), session.ID, task.RequestID)
		return err
	})
	if err != nil {
		t.Fatal(err)
	}
	owner := recordOwner{"session", sessionID}
	_, prefix := readRecordLines(t, s, owner)
	recordPath, err := s.recordPath(owner)
	if err != nil {
		t.Fatal(err)
	}
	if err = s.close(); err != nil {
		t.Fatal(err)
	}
	cmd := exec.CommandContext(ctx, "/rust-model-runtime", "--ignored", "--exact", "frozen_go_model_runtime_interop")
	cmd.Env = append(os.Environ(), "ELYSIAN_TEST_MODEL_RUNTIME_GO_FILE="+path, "ELYSIAN_TEST_MODEL_RUNTIME_GO_PROFILES="+profilePath)
	if output, err := cmd.CombinedOutput(); err != nil {
		t.Fatalf("Rust model execution failed: %v\n%s", err, output)
	}
	if requests.Load() != 1 {
		t.Fatalf("unexpected provider request count: %d", requests.Load())
	}
	rustBytes, err := os.ReadFile(recordPath)
	if err != nil || !bytes.HasPrefix(rustBytes, prefix) {
		t.Fatalf("Rust changed the Go JSONL prefix: %v", err)
	}
	reopened, err := openStore(path, time.Now)
	if err != nil {
		t.Fatal(err)
	}
	defer reopened.close()
	page, err := reopened.modelRequests(ctx, runID, "", 50)
	if err != nil || len(page.Items) != 1 {
		t.Fatalf("Go could not read the Rust model request: %+v, %v", page, err)
	}
	result := page.Items[0]
	if result.Status != StateSucceeded || result.EventSeq != "2" || result.LogicalID != result.ID || result.Attempt != 1 ||
		result.Response == nil || len(result.Response.ToolCalls) != 1 || string(result.Response.ToolCalls[0].Arguments) != args {
		t.Fatalf("invalid Rust result: %+v", result)
	}
	fromRust, err := readRun(ctx, reopened.reader(ctx), runID)
	if err != nil || fromRust.LastSeq != "2" || fromRust.Usage.ModelRequests != 1 || fromRust.Usage.Tokens != 23 ||
		fromRust.Usage.ActualTokens == nil || *fromRust.Usage.ActualTokens != 23 {
		t.Fatalf("invalid Rust run usage: %+v, %v", fromRust, err)
	}
	_, err = reopened.change(ctx, runID, "go-model-continuation", func(tx *sql.Tx, run *Run) error {
		next := ModelRequestRecord{ID: "go-following-model", RunID: run.ID, Index: run.Usage.ModelRequests,
			Status: StateRunning, Purpose: "inference", StartedAt: now, HistorySeq: "0", EstimatedTokens: 33}
		run.Usage.ModelRequests++
		if err := saveModelRequest(ctx, tx, next); err != nil {
			return err
		}
		return reopened.event(ctx, tx, run, "model/started", "", nil, map[string]any{"modelRequestId": next.ID, "purpose": next.Purpose})
	})
	if err != nil {
		t.Fatal(err)
	}
	_, final := readRecordLines(t, reopened, owner)
	if !bytes.HasPrefix(final, rustBytes) || len(final) <= len(rustBytes) {
		t.Fatal("Go did not preserve and extend the Rust JSONL facts")
	}
	if err = reopened.close(); err != nil {
		t.Fatal(err)
	}
	cmd = exec.CommandContext(ctx, "/rust-model-runtime", "--ignored", "--exact", "recovery::frozen_go_chat_restart_interop")
	cmd.Env = append(os.Environ(), "ELYSIAN_TEST_MODEL_RUNTIME_GO_FILE="+path)
	if output, err := cmd.CombinedOutput(); err != nil || !bytes.Contains(output, []byte("1 passed")) {
		t.Fatalf("Rust restart recovery failed: %v\n%s", err, output)
	}
	recovered, err := openStore(path, time.Now)
	if err != nil {
		t.Fatal(err)
	}
	defer recovered.close()
	runAfterRestart, err := readRun(ctx, recovered.reader(ctx), runID)
	if err != nil || runAfterRestart.Status != StateQueued || runAfterRestart.Phase != "recovering" ||
		runAfterRestart.Usage.ModelRequests != 2 || runAfterRestart.RequestID != task.RequestID ||
		runAfterRestart.Usage.ActualTokens != nil {
		t.Fatalf("Go could not read the Rust restart checkpoint: %+v, %v", runAfterRestart, err)
	}
	models, err := recovered.modelRequests(ctx, runID, "", 50)
	if err != nil || len(models.Items) != 2 || models.Items[0].Response == nil || len(models.Items[0].Response.ToolCalls) != 1 ||
		string(models.Items[0].Response.ToolCalls[0].Arguments) != args ||
		models.Items[1].ID != "go-following-model" || models.Items[1].Status != StateInterrupted ||
		models.Items[1].Error == nil || models.Items[1].Error.Code != "outcome-unknown" {
		t.Fatalf("Go lost the completed or interrupted model evidence after restart: %+v, %v", models, err)
	}
	_, recoveredFacts := readRecordLines(t, recovered, owner)
	if !bytes.HasPrefix(recoveredFacts, final) || len(recoveredFacts) <= len(final) {
		t.Fatal("Rust did not extend the Go checkpoint JSONL facts")
	}
}
