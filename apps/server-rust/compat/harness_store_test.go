package sqlite

import (
	"bytes"
	"context"
	"database/sql"
	"encoding/json"
	"errors"
	"os"
	"os/exec"
	"path/filepath"
	"strconv"
	"testing"
	"time"
)

func TestRustHarnessStoreInterop(t *testing.T) {
	ctx, cancel := context.WithTimeout(context.Background(), 20*time.Second)
	defer cancel()
	runRust := func(t *testing.T, path string, flags ...string) {
		t.Helper()
		cmd := exec.CommandContext(ctx, "/rust-harness-store", "--ignored", "--exact", "frozen_go_store_interop")
		cmd.Env = append(os.Environ(), "ELYSIAN_TEST_HARNESS_GO_FILE="+path)
		cmd.Env = append(cmd.Env, flags...)
		if out, err := cmd.CombinedOutput(); err != nil {
			t.Fatalf("Rust store failed: %v\n%s", err, out)
		}
	}
	open := func(t *testing.T, path string) *Store {
		t.Helper()
		store, err := Open(Options{Path: path})
		if err != nil {
			t.Fatal(err)
		}
		t.Cleanup(func() {
			if err := store.Close(context.Background()); err != nil {
				t.Error(err)
			}
		})
		return store
	}
	replicaFile := func(t *testing.T, path, id string) string {
		t.Helper()
		helper := &store{recordsRoot: filepath.Join(filepath.Dir(path), "agent-records")}
		file, err := helper.recordPath(recordOwner{kind: "session", id: id})
		if err != nil {
			t.Fatal(err)
		}
		return file
	}
	snapshot := func(t *testing.T, path, id string, seq int64) []byte {
		t.Helper()
		db, err := sql.Open("sqlite", path)
		if err != nil {
			t.Fatal(err)
		}
		defer db.Close()
		var lastSeq, size int64
		err = db.QueryRowContext(ctx, "SELECT last_seq,file_bytes FROM agent_record_watermarks WHERE owner_kind='session' AND owner_id=?", id).Scan(&lastSeq, &size)
		if err != nil || lastSeq != seq {
			t.Fatalf("record %s: watermark=%d, want %d: %v", id, lastSeq, seq, err)
		}
		data, err := os.ReadFile(replicaFile(t, path, id))
		if err != nil || int64(len(data)) != size {
			t.Fatalf("record %s: bytes=%d, want %d: %v", id, len(data), size, err)
		}
		return data
	}
	verify := func(t *testing.T, store *Store, id, title string, seq int64, action string) Session {
		t.Helper()
		session, err := store.ReadSession(ctx, id)
		if err != nil || session.Title != title || session.ModelRevision != 2 {
			t.Fatalf("session %s: %+v, %v", id, session, err)
		}
		watermark, err := store.CommittedWatermark(ctx)
		if err != nil || int64(watermark) < seq {
			t.Fatalf("watermark: %d, %v", watermark, err)
		}
		if err := store.AwaitReplicated(ctx, watermark); err != nil {
			t.Fatal(err)
		}
		file, err := store.store.recordPath(recordOwner{kind: "session", id: id})
		if err != nil {
			t.Fatal(err)
		}
		data, err := os.ReadFile(file)
		if err != nil {
			t.Fatal(err)
		}
		lines := bytes.Split(bytes.TrimSuffix(data, []byte("\n")), []byte("\n"))
		var latest recordLine
		if err := json.Unmarshal(lines[len(lines)-1], &latest); err != nil {
			t.Fatal(err)
		}
		document, err := json.Marshal(session)
		if err != nil {
			t.Fatal(err)
		}
		if latest.OwnerID != id || latest.Action != action ||
			latest.Sequence != strconv.FormatInt(seq, 10) || !bytes.Equal(latest.Document, document) {
			t.Fatalf("replica %s has unexpected contents: %+v", file, latest)
		}
		return session
	}

	continueSession := func(t *testing.T, exitAfterCommit bool) {
		path := filepath.Join(t.TempDir(), "harness.sqlite")
		store := open(t, path)
		goSession := Session{
			ID: "go-session", Title: "Go 原会话", CreatedAt: "2026-11-30T12:00:00Z",
			LastActivityAt: "2026-11-30T12:10:00Z", ModelProfileID: "fixture-model",
			ModelRevision: 2, ActiveRunID: "pending-run", ActiveWorkflowID: "pending-workflow",
			LastSeq: "17",
		}
		if err := store.CreateSession(ctx, goSession); err != nil {
			t.Fatal(err)
		}
		runRust(t, path, "ELYSIAN_TEST_HARNESS_GO_LOCKED=1")
		if err := store.Close(ctx); err != nil {
			t.Fatal(err)
		}
		if exitAfterCommit {
			replica, err := store.store.recordPath(recordOwner{kind: "session", id: goSession.ID})
			if err != nil {
				t.Fatal(err)
			}
			before, err := os.ReadFile(replica)
			if err != nil {
				t.Fatal(err)
			}
			if err := os.Chmod(replica, 0400); err != nil {
				t.Fatal(err)
			}
			runRust(t, path, "ELYSIAN_TEST_HARNESS_EXIT_AFTER_COMMIT=1")
			if err := os.Chmod(replica, 0600); err != nil {
				t.Fatal(err)
			}
			wal, err := os.Stat(path + "-wal")
			if err != nil || wal.Size() <= 32 {
				t.Fatalf("Rust did not leave committed WAL frames: %v, %v", wal, err)
			}
			after, err := os.ReadFile(replica)
			if err != nil || !bytes.Equal(before, after) {
				t.Fatalf("replica changed before Go recovered the outbox: %v", err)
			}
		} else {
			runRust(t, path)
		}
		var rustReplica []byte
		if !exitAfterCommit {
			rustReplica = snapshot(t, path, "go-session", 2)
			snapshot(t, path, "rust-session", 3)
		}
		store = open(t, path)
		got := verify(t, store, "go-session", "Rust 接续 <&>\u2028", 2, "update")
		if got.ActiveRunID != goSession.ActiveRunID || got.ActiveWorkflowID != goSession.ActiveWorkflowID ||
			got.CreatedAt != goSession.CreatedAt || got.LastActivityAt != goSession.LastActivityAt ||
			got.LastSeq != goSession.LastSeq || got.ModelProfileID != goSession.ModelProfileID {
			t.Fatalf("prior session facts changed: %+v", got)
		}
		verify(t, store, "rust-session", "Rust 新会话", 3, "insert")
		if !exitAfterCommit && !bytes.Equal(rustReplica, snapshot(t, path, "go-session", 2)) {
			t.Fatal("Go did not preserve Rust's JSONL bytes")
		}
	}
	t.Run("go-rust-go", func(t *testing.T) { continueSession(t, false) })
	t.Run("go-rust-exit-after-commit-go", func(t *testing.T) { continueSession(t, true) })

	t.Run("rust-fresh-go", func(t *testing.T) {
		path := filepath.Join(t.TempDir(), "harness.sqlite")
		runRust(t, path, "ELYSIAN_TEST_HARNESS_RUST_FRESH=1")
		prefix := snapshot(t, path, "rust-fresh", 1)
		store := open(t, path)
		verify(t, store, "rust-fresh", "Rust 首写", 1, "insert")
		if _, err := store.RenameSession(ctx, "rust-fresh", "Go 接续"); err != nil {
			t.Fatal(err)
		}
		verify(t, store, "rust-fresh", "Go 接续", 2, "update")
		if !bytes.HasPrefix(snapshot(t, path, "rust-fresh", 2), prefix) {
			t.Fatal("Go did not append after the Rust record")
		}
	})

	t.Run("go-record-prefix", func(t *testing.T) {
		path := filepath.Join(t.TempDir(), "harness.sqlite")
		store := open(t, path)
		const raw = `  { "z": 9007199254740993, "a": -0, "a":[1e+007, "\uD800", " <&> \u2028 "] }  `
		_, err := store.store.db.Exec(`INSERT INTO agent_record_outbox(owner_kind,owner_id,fact_type,fact_key,action,document)
 VALUES('mcp-probe','opaque','probe','payload','insert',?)`, raw)
		if err != nil {
			t.Fatal(err)
		}
		if err := store.AwaitReplicated(ctx, 1); err != nil {
			t.Fatal(err)
		}
		file, err := store.store.recordPath(recordOwner{"mcp-probe", "opaque"})
		if err != nil {
			t.Fatal(err)
		}
		if err := store.Close(ctx); err != nil {
			t.Fatal(err)
		}
		want, err := os.ReadFile(file)
		if err != nil {
			t.Fatal(err)
		}
		if err := os.WriteFile(file, want[:len(want)-10], 0600); err != nil {
			t.Fatal(err)
		}
		runRust(t, path, "ELYSIAN_TEST_HARNESS_RECOVER_ONLY=1")
		got, err := os.ReadFile(file)
		if err != nil || !bytes.Equal(got, want) {
			t.Fatalf("Rust did not reproduce the frozen Go record: %v\n%s\n%s", err, got, want)
		}
	})

	t.Run("go-history", func(t *testing.T) {
		s, path := openRuntimeTestStore(t)
		run := createRuntimeTestRun(t, s, "history", runtimeStoreTestTime)
		run = startRuntimeTestRun(t, s, run.ID)
		_, err := s.change(ctx, run.ID, "test-history", func(tx *sql.Tx, run *Run) error {
			call := Call{
				ID: "call-" + run.ID, RunID: run.ID, Tool: "docker_containers_list",
				Status: StateSucceeded, StartedAt: run.StartedAt, EndedAt: run.StartedAt,
				Args: map[string]any{}, Result: json.RawMessage(`{"n":9007199254740993,"fraction":-0}`),
			}
			if err := saveCall(ctx, tx, call); err != nil {
				return err
			}
			run.Status = StateSucceeded
			run.EndedAt = call.EndedAt
			return s.event(ctx, tx, run, "run/finished", call.ID, &call.StepIndex, nil)
		})
		if err != nil {
			t.Fatal(err)
		}
		var raw string
		if err := s.db.QueryRow("SELECT document FROM runs WHERE id=?", run.ID).Scan(&raw); err != nil {
			t.Fatal(err)
		}
		documents := func(query string) []string {
			t.Helper()
			rows, err := s.db.Query(query, run.ID)
			if err != nil {
				t.Fatal(err)
			}
			defer rows.Close()
			items := []string{}
			for rows.Next() {
				var doc string
				if err := rows.Scan(&doc); err != nil {
					t.Fatal(err)
				}
				items = append(items, doc)
			}
			if err := rows.Err(); err != nil {
				t.Fatal(err)
			}
			return items
		}
		wants, err := json.Marshal(map[string]any{
			"run":    raw,
			"calls":  documents("SELECT document FROM calls WHERE run_id=? ORDER BY step_index"),
			"events": documents("SELECT document FROM run_events WHERE run_id=? ORDER BY seq"),
		})
		if err != nil {
			t.Fatal(err)
		}
		if err := os.WriteFile(filepath.Join(filepath.Dir(path), "history.json"), wants, 0600); err != nil {
			t.Fatal(err)
		}
		if err := s.close(); err != nil {
			t.Fatal(err)
		}
		runRust(t, path, "ELYSIAN_TEST_HARNESS_HISTORY="+run.ID)
	})

	for _, published := range []bool{false, true} {
		name := "go-retirement-before-replace"
		if published {
			name = "go-retirement-before-ack"
		}
		t.Run(name, func(t *testing.T) {
			s, path := openRuntimeTestStore(t)
			// Use the same historical v11 fixture and retirement transaction as the Go implementation.
			session, task, run := sessionStoreFixture(t, s, "retained", runtimeStoreTestTime)
			acceptSessionTestRun(t, s, task, run, true)
			finishSessionTestRun(t, s, run.ID, "原回复", nil)
			installLegacyKnowledgeFixture(t, s)
			if _, err := s.db.Exec("INSERT INTO wiki_recalls VALUES(?, '{\"sources\":[{\"pageId\":\"page\",\"revision\":1}]}')", run.ID); err != nil {
				t.Fatal(err)
			}
			owner := recordOwner{"session", session.ID}
			_, prior := readRecordLines(t, s, owner)
			want := retainedRecordLines(t, prior)
			if bytes.Equal(prior, want) {
				t.Fatal("fixture has no retired records")
			}
			if err := s.removeLegacyKnowledge(); err != nil {
				t.Fatal(err)
			}
			if published {
				interrupted := errors.New("interrupted after replacement")
				s.setRecordHook(func(stage string) error {
					if stage == "retirement-published" {
						return interrupted
					}
					return nil
				})
				if err := s.rebuildRetiredRecords(); !errors.Is(err, interrupted) {
					t.Fatalf("fixture did not stop after replacement: %v", err)
				}
			}
			file, err := s.recordPath(owner)
			if err != nil {
				t.Fatal(err)
			}
			if err := s.close(); err != nil {
				t.Fatal(err)
			}
			runRust(t, path, "ELYSIAN_TEST_HARNESS_RECOVER_ONLY=1")
			got, err := os.ReadFile(file)
			if err != nil || !bytes.Equal(got, want) {
				t.Fatalf("retained replica bytes changed: %v", err)
			}
			store := open(t, path)
			assertRetirementComplete(t, store.store)
		})
	}
}

func TestRustHarnessBatchInterop(t *testing.T) {
	ctx, cancel := context.WithTimeout(context.Background(), 20*time.Second)
	defer cancel()
	s, path := openRuntimeTestStore(t)
	task := Task{ID: "go-task", RequestID: "go:batch", Kind: "tool-batch", DriverVersion: "v1",
		CreatedAt: stamp(runtimeStoreTestTime), Steps: []Step{{Tool: "docker_self_container", Args: map[string]any{}}}}
	run := Run{ID: "go-run", TaskID: task.ID, Status: StateQueued, CreatedAt: task.CreatedAt, Limits: DefaultLimits(), LastSeq: "0"}
	if err := s.create(ctx, task, run, `{"kind":"tool-batch","steps":[{"tool":"docker_self_container","args":{}}]}`); err != nil {
		t.Fatal(err)
	}
	if err := s.close(); err != nil {
		t.Fatal(err)
	}
	cmd := exec.CommandContext(ctx, "/rust-harness-store", "--ignored", "--exact", "frozen_go_store_interop")
	cmd.Env = append(os.Environ(), "ELYSIAN_TEST_HARNESS_GO_FILE="+path, "ELYSIAN_TEST_HARNESS_BATCH=1")
	if output, err := cmd.CombinedOutput(); err != nil {
		t.Fatalf("Rust admission failed: %v\n%s", err, output)
	}
	s, err := openStore(path, time.Now)
	if err != nil {
		t.Fatal(err)
	}
	defer s.close()
	got, canonical, err := s.request(ctx, "rust:batch")
	if err != nil || got.Task == nil || got.Status != StateQueued || got.LastSeq != "1" || got.Limits != DefaultLimits() ||
		len(got.Task.Steps) != 1 || got.Task.Steps[0].Tool != "docker_images_list" || got.Task.DriverVersion != "v1" ||
		canonical != `{"kind":"tool-batch","steps":[{"tool":"docker_images_list","args":{}}]}` {
		t.Fatalf("Go cannot read Rust admission: %+v %q %v", got, canonical, err)
	}
	at, err := time.Parse(time.RFC3339Nano, got.CreatedAt)
	if err != nil {
		t.Fatal(err)
	}
	want, _ := openRuntimeTestStore(t)
	want.now = func() time.Time { return at }
	goTask := Task{ID: got.TaskID, RequestID: "rust:batch", Kind: "tool-batch", DriverVersion: "v1", CreatedAt: got.CreatedAt,
		Steps: []Step{{Tool: "docker_images_list", Args: map[string]any{}}}}
	goRun := Run{ID: got.ID, TaskID: goTask.ID, Status: StateQueued, CreatedAt: got.CreatedAt, Limits: DefaultLimits(), LastSeq: "0"}
	if err := want.create(ctx, goTask, goRun, canonical); err != nil {
		t.Fatal(err)
	}
	owner := recordOwner{"batch-run", got.ID}
	actual, _ := readRecordLines(t, s, owner)
	expected, _ := readRecordLines(t, want, owner)
	if len(actual) != 4 || len(actual) != len(expected) {
		t.Fatalf("different publication count: %d / %d", len(actual), len(expected))
	}
	for i, line := range actual {
		if line.Type != expected[i].Type || line.Action != expected[i].Action || !bytes.Equal(line.Document, expected[i].Document) {
			t.Fatalf("different %s / %s: %s\n%s", line.Type, line.Action, line.Document, expected[i].Document)
		}
	}
	// The Go rollback reader can append to this same run's Rust-created records.
	if _, err := s.change(ctx, got.ID, "verify-go-continuation", func(tx *sql.Tx, r *Run) error {
		r.Status = StateCancelled
		r.EndedAt = stamp(s.now())
		return s.event(ctx, tx, r, "run/cancelled", "", nil, nil)
	}); err != nil {
		t.Fatal(err)
	}
	after, _ := readRecordLines(t, s, owner)
	if len(after) != 6 {
		t.Fatalf("Go did not append a cancellation to Rust's run: %d records", len(after))
	}
}

func TestRustHarnessBatchWorkerInterop(t *testing.T) {
	if _, err := os.Stat("/rust-harness-candidate"); os.IsNotExist(err) {
		t.Skip("pass elysian-candidate to verify-go.sh")
	}
	ctx, cancel := context.WithTimeout(context.Background(), 20*time.Second)
	defer cancel()
	s, path := openRuntimeTestStore(t)
	task := Task{ID: "go-batch-task", RequestID: "go:worker", Kind: "tool-batch", DriverVersion: "v1",
		CreatedAt: stamp(runtimeStoreTestTime), Steps: []Step{
			{Tool: "docker_images_list", Args: map[string]any{}},
			{Tool: "docker_self_container", Args: map[string]any{}},
		}}
	run := Run{ID: "go-batch-run", TaskID: task.ID, Status: StateQueued, CreatedAt: task.CreatedAt, Limits: DefaultLimits(), LastSeq: "0"}
	if err := s.create(ctx, task, run, `{"kind":"tool-batch","steps":[{"tool":"docker_images_list","args":{}},{"tool":"docker_self_container","args":{}}]}`); err != nil {
		t.Fatal(err)
	}
	owner := recordOwner{"batch-run", run.ID}
	_, prefix := readRecordLines(t, s, owner)
	record, err := s.recordPath(owner)
	if err != nil {
		t.Fatal(err)
	}
	if err := s.close(); err != nil {
		t.Fatal(err)
	}
	cmd := exec.CommandContext(ctx, "/rust-harness-store", "--ignored", "--exact", "frozen_go_store_interop")
	cmd.Env = append(os.Environ(), "ELYSIAN_TEST_HARNESS_GO_FILE="+path, "ELYSIAN_TEST_HARNESS_BATCH_WORKER=1",
		"ELYSIAN_TEST_CANDIDATE=/rust-harness-candidate")
	if output, err := cmd.CombinedOutput(); err != nil {
		t.Fatalf("Rust worker execution failed: %v\n%s", err, output)
	}
	before, err := os.ReadFile(record)
	if err != nil || !bytes.HasPrefix(before, prefix) {
		t.Fatalf("the Go relay prefix changed: %v", err)
	}
	s, err = openStore(path, time.Now)
	if err != nil {
		t.Fatal(err)
	}
	defer s.close()
	got, err := s.get(ctx, run.ID)
	if err != nil || got.Status != StateSucceeded || got.LastSeq != "7" || got.Usage.Calls != 2 || got.EndReason != "completed" {
		t.Fatalf("invalid durable run: %+v, %v", got, err)
	}
	calls, err := readDocuments[Call](ctx, s.reader(ctx), "SELECT document FROM calls WHERE run_id=? ORDER BY step_index", run.ID)
	if err != nil || len(calls) != 2 {
		t.Fatalf("invalid step ledger: %v, %v", calls, err)
	}
	const result = `{"count":9007199254740993,"zero":-0}`
	for i, call := range calls {
		if call.Status != StateSucceeded || call.Tool != task.Steps[i].Tool || string(call.Result) != result ||
			call.ModelContent != `{"result":`+result+`,"truncated":false}` {
			t.Fatalf("invalid final tool receipt: %+v", call)
		}
	}
	if got.Usage.ResultBytes != 2*len(result) {
		t.Fatalf("invalid charged result bytes: %d", got.Usage.ResultBytes)
	}
	after, err := os.ReadFile(record)
	if err != nil || !bytes.Equal(before, after) {
		t.Fatalf("Go rewrote a Rust receipt: %v", err)
	}
}
