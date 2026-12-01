package sqlite

import (
	"context"
	"database/sql"
	"os"
	"os/exec"
	"path/filepath"
	"testing"
)

func TestRustHarnessInspectorInterop(t *testing.T) {
	path := filepath.Join(t.TempDir(), "harness.sqlite")
	store, err := Open(Options{Path: path})
	if err != nil {
		t.Fatal(err)
	}
	if err := store.Close(context.Background()); err != nil {
		t.Fatal(err)
	}

	db, err := sql.Open("sqlite", path)
	if err != nil {
		t.Fatal(err)
	}
	defer db.Close()
	db.SetMaxOpenConns(1)
	_, err = db.Exec(`
PRAGMA foreign_keys=ON;
PRAGMA journal_mode=WAL;
PRAGMA wal_autocheckpoint=0;
BEGIN;
INSERT INTO sessions(id,last_activity_at,document) VALUES('chat','2026-11-30','{"id":"chat"}');
INSERT INTO tasks(id,request_id,input,document,session_id)
 VALUES('task','req-task','{}','{"id":"task"}','chat');
INSERT INTO runs(id,task_id,state,created_at,document,session_id,request_id,run_number) VALUES
 ('run-a','task','waiting-model','2026-11-30','{"sessionId":"chat"}','chat','req-a',1),
 ('run-b','task','waiting-recovery','2026-11-30','{"sessionId":"chat"}','chat','req-b',2),
 ('run-c','task','succeeded','2026-11-30','{"sessionId":"chat"}','chat','req-c',3);
INSERT INTO operations(id,run_id,model_request_id,call_index,state,document)
 VALUES('op','run-b','model',0,'unknown','{"id":"op"}');
INSERT INTO execution_barriers(id,operation_id,run_id,state,document)
 VALUES('barrier','op','run-b','unknown','{"id":"barrier"}');
COMMIT;
`)
	if err != nil {
		t.Fatal(err)
	}
	inspector := Inspector{}
	if keep, err := inspector.PreserveFacts(context.Background(), path); !keep || err != nil {
		t.Fatalf("preserve=%v, err=%v", keep, err)
	}
	if count, err := inspector.ActiveRuns(context.Background(), path); count != 2 || err != nil {
		t.Fatalf("active=%d, err=%v", count, err)
	}
	cmd := exec.Command("/rust-harness-inspector", "--ignored", "--exact", "go_v12_inspection")
	cmd.Env = append(os.Environ(), "ELYSIAN_TEST_HARNESS_GO_FILE="+path)
	if out, err := cmd.CombinedOutput(); err != nil {
		t.Fatalf("Rust inspection failed: %v\n%s", err, out)
	}
}
