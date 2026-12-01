package sqlite

import (
	"bytes"
	"context"
	"database/sql"
	"encoding/json"
	"fmt"
	"os"
	"os/exec"
	"path/filepath"
	"reflect"
	"strconv"
	"strings"
	"testing"
	"time"

	hstate "elysian/server/internal/agent/harness/state"
)

func rustLegacyOpen(t *testing.T, path string, reject bool) {
	t.Helper()
	ctx, cancel := context.WithTimeout(context.Background(), 15*time.Second)
	defer cancel()
	cmd := exec.CommandContext(ctx, "/rust-harness-store", "--ignored", "--exact", "frozen_go_store_interop")
	cmd.Env = append(os.Environ(), "ELYSIAN_TEST_HARNESS_GO_FILE="+path, "ELYSIAN_TEST_HARNESS_RECOVER_ONLY=1")
	if reject {
		cmd.Env = append(cmd.Env, "ELYSIAN_TEST_HARNESS_REJECT_MIGRATION=1")
	}
	if out, err := cmd.CombinedOutput(); err != nil {
		t.Fatalf("%v\n%s", err, out)
	}
}

func legacyDatabase(t *testing.T, version int) string {
	t.Helper()
	path := filepath.Join(t.TempDir(), "harness.sqlite")
	db, err := sql.Open("sqlite", path)
	if err != nil {
		t.Fatal(err)
	}
	execSQL := func(query string) {
		t.Helper()
		if _, err := db.Exec(query); err != nil {
			t.Fatal(err)
		}
	}
	execSQL(schema)
	// v1 carries the original canonical input only on the Task. Its conversion through
	// map[string]any has observable number formatting and Go HTML escaping.
	execSQL(`INSERT INTO tasks VALUES('task','request','canonical','{"id":"task"}');
INSERT INTO runs(id,task_id,state,created_at,document) VALUES('run','task','succeeded','','{"z":1e-7,"id":"run","taskId":"task","status":"succeeded","lastSeq":"1","custom":[1e21,-0,9007199254740993,1e-6,"<&>","\uD800"]}');
INSERT INTO run_events VALUES('run',1,'{"type":"run/succeeded","seq":"1"}');
INSERT INTO calls VALUES('call','run',0,'succeeded','{"id":"call","result":{"raw":9007199254740993,"n":-0}}');`)
	if version >= 2 {
		execSQL(sessionSchema)
		execSQL(`UPDATE runs SET document=json_object('id','run','taskId','task','requestId','request','runNumber',1,'lastSeq','1','status','succeeded');`)
	}
	if version >= 3 {
		execSQL(capabilitySchema)
	}
	if version >= 4 {
		execSQL(workflowSchema)
	}
	if version >= 5 {
		execSQL(wikiSchema + resourceSchema + workflowV2Schema)
	}
	if version >= 7 {
		execSQL(attachmentSchema)
		execSQL(`INSERT INTO agent_attachments VALUES('image',NULL,'image/png',3,1,1,'x','','abc');`)
	}
	if version >= 8 {
		execSQL(userInputSchema)
	}
	if version >= 9 {
		execSQL(sessionAuthorizationSchema)
	}
	if version >= 10 {
		execSQL(sessionTaskCleanupSchema)
	}
	if version >= 6 {
		ddl := recordSchema
		if version < 9 {
			ddl = strings.Replace(ddl, "'session','batch-run','mcp-probe'", "'session','batch-run'", 1)
		}
		execSQL(ddl)
		tx, err := db.Begin()
		if err != nil {
			t.Fatal(err)
		}
		for _, spec := range append(append([]recordSpec(nil), recordSpecs...), retiredWikiRecordSpecs...) {
			if (version < 8 && spec.table == "user_inputs") || (version < 9 && spec.table == "session_authorizations") {
				continue
			}
			if err := installRecordTriggers(tx, spec); err != nil {
				t.Fatal(err)
			}
		}
		if err := installBatchTaskRecordTrigger(tx); err != nil {
			t.Fatal(err)
		}
		if err := tx.Commit(); err != nil {
			t.Fatal(err)
		}
		execSQL(`INSERT INTO agent_record_outbox(seq,owner_kind,owner_id,fact_type,fact_key,action,document)
 VALUES(17,'batch-run','run','runs','run','insert','{"id":"run","raw":9007199254740993,"x":-0}');
 UPDATE sqlite_sequence SET seq=99 WHERE name='agent_record_outbox';`)
	}
	if version >= 5 {
		if version >= 6 && version < 9 {
			// The original lease triggers omit standalone probes before v9.
			execSQL("DROP TRIGGER agent_record_resource_leases_insert")
		}
		execSQL(`INSERT INTO resource_leases(id,state,document) VALUES('probe','unknown','{"id":"probe","state":"unknown","source":"mcp-probe"}');
 INSERT INTO wiki_recalls VALUES('run','{"sources":[{"pageId":"old"}]}');`)
	}
	execSQL("PRAGMA user_version=" + strconv.Itoa(version))
	if version >= 6 {
		s := &store{db: db, recordsRoot: filepath.Join(filepath.Dir(path), "agent-records")}
		if err := s.prepareRecords(); err != nil {
			t.Fatal(err)
		}
		if err := s.reconcileRecords(true); err != nil {
			t.Fatal(err)
		}
	}
	if err := db.Close(); err != nil {
		t.Fatal(err)
	}
	return path
}

// Inspect before opening with Go, which could otherwise complete unfinished Rust work.
func legacyOutcome(t *testing.T, path string) map[string]string {
	t.Helper()
	db, err := sql.Open("sqlite", path)
	if err != nil {
		t.Fatal(err)
	}
	defer db.Close()
	assertRetirementComplete(t, &store{db: db})
	out := map[string]string{}
	for name, query := range map[string]string{
		"schema":     "SELECT json_array(type,name,sql) FROM sqlite_schema ORDER BY type,name",
		"outbox":     "SELECT json_array(seq,owner_kind,owner_id,fact_type,fact_key,action,document) FROM agent_record_outbox ORDER BY seq",
		"watermark":  "SELECT json_array(owner_kind,owner_id,last_seq,file_bytes) FROM agent_record_watermarks ORDER BY owner_kind,owner_id",
		"report":     "SELECT json_array(id,request_id,canonical_input,run_number,document) FROM runs ORDER BY id",
		"receipt":    "SELECT document FROM calls ORDER BY id",
		"attachment": "SELECT json_array(id,hex(content),session_id) FROM agent_attachments ORDER BY id",
		"exclusion":  "SELECT json_array(kind,id) FROM context_exclusions ORDER BY kind,id",
		"sequence":   "SELECT json_array(name,seq) FROM sqlite_sequence ORDER BY name",
	} {
		rows, err := db.Query(query)
		if err != nil {
			t.Fatal(err)
		}
		var lines []string
		for rows.Next() {
			var raw string
			if err := rows.Scan(&raw); err != nil {
				t.Fatal(err)
			}
			lines = append(lines, raw)
		}
		if err := rows.Err(); err != nil {
			t.Fatal(err)
		}
		rows.Close()
		out[name] = strings.Join(lines, "\n")
	}
	root := filepath.Join(filepath.Dir(path), "agent-records")
	files, err := filepath.Glob(filepath.Join(root, "*", "*.jsonl"))
	if err != nil {
		t.Fatal(err)
	}
	for _, file := range files {
		raw, err := os.ReadFile(file)
		if err != nil {
			t.Fatal(err)
		}
		key, err := filepath.Rel(root, file)
		if err != nil {
			t.Fatal(err)
		}
		out[key] = string(raw)
	}
	return out
}

func TestRustLegacySchemaInterop(t *testing.T) {
	for version := 1; version <= 11; version++ {
		t.Run(fmt.Sprintf("v%d", version), func(t *testing.T) {
			goPath := legacyDatabase(t, version)
			s, err := openStore(goPath, time.Now)
			if err != nil {
				t.Fatal(err)
			}
			if err := s.close(); err != nil {
				t.Fatal(err)
			}
			want := legacyOutcome(t, goPath)
			path := legacyDatabase(t, version)
			rustLegacyOpen(t, path, false)
			actual := legacyOutcome(t, path)
			for key, expected := range want {
				if got := actual[key]; got != expected {
					w, g := strings.Split(expected, "\n"), strings.Split(got, "\n")
					for i := 0; i < len(w) && i < len(g); i++ {
						if w[i] != g[i] {
							t.Fatalf("different %s at line %d\nGo: %s\nRust: %s", key, i+1, w[i], g[i])
						}
					}
					t.Fatalf("different %s lengths %d / %d", key, len(w), len(g))
				}
			}
			if !reflect.DeepEqual(want, actual) {
				t.Fatal("unexpected additional Rust records")
			}
			s, err = openStore(path, time.Now)
			if err != nil {
				t.Fatal(err)
			}
			run, canonical, err := s.request(context.Background(), "request")
			if err != nil || run.ID != "run" || canonical != "canonical" {
				t.Fatalf("old request identity lost: %s, %s, %v", run.ID, canonical, err)
			}
			if err := s.close(); err != nil {
				t.Fatal(err)
			}
		})
	}
}

func TestRustLegacyRetirementInterop(t *testing.T) {
	for _, mode := range []string{"active", "report", "corrupt", "sql-failure"} {
		t.Run(mode, func(t *testing.T) {
			ctx := context.Background()
			s, path := openRuntimeTestStore(t)
			session, task, run := sessionStoreFixture(t, s, "affected", runtimeStoreTestTime)
			if mode == "report" {
				run.DriverVersion, run.RecoveryPolicy, run.BudgetPolicy = "v2", "evidence-recovery/v2", "resource-budget/v2"
			}
			acceptSessionTestRun(t, s, task, run, true)
			_, otherTask, other := sessionStoreFixture(t, s, "independent", runtimeStoreTestTime)
			acceptSessionTestRun(t, s, otherTask, other, true)
			installLegacyKnowledgeFixture(t, s)
			if _, err := s.db.Exec("INSERT INTO wiki_run_spaces VALUES(?,'[\"retired\"]')", run.ID); err != nil {
				t.Fatal(err)
			}
			rawResult := json.RawMessage(`{"id":9007199254740993,"fraction":-0,"label":"\u003c\u0026\u003e"}`)
			if mode == "active" {
				rawResult = json.RawMessage("null")
			}
			if err := s.write(ctx, "old-dispatch", func(tx *sql.Tx) error {
				call := Call{ID: "call", RunID: run.ID, Tool: "sample", Status: "running", Args: map[string]any{},
					Result: rawResult}
				if err := saveCall(ctx, tx, call); err != nil {
					return err
				}
				o := Operation{ID: "operation", CallID: call.ID, RunID: run.ID, TaskID: task.ID, Status: "dispatched", DispatchID: "original"}
				if err := saveOperation(ctx, tx, o); err != nil {
					return err
				}
				return saveResourceLease(ctx, tx, ResourceLease{ID: "lease", RunID: run.ID, OperationID: o.ID, State: "held"})
			}); err != nil {
				t.Fatal(err)
			}
			if mode == "sql-failure" {
				if _, err := s.db.Exec("CREATE TRIGGER deny_retirement BEFORE UPDATE ON runs BEGIN SELECT RAISE(ABORT,'injected'); END"); err != nil {
					t.Fatal(err)
				}
			}
			owner := recordOwner{"session", session.ID}
			_, before := readRecordLines(t, s, owner)
			file, err := s.recordPath(owner)
			if err != nil {
				t.Fatal(err)
			}
			if err := s.close(); err != nil {
				t.Fatal(err)
			}
			if mode == "corrupt" {
				before = append(before, []byte("foreign\n")...)
				if err := os.WriteFile(file, before, 0600); err != nil {
					t.Fatal(err)
				}
			}
			reject := mode == "corrupt" || mode == "sql-failure"
			rustLegacyOpen(t, path, reject)
			db, err := sql.Open("sqlite", path)
			if err != nil {
				t.Fatal(err)
			}
			defer db.Close()
			if reject {
				var version int
				if err := db.QueryRow("PRAGMA user_version").Scan(&version); err != nil || version != 11 {
					t.Fatalf("retirement incorrectly committed: %v, %d", err, version)
				}
				var state string
				if err := db.QueryRow("SELECT state FROM operations WHERE id='operation'").Scan(&state); err != nil || state != "dispatched" {
					t.Fatalf("dispatch changed during failed migration: %v, %q", err, state)
				}
				if raw, err := os.ReadFile(file); err != nil || !bytes.Equal(before, raw) {
					t.Fatalf("unverified file overwritten: %v", err)
				}
				return
			}
			assertRetirementComplete(t, &store{db: db})
			s, err = openStore(path, time.Now)
			if err != nil {
				t.Fatal(err)
			}
			defer s.close()
			got, err := s.get(ctx, run.ID)
			if err != nil || got.Status != StateInterrupted || got.EndReason != "context-retired" {
				t.Fatalf("affected Run: %+v %v", got, err)
			}
			o, err := readOperation(ctx, s.reader(ctx), "operation")
			if err != nil || o.DispatchID != "original" || o.Status != "unknown" {
				t.Fatalf("original dispatch lost: %+v %v", o, err)
			}
			for _, table := range []string{"execution_barriers", "resource_leases"} {
				var status string
				if err := db.QueryRow("SELECT state FROM " + table + " WHERE operation_id='operation'").Scan(&status); err != nil || status != "unknown" {
					t.Fatalf("missing %s protection: %s %v", table, status, err)
				}
			}
			next, err := s.get(ctx, other.ID)
			if err != nil || next.Status != StateQueued {
				t.Fatalf("unrelated Run changed: %v, %s", err, next.Status)
			}
			var callDoc string
			if err := db.QueryRow("SELECT document FROM calls WHERE id='call'").Scan(&callDoc); err != nil {
				t.Fatal(err)
			}
			var call Call
			if err := json.Unmarshal([]byte(callDoc), &call); err != nil {
				t.Fatal(err)
			}
			model := hstate.ToolFactContent(hstate.ProjectToolExecution(Run{}, nil, &call, nil), &call)
			if call.Status != StateInterrupted || call.ModelContent != model || !bytes.Equal(call.Result, rawResult) {
				t.Fatalf("interrupted tool fact differs from Go: %s / %s", call.ModelContent, model)
			}
			var text string
			if err := db.QueryRow("SELECT json_extract(document,'$.content') FROM messages WHERE run_id=? AND role='assistant'", run.ID).Scan(&text); err != nil {
				t.Fatal(err)
			}
			// Force Go to independently derive the terminal report from recovered facts.
			saved := got.Report
			got.Report = nil
			result, err := s.terminalResult(ctx, db, got)
			if err != nil || result == nil || result.Content != text {
				t.Fatalf("terminal message differs from Go: %+v %v, Rust %q", result, err, text)
			}
			if mode == "report" {
				a, _ := json.Marshal(saved)
				b, _ := json.Marshal(result.Report)
				if saved == nil || saved.Unconfirmed != 1 || !bytes.Equal(a, b) {
					t.Fatalf("terminal report differs\n%s\n%s", a, b)
				}
			}
		})
	}
}

func TestRustLegacyWorkflowInterop(t *testing.T) {
	for _, mode := range []string{"between-steps", "v1-active", "v1-cancelling", "v2-active", "v2-cancelling"} {
		t.Run(mode, func(t *testing.T) {
			ctx := context.Background()
			s, path := openRuntimeTestStore(t)
			session, task, run := sessionStoreFixture(t, s, "workflow", runtimeStoreTestTime)
			acceptSessionTestRun(t, s, task, run, true)
			installLegacyKnowledgeFixture(t, s)
			active := mode != "between-steps"
			v2 := strings.HasPrefix(mode, "v2-")
			cancelling := strings.HasSuffix(mode, "-cancelling")
			w := WorkflowInstance{ID: "workflow", SessionID: session.ID, TaskID: task.ID,
				Status: StateReady, LastSeq: "0", ReadyAt: stamp(s.now()), Revision: 1, CurrentStepID: "step"}
			if active {
				w.ActiveRunID, w.Status = run.ID, StateQueued
			}
			if v2 {
				w.LanguageVersion, w.CurrentStepID, w.RootScopeID = "workflow/v2", "node", "scope"
			}
			if cancelling {
				w.CancelRequestedAt = stamp(s.now())
			}
			if err := s.write(ctx, "legacy-workflow-fixture", func(tx *sql.Tx) error {
				raw, err := json.Marshal(w)
				if err != nil {
					return err
				}
				if _, err := tx.Exec(`INSERT INTO workflow_instances(id,request_id,canonical_input,session_id,state,ready_at,document)
 VALUES(?,?,'{}',?,?,?,?)`, w.ID, w.ID, w.SessionID, w.Status, w.ReadyAt, raw); err != nil {
					return err
				}
				if _, err := tx.Exec("INSERT INTO wiki_visible_pages VALUES('workflow',?,'page',1,'legacy')", w.ID); err != nil {
					return err
				}
				if !active {
					return nil
				}
				run.WorkflowID, run.WorkflowStepID, run.WorkflowAttempt = w.ID, w.CurrentStepID, 1
				run.LastSeq, run.RunNumber = "1", 1
				if _, err := tx.Exec("UPDATE runs SET workflow_id=? WHERE id=?", w.ID, run.ID); err != nil {
					return err
				}
				if err := saveRun(ctx, tx, &run); err != nil {
					return err
				}
				session.ActiveWorkflowID, session.ActiveRunID, session.LastSeq = w.ID, run.ID, "1"
				if err := saveSession(ctx, tx, session); err != nil {
					return err
				}
				if err := saveWorkflowAttempt(ctx, tx, WorkflowAttempt{WorkflowID: w.ID, StepID: w.CurrentStepID, Number: 1, RunID: run.ID, Status: run.Status}); err != nil {
					return err
				}
				if !v2 {
					return nil
				}
				if err := saveWorkflowScope(ctx, tx, WorkflowScope{ID: "scope", WorkflowID: w.ID, TaskID: task.ID, Status: "running",
					Body: hstate.WorkflowBody{Entry: "step", Steps: []hstate.WorkflowStepDefinition{{ID: "step", Kind: "agent"}}}}); err != nil {
					return err
				}
				return saveWorkflowNode(ctx, tx, &WorkflowNodeExecution{ID: "node", WorkflowID: w.ID, TaskID: task.ID, ScopeID: "scope", StepID: "step", RunID: run.ID, Status: run.Status})
			}); err != nil {
				t.Fatal(err)
			}
			if err := s.close(); err != nil {
				t.Fatal(err)
			}
			rustLegacyOpen(t, path, false)
			s, err := openStore(path, time.Now)
			if err != nil {
				t.Fatal(err)
			}
			defer s.close()
			assertRetirementComplete(t, s)
			got, err := readWorkflow(ctx, s.reader(ctx), w.ID)
			wantStatus, wantSeq := StateRecoveryRequired, "2"
			if !active {
				wantSeq = "1"
			}
			if cancelling {
				wantStatus = StateCancelled
			}
			if err != nil || got.Status != wantStatus || got.LastSeq != wantSeq || !got.GateClosed || got.Error == nil || got.Error.Code != "context-retired" {
				t.Fatalf("workflow fence: %+v, %v", got, err)
			}
			if !active {
				return
			}
			a, err := readWorkflowAttempt(ctx, s.reader(ctx), run.ID)
			if err != nil || a.Status != StateInterrupted || a.EventSeq != "2" {
				t.Fatalf("workflow attempt: %+v, %v", a, err)
			}
			if v2 {
				node, err := readWorkflowNode(ctx, s.reader(ctx), "node")
				if err != nil || node.Status != wantStatus || node.Revision != 2 || node.Error == nil || node.Error.Code != "context-retired" {
					t.Fatalf("workflow node: %+v, %v", node, err)
				}
			}
			if cancelling {
				session, err := readSession(ctx, s.reader(ctx), session.ID)
				if err != nil || session.ActiveWorkflowID != "" || session.ActiveRunID != "" {
					t.Fatalf("workflow session not released: %+v, %v", session, err)
				}
			}
		})
	}
}

func TestRustLegacyReplicaAckInterop(t *testing.T) {
	s, path := openRuntimeTestStore(t)
	session, task, run := sessionStoreFixture(t, s, "ack", runtimeStoreTestTime)
	acceptSessionTestRun(t, s, task, run, true)
	finishSessionTestRun(t, s, run.ID, "原回复", nil)
	installLegacyKnowledgeFixture(t, s)
	if _, err := s.db.Exec("INSERT INTO wiki_recalls VALUES(?,'{\"sources\":[{\"pageId\":\"old\"}]}')", run.ID); err != nil {
		t.Fatal(err)
	}
	owner := recordOwner{"session", session.ID}
	_, before := readRecordLines(t, s, owner)
	want := retainedRecordLines(t, before)
	if bytes.Equal(before, want) {
		t.Fatal("fixture has no records to retire")
	}
	file, err := s.recordPath(owner)
	if err != nil {
		t.Fatal(err)
	}
	if _, err := s.db.Exec(`CREATE TRIGGER interrupt_replica_ack BEFORE UPDATE ON agent_record_watermarks
 WHEN (SELECT user_version FROM pragma_user_version)=12 BEGIN SELECT RAISE(ABORT,'injected replica acknowledgement failure'); END;`); err != nil {
		t.Fatal(err)
	}
	if err := s.close(); err != nil {
		t.Fatal(err)
	}
	rustLegacyOpen(t, path, true)
	db, err := sql.Open("sqlite", path)
	if err != nil {
		t.Fatal(err)
	}
	defer db.Close()
	var version, pending int
	if err := db.QueryRow("SELECT user_version,(SELECT COUNT(*) FROM agent_record_rebuild) FROM pragma_user_version").Scan(&version, &pending); err != nil || version != 12 || pending != 1 {
		t.Fatalf("migration did not keep its committed repair marker: v%d, pending=%d, %v", version, pending, err)
	}
	if actual, err := os.ReadFile(file); err != nil || !bytes.Equal(want, actual) {
		t.Fatalf("replica was not published intact before interruption: %v", err)
	}
	if _, err := db.Exec("DROP TRIGGER interrupt_replica_ack"); err != nil {
		t.Fatal(err)
	}
	// The frozen Go reader acknowledges Rust's already-published replacement.
	s, err = openStore(path, time.Now)
	if err != nil {
		t.Fatal(err)
	}
	defer s.close()
	assertRetirementComplete(t, s)
	_, actual := readRecordLines(t, s, owner)
	if !bytes.Equal(want, actual) {
		t.Fatal("Go rewrote Rust's published replica")
	}
}
