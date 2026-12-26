package sqlite

import (
	"context"
	"errors"
	"fmt"
	"os"
	"path/filepath"
	"strings"
	"testing"
	"time"

	"elysian/server/internal/agent/harness/sessionstore"
)

func explainPlan(t *testing.T, s *store, query string, args ...any) string {
	t.Helper()
	rows, err := s.db.Query("EXPLAIN QUERY PLAN "+query, args...)
	if err != nil {
		t.Fatalf("EXPLAIN 失败 %q: %v", query, err)
	}
	defer rows.Close()
	var lines []string
	for rows.Next() {
		var id, parent, notused int
		var detail string
		if err := rows.Scan(&id, &parent, &notused, &detail); err != nil {
			t.Fatal(err)
		}
		lines = append(lines, detail)
	}
	return strings.Join(lines, " | ")
}

func TestExplainQueryPlansHotQueries(t *testing.T) {
	s, err := openStore(filepath.Join(t.TempDir(), "session.db"), time.Now)
	if err != nil {
		t.Fatal(err)
	}
	defer s.close()

	queries := []struct {
		name      string
		query     string
		args      []any
		wantIndex string
	}{
		{"MonitoredOperations", "SELECT o.document FROM operations o WHERE o.state IN ('waiting-task','unknown') AND (o.state='waiting-task' OR (o.state='unknown' AND (json_extract(o.document,'$.task') IS NOT NULL OR json_extract(o.document,'$.recovery') IS NOT NULL))) AND NOT EXISTS (SELECT 1 FROM execution_barriers b WHERE b.operation_id=o.id AND (b.state='reconciled' OR json_extract(b.document,'$.reconciliation') IS NOT NULL)) ORDER BY o.rowid", nil, "operations_active_state"},
		{"PendingReconciliations", "SELECT document FROM execution_barriers WHERE state='unknown' AND json_extract(document,'$.reconciliation') IS NOT NULL ORDER BY rowid LIMIT 16", nil, "execution_barriers_state"},
		{"UnresolvedBarrierCount", "SELECT COUNT(*) FROM execution_barriers WHERE state IN ('dispatched','unknown')", nil, "execution_barriers_state"},
		{"NodeBarriers", "SELECT document FROM execution_barriers WHERE run_id=?", []any{"r1"}, "execution_barriers_run"},
		{"SessionApprovals", "SELECT json_remove(document,'$.operation') FROM approvals WHERE run_id=? ORDER BY rowid", []any{"r1"}, "approvals_run"},
		{"ExpiredApprovals", "SELECT document FROM approvals WHERE state IN ('pending','approved') AND julianday(expires_at)<=julianday(?)", []any{"2026-12-26T00:00:00Z"}, "approval_active_operation"},
		{"SessionUserInputs", "SELECT document FROM user_inputs WHERE run_id=? ORDER BY rowid", []any{"r1"}, "sqlite_autoindex_user_inputs_2"},
		{"ContextItems", "SELECT document FROM context_items WHERE run_id=? ORDER BY rowid", []any{"r1"}, "context_items_run"},
		{"OperationContext", "SELECT document FROM context_items WHERE task_id=?", []any{"t1"}, "context_items_task"},
		{"AwaitRecords", `SELECT EXISTS(SELECT 1 FROM agent_record_dirty d LEFT JOIN agent_record_watermarks w ON w.owner_kind=d.owner_kind AND w.owner_id=d.owner_id WHERE EXISTS(SELECT 1 FROM agent_record_outbox o WHERE o.owner_kind=d.owner_kind AND o.owner_id=d.owner_id AND o.seq>COALESCE(w.last_seq,0) AND o.seq<=?))`, []any{int64(1000)}, "agent_record_owner"},
	}
	for _, q := range queries {
		plan := explainPlan(t, s, q.query, q.args...)
		t.Logf("%-24s => %s", q.name, plan)
		if !strings.Contains(plan, q.wantIndex) {
			t.Errorf("%s 应命中索引 %q，实际计划：%s", q.name, q.wantIndex, plan)
		}
	}
}

func TestRecordWorkerIdleWakeDoesNotSpamNotify(t *testing.T) {
	s, err := openStore(filepath.Join(t.TempDir(), "session.db"), time.Now)
	if err != nil {
		t.Fatal(err)
	}
	defer s.close()
	var notifies int
	notifyCh := make(chan struct{}, 16)
	s.startRecordWorker(func() {
		select {
		case notifyCh <- struct{}{}:
		default:
		}
	})
	// 启动首次检查后应趋于安静；再次无脏数据唤醒不得触发多余 notify。
	time.Sleep(150 * time.Millisecond)
drain:
	for {
		select {
		case <-notifyCh:
		default:
			break drain
		}
	}
	s.wakeRecordWorker()
	time.Sleep(150 * time.Millisecond)
	for {
		select {
		case <-notifyCh:
			notifies++
		default:
			if notifies != 0 {
				t.Fatalf("健康空闲态无脏记录唤醒不应触发 notify，实际触发 %d 次", notifies)
			}
			return
		}
	}
}

func seedPopulatedStore(b *testing.B, opsCount int) (*store, int64) {
	b.Helper()
	s, err := openStore(filepath.Join(b.TempDir(), "session.db"), time.Now)
	if err != nil {
		b.Fatal(err)
	}
	b.Cleanup(func() { _ = s.close() })
	now := "2026-12-26T00:00:00Z"
	tx, err := s.db.Begin()
	if err != nil {
		b.Fatal(err)
	}
	if _, err := tx.Exec(`INSERT INTO sessions(id,last_activity_at,active_run_id,last_seq,document) VALUES('s1',?,'',0,'{"id":"s1"}')`, now); err != nil {
		b.Fatal(err)
	}
	if _, err := tx.Exec(`INSERT INTO tasks(id,request_id,input,document,session_id) VALUES('t1','req-t1','{}','{"id":"t1"}','s1')`); err != nil {
		b.Fatal(err)
	}
	if _, err := tx.Exec(`INSERT INTO runs(id,task_id,state,created_at,ended_at,document,session_id,request_id,canonical_input,run_number) VALUES('r1','t1','succeeded',?,?,'{"id":"r1"}','s1','req-r1','{}',1)`, now, now); err != nil {
		b.Fatal(err)
	}
	for i := range opsCount {
		id := fmt.Sprintf("op-%05d", i)
		if _, err := tx.Exec(`INSERT INTO operations(id,run_id,model_request_id,call_index,state,document) VALUES(?,'r1','mr1',?,'completed','{"id":"`+id+`","state":"completed"}')`, id, i); err != nil {
			b.Fatal(err)
		}
		if _, err := tx.Exec(`INSERT INTO approvals(id,operation_id,run_id,state,expires_at,document) VALUES(?,?,'r1','approved',?,'{"id":"`+id+`"}')`, "ap-"+id, id, now); err != nil {
			b.Fatal(err)
		}
		if _, err := tx.Exec(`INSERT INTO execution_barriers(id,operation_id,run_id,state,document) VALUES(?,?,'r1','released','{"id":"`+id+`"}')`, "eb-"+id, id); err != nil {
			b.Fatal(err)
		}
	}
	if err := tx.Commit(); err != nil {
		b.Fatal(err)
	}
	if err := s.reconcileRecords(false); err != nil {
		b.Fatal(err)
	}
	var maxSeq int64
	if err := s.db.QueryRow("SELECT COALESCE(MAX(seq),0) FROM agent_record_outbox").Scan(&maxSeq); err != nil {
		b.Fatal(err)
	}
	return s, maxSeq
}

func BenchmarkHotQueriesPopulated2000(b *testing.B) {
	s, maxSeq := seedPopulatedStore(b, 2000)
	v := &view{store: s}
	ctx := context.Background()

	b.Run("MonitoredOperations", func(b *testing.B) {
		b.ReportAllocs()
		for b.Loop() {
			if _, err := v.MonitoredOperations(ctx); err != nil {
				b.Fatal(err)
			}
		}
	})
	b.Run("PendingReconciliations", func(b *testing.B) {
		b.ReportAllocs()
		for b.Loop() {
			if _, err := v.PendingReconciliations(ctx); err != nil {
				b.Fatal(err)
			}
		}
	})
	b.Run("SessionApprovals", func(b *testing.B) {
		b.ReportAllocs()
		for b.Loop() {
			if _, err := v.SessionApprovals(ctx, "r-missing"); err != nil {
				b.Fatal(err)
			}
		}
	})
	b.Run("AwaitRecordsClean", func(b *testing.B) {
		s.recordAsync = true
		b.ReportAllocs()
		for b.Loop() {
			if err := s.awaitRecords(ctx, maxSeq); err != nil {
				b.Fatal(err)
			}
		}
	})
}

func TestRecordWorkerDetectsRuntimeDirectorySymlinkAfterPrepared(t *testing.T) {
	dir := t.TempDir()
	dbPath := filepath.Join(dir, "agent.db")
	v, err := Open(Options{Path: dbPath, Now: time.Now})
	if err != nil {
		t.Fatal(err)
	}
	defer v.Close(context.Background())

	// 首次提交让 worker 进入已就绪健康态（prepared = true）。
	_ = createRuntimeTestRun(t, v.store, "run-1", runtimeStoreTestTime)
	deadline := time.Now().Add(3 * time.Second)
	for time.Now().Before(deadline) {
		var dirty int
		_ = v.store.db.QueryRow("SELECT COUNT(*) FROM agent_record_dirty").Scan(&dirty)
		if dirty == 0 {
			break
		}
		time.Sleep(15 * time.Millisecond)
	}

	// 将 batch-runs 子目录替换为指向外部目录的符号链接。
	batchDir := filepath.Join(v.store.recordsRoot, "batch-runs")
	decoyDir := filepath.Join(dir, "decoy")
	if err := os.MkdirAll(decoyDir, 0700); err != nil {
		t.Fatal(err)
	}
	if err := os.RemoveAll(batchDir); err != nil {
		t.Fatal(err)
	}
	if err := os.Symlink(decoyDir, batchDir); err != nil {
		t.Fatal(err)
	}

	// 新提交触发后台核对时必须识别符号链接并报永久完整性故障，绝不向外部目录写文件。
	_ = createRuntimeTestRun(t, v.store, "run-2", runtimeStoreTestTime.Add(time.Second))
	v.store.wakeRecordWorker()
	deadline = time.Now().Add(3 * time.Second)
	for time.Now().Before(deadline) {
		if err := v.DispatchError(); err != nil {
			var fault *sessionstore.Fault
			if errors.As(err, &fault) && fault.Kind == sessionstore.ReplicaIntegrity {
				entries, _ := os.ReadDir(decoyDir)
				if len(entries) != 0 {
					t.Fatalf("符号链接目标目录被非法写入：%d 个文件", len(entries))
				}
				return
			}
		}
		time.Sleep(15 * time.Millisecond)
	}
	t.Fatalf("运行期目录被替换为符号链接后未触发 ReplicaIntegrity 故障，DispatchError=%v", v.DispatchError())
}
