use elysian_agent_worker::process::{Options as WorkerOptions, Worker};
use elysian_panel::harness::batch::runtime::{BatchRuntime, BatchTools, ToolFuture, ToolIntent};
use elysian_panel::harness::state::batch_execution::Failure;
use serde_json::value::RawValue;
use tokio::sync::Notify;

use elysian_panel::harness::{
    batch,
    sessionstore::{ReadView, ReplicaError, SessionStore, UpdateError, sqlite::SqliteStore},
    state::{
        Session,
        batch::{BatchInput, BatchLimits, BatchRejection, BatchStep},
    },
};
use rusqlite::Connection;
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::{
    fs, io,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};
use tokio_util::sync::CancellationToken;

struct Fixture(PathBuf);

impl Fixture {
    fn new() -> Self {
        let mut bytes = [0; 16];
        getrandom::fill(&mut bytes).unwrap();
        let path = std::env::temp_dir().join(format!(
            "elysian-harness-store-{:032x}",
            u128::from_be_bytes(bytes)
        ));
        fs::create_dir(&path).unwrap();
        Self(path)
    }

    fn path(&self) -> PathBuf {
        self.0.join("harness.sqlite")
    }

    fn record(&self, id: &str) -> PathBuf {
        let digest = Sha256::digest(id.as_bytes());
        self.0
            .join("agent-records/sessions")
            .join(format!("{digest:x}.jsonl"))
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn session(id: &str, title: &str) -> Session {
    Session {
        id: id.into(),
        title: title.into(),
        created_at: "2026-11-30T12:34:56.789Z".into(),
        last_activity_at: "2026-11-30T12:34:56.789Z".into(),
        model_profile_id: "fixture-model".into(),
        model_revision: 2,
        last_seq: "0".into(),
        ..Session::default()
    }
}

#[test]
fn initializes_exact_go_v12_and_uses_an_exclusive_lock() {
    let fixture = Fixture::new();
    let store = SqliteStore::open(&fixture.path()).unwrap();
    assert!(
        matches!(SqliteStore::open(&fixture.path()), Err(err) if err.kind() == io::ErrorKind::WouldBlock)
    );
    assert_eq!(store.committed_watermark().unwrap(), 0);
    let db = Connection::open(fixture.path()).unwrap();
    let version: i64 = db
        .pragma_query_value(None, "user_version", |row| row.get(0))
        .unwrap();
    assert_eq!(version, 12);
    let mut stmt = db
        .prepare("SELECT type,name,sql FROM sqlite_schema ORDER BY type,name")
        .unwrap();
    let rows = stmt
        .query_map([], |row| {
            Ok(serde_json::json!({
                "type": row.get::<_, String>(0)?,
                "name": row.get::<_, String>(1)?,
                "sql": row.get::<_, Option<String>>(2)?,
            }))
        })
        .unwrap()
        .collect::<Result<Vec<_>, _>>()
        .unwrap();
    let baseline: Value =
        serde_json::from_str(include_str!("../../compat/go-inventory.json")).unwrap();
    assert_eq!(
        rows,
        *baseline["harnessSqlite"]["objects"].as_array().unwrap()
    );
    drop(stmt);
    drop(db);
    drop(store);
    assert_eq!(
        SqliteStore::open(&fixture.path())
            .unwrap()
            .committed_watermark()
            .unwrap(),
        0
    );
}

#[test]
fn rolls_back_session_and_outbox_without_replaying_the_callback() {
    let fixture = Fixture::new();
    let store = SqliteStore::open(&fixture.path()).unwrap();
    let cancel = CancellationToken::new();
    let mut attempts = 0;
    let initial = session("one", "初始 <&>");
    let result = store.update(&cancel, &mut |tx| {
        attempts += 1;
        tx.save_session(&initial)?;
        assert_eq!(tx.session("one")?, Some(initial.clone()));
        let mut invalid = session("two", "无效");
        invalid.last_seq = "01".into();
        tx.save_session(&invalid)
    });
    assert!(
        matches!(result, Err(UpdateError::NotCommitted(err)) if err.kind() == io::ErrorKind::InvalidInput)
    );
    assert_eq!(attempts, 1);
    assert_eq!(store.session("one").unwrap(), None);
    assert_eq!(store.committed_watermark().unwrap(), 0);
    assert!(!store.write_faulted());
    assert!(matches!(
        store.update(&cancel, &mut |tx| tx.save_session(&session("", "缺失编号"))),
        Err(UpdateError::NotCommitted(err)) if err.kind() == io::ErrorKind::InvalidInput
    ));

    assert_eq!(
        store
            .update(&cancel, &mut |tx| tx.save_session(&initial))
            .unwrap()
            .watermark,
        1
    );
    assert_eq!(
        store
            .update(&cancel, &mut |tx| tx.save_session(&initial))
            .unwrap()
            .watermark,
        1
    );
    assert_eq!(store.session("one").unwrap(), Some(initial));
    let db = Connection::open(fixture.path()).unwrap();
    let (document, outbox, tracked): (String, String, bool) = db
        .query_row(
            "SELECT document, (SELECT document FROM agent_record_outbox WHERE seq=1),
          EXISTS(SELECT 1 FROM agent_record_dirty WHERE owner_kind='session' AND owner_id='one') OR
          EXISTS(SELECT 1 FROM agent_record_watermarks WHERE owner_kind='session' AND owner_id='one' AND last_seq=1)
         FROM sessions WHERE id='one'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .unwrap();
    assert_eq!(document, outbox);
    assert!(document.contains(r#"初始 \u003c\u0026\u003e"#));
    assert!(tracked);
    cancel.cancel();
    assert!(matches!(
        store.update(&cancel, &mut |_| panic!("cancelled callback ran")),
        Err(UpdateError::NotCommitted(err)) if err.kind() == io::ErrorKind::Interrupted
    ));
}

#[test]
fn a_failed_commit_keeps_write_protection_after_a_successful_read() {
    let fixture = Fixture::new();
    let store = SqliteStore::open(&fixture.path()).unwrap();
    let db = Connection::open(fixture.path()).unwrap();
    db.execute_batch(
        "CREATE TABLE parent_fact(id TEXT PRIMARY KEY);
         CREATE TABLE required_fact(
           session_id TEXT REFERENCES parent_fact(id) DEFERRABLE INITIALLY DEFERRED
         );
         CREATE TRIGGER fixture_require_fact AFTER INSERT ON sessions
         WHEN NEW.id = 'unconfirmed'
         BEGIN INSERT INTO required_fact VALUES(NEW.id); END;",
    )
    .unwrap();
    drop(db);

    let cancel = CancellationToken::new();
    let mut attempts = 0;
    let result = store.update(&cancel, &mut |tx| {
        attempts += 1;
        tx.save_session(&session("unconfirmed", "故障夹具"))
    });
    assert!(matches!(result, Err(UpdateError::CommitUnknown(_))));
    assert_eq!(attempts, 1);
    assert_eq!(store.session("unconfirmed").unwrap(), None);
    assert_eq!(store.committed_watermark().unwrap(), 0);
    assert!(store.write_faulted());

    // Receipts that were already in flight may still be saved.
    assert_eq!(
        store
            .update(&cancel, &mut |tx| tx
                .save_session(&session("late", "迟到回执")))
            .unwrap()
            .watermark,
        1
    );
    assert!(store.write_faulted());
}

#[test]
fn concurrent_transactions_read_latest_committed_state() {
    let fixture = Fixture::new();
    let store = Arc::new(SqliteStore::open(&fixture.path()).unwrap());
    let cancel = CancellationToken::new();
    store
        .update(&cancel, &mut |tx| tx.save_session(&session("one", "")))
        .unwrap();
    let threads: Vec<_> = (0..8)
        .map(|index| {
            let store = store.clone();
            let cancel = cancel.clone();
            std::thread::spawn(move || {
                store
                    .update(&cancel, &mut |tx| {
                        let mut current = tx.session("one")?.unwrap();
                        current.title.push(char::from(b'a' + index));
                        tx.save_session(&current)
                    })
                    .unwrap()
                    .watermark
            })
        })
        .collect();
    let mut watermarks: Vec<_> = threads
        .into_iter()
        .map(|thread| thread.join().unwrap())
        .collect();
    watermarks.sort_unstable();
    assert_eq!(watermarks, (2..=9).collect::<Vec<_>>());
    let mut title: Vec<_> = store
        .session("one")
        .unwrap()
        .unwrap()
        .title
        .chars()
        .collect();
    title.sort_unstable();
    assert_eq!(title, ('a'..='h').collect::<Vec<_>>());
}

#[test]
fn protects_existing_facts_and_can_resume_empty_initialization() {
    let fixture = Fixture::new();
    let path = fixture.path();
    let sidecar = path.with_file_name("harness.sqlite-wal");
    fs::write(&sidecar, b"retained wal").unwrap();
    assert!(SqliteStore::open(&path).is_err());
    assert!(!path.exists());
    fs::remove_file(sidecar).unwrap();
    let replica_dir = fixture.0.join("agent-records/sessions");
    fs::create_dir_all(&replica_dir).unwrap();
    let replica = replica_dir.join("prior.jsonl");
    fs::write(&replica, b"prior history").unwrap();
    assert!(SqliteStore::open(&path).is_err());
    assert!(!path.exists());
    fs::remove_file(replica).unwrap();

    let db = Connection::open(&path).unwrap();
    db.pragma_update(None, "user_version", 11).unwrap();
    drop(db);
    let before = fs::read(&path).unwrap();
    assert!(
        matches!(SqliteStore::open(&path), Err(err) if err.kind() == io::ErrorKind::InvalidData)
    );
    assert_eq!(fs::read(&path).unwrap(), before);
    let db = Connection::open(&path).unwrap();
    db.pragma_update(None, "user_version", 0).unwrap();
    drop(db);
    assert!(fs::metadata(&path).unwrap().len() > 0);
    assert!(SqliteStore::open(&path).is_ok());
}

async fn replicated(store: &dyn SessionStore, target: i64) -> Result<(), ReplicaError> {
    tokio::time::timeout(
        Duration::from_secs(5),
        store.await_replicated(target, &CancellationToken::new()),
    )
    .await
    .expect("replica wait exceeded fixture deadline")
}

#[tokio::test]
async fn recovers_torn_or_missing_replica_but_preserves_divergent_bytes() {
    let fixture = Fixture::new();
    let path = fixture.path();
    let record = fixture.record("one");
    let cancel = CancellationToken::new();
    let store = SqliteStore::open(&path).unwrap();
    let original = session("one", "早期事实<&>\u{2029}");
    let watermark = store
        .update(&cancel, &mut |tx| tx.save_session(&original))
        .unwrap()
        .watermark;
    assert_eq!(watermark, 1);
    replicated(&store, watermark).await.unwrap();
    let expected = fs::read(&record).unwrap();
    drop(store);

    fs::write(&record, &expected[..expected.len() - 7]).unwrap();
    let store = SqliteStore::open(&path).unwrap();
    replicated(&store, 1).await.unwrap();
    assert_eq!(fs::read(&record).unwrap(), expected);
    drop(store);

    fs::remove_file(&record).unwrap();
    let store = SqliteStore::open(&path).unwrap();
    replicated(&store, 1).await.unwrap();
    assert_eq!(fs::read(&record).unwrap(), expected);
    drop(store);

    let mut changed = expected.clone();
    changed[0] = b'!';
    fs::write(&record, &changed).unwrap();
    let store = SqliteStore::open(&path).unwrap();
    assert!(matches!(
        replicated(&store, 1).await,
        Err(ReplicaError::Integrity(_))
    ));
    assert_eq!(fs::read(&record).unwrap(), changed);
    assert_eq!(store.session("one").unwrap(), Some(original));
    let late = store
        .update(&cancel, &mut |tx| {
            tx.save_session(&session("late", "迟到事实"))
        })
        .unwrap();
    assert!(matches!(
        replicated(&store, late.watermark).await,
        Err(ReplicaError::Integrity(_))
    ));
    assert_eq!(store.committed_watermark().unwrap(), 2);
    drop(store);
    assert_eq!(fs::read(&record).unwrap(), changed);

    fs::write(&record, expected).unwrap();
    let store = SqliteStore::open(&path).unwrap();
    replicated(&store, 2).await.unwrap();
    assert!(fixture.record("late").is_file());
}

#[tokio::test]
async fn retries_failed_watermark_without_replaying_committed_facts() {
    let fixture = Fixture::new();
    let path = fixture.path();
    let store = SqliteStore::open(&path).unwrap();
    replicated(&store, 0).await.unwrap();
    let db = Connection::open(&path).unwrap();
    db.execute_batch(
        "CREATE TRIGGER fixture_stop_watermark
         BEFORE INSERT ON agent_record_watermarks
         BEGIN SELECT RAISE(ABORT, 'fixture watermark failure'); END;",
    )
    .unwrap();
    let cancel = CancellationToken::new();
    let one = session("one", "已提交");
    let receipt = store
        .update(&cancel, &mut |tx| tx.save_session(&one))
        .unwrap();
    assert!(
        matches!(replicated(&store, receipt.watermark).await, Err(ReplicaError::Unavailable(message)) if message.contains("fixture watermark failure"))
    );
    assert_eq!(store.session("one").unwrap(), Some(one));
    let record = fixture.record("one");
    let bytes_before = fs::read(&record).unwrap();
    assert_eq!(
        bytes_before.iter().filter(|byte| **byte == b'\n').count(),
        1
    );
    let late = store
        .update(&cancel, &mut |tx| {
            tx.save_session(&session("two", "副本故障后提交"))
        })
        .unwrap();
    cancel.cancel();
    assert_eq!(
        store.await_replicated(late.watermark, &cancel).await,
        Err(ReplicaError::Cancelled)
    );
    db.execute_batch("DROP TRIGGER fixture_stop_watermark")
        .unwrap();
    tokio::time::timeout(Duration::from_secs(6), async {
        loop {
            match replicated(&store, late.watermark).await {
                Ok(()) => break,
                Err(ReplicaError::Unavailable(_)) => {
                    tokio::time::sleep(Duration::from_millis(30)).await
                }
                Err(error) => panic!("{error}"),
            }
        }
    })
    .await
    .unwrap();
    assert_eq!(fs::read(&record).unwrap(), bytes_before);
    let count: i64 = db
        .query_row("SELECT COUNT(*) FROM agent_record_outbox", [], |row| {
            row.get(0)
        })
        .unwrap();
    assert_eq!(count, 2);
    assert!(fixture.record("two").is_file());
}

#[tokio::test]
async fn pending_cleanup_removes_only_the_named_replica() {
    let fixture = Fixture::new();
    let path = fixture.path();
    let store = SqliteStore::open(&path).unwrap();
    let receipt = store
        .update(&CancellationToken::new(), &mut |tx| {
            tx.save_session(&session("obsolete", "待清除"))?;
            tx.save_session(&session("keep", "继续保留"))
        })
        .unwrap();
    replicated(&store, receipt.watermark).await.unwrap();
    let obsolete = fixture.record("obsolete");
    let keep = fixture.record("keep");
    let prior = fs::read(&keep).unwrap();
    drop(store);
    let db = Connection::open(&path).unwrap();
    db.execute_batch(
        "BEGIN;
         DELETE FROM sessions WHERE id='obsolete';
         DELETE FROM agent_record_outbox WHERE owner_id='obsolete';
         INSERT INTO agent_record_cleanup VALUES('session','obsolete');
         COMMIT;",
    )
    .unwrap();
    drop(db);
    assert!(obsolete.is_file());

    let store = SqliteStore::open(&path).unwrap();
    replicated(&store, receipt.watermark).await.unwrap();
    assert!(!obsolete.exists());
    assert_eq!(fs::read(&keep).unwrap(), prior);
    let db = Connection::open(&path).unwrap();
    let pending: i64 = db
        .query_row(
            "SELECT (SELECT COUNT(*) FROM agent_record_cleanup) +
                (SELECT COUNT(*) FROM agent_record_watermarks WHERE owner_id='obsolete')",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(pending, 0);
}

#[tokio::test]
async fn refuses_unverified_retirement_replacement_without_acking() {
    let fixture = Fixture::new();
    let path = fixture.path();
    let store = SqliteStore::open(&path).unwrap();
    let receipt = store
        .update(&CancellationToken::new(), &mut |tx| {
            tx.save_session(&session("one", "保留的会话"))
        })
        .unwrap();
    replicated(&store, receipt.watermark).await.unwrap();
    drop(store);
    let record = fixture.record("one");
    fs::write(&record, b"unverified history\n").unwrap();
    let db = Connection::open(&path).unwrap();
    db.execute(
        "INSERT INTO agent_record_rebuild VALUES('session','one','wrong-digest')",
        [],
    )
    .unwrap();
    drop(db);
    assert!(matches!(SqliteStore::open(&path),
        Err(error) if error.to_string().contains("与已核验内容不一致")
    ));
    assert_eq!(fs::read(&record).unwrap(), b"unverified history\n");
    let db = Connection::open(&path).unwrap();
    let pending: i64 = db
        .query_row("SELECT COUNT(*) FROM agent_record_rebuild", [], |row| {
            row.get(0)
        })
        .unwrap();
    assert_eq!(pending, 1);
    assert_eq!(fs::read_dir(record.parent().unwrap()).unwrap().count(), 1);
}

#[test]
fn preserves_frozen_run_documents_and_go_cursor_boundaries() {
    let fixture = Fixture::new();
    let path = fixture.path();
    drop(SqliteStore::open(&path).unwrap());
    let db = Connection::open(&path).unwrap();
    let run = r#"{"id":"run","status":"succeeded","lastSeq":"2","snapshot":{"tools":[{"catalogDigest":"frozen"}]},"report":{"marker":9007199254740993}}"#;
    let result = r#"{"result":{"n":-0,"other":1e+007},"status":"succeeded"}"#;
    db.execute_batch(
        "INSERT INTO tasks(id, request_id, input, document) VALUES('task','request','{}','{}');",
    )
    .unwrap();
    db.execute(
        "INSERT INTO runs(id,task_id,state,created_at,document,request_id)
         VALUES('run','task','succeeded','2026-11-30',?,'request')",
        [run],
    )
    .unwrap();
    db.execute(
        "INSERT INTO calls(id,run_id,step_index,state,document) VALUES
         ('first','run',0,'succeeded',?),('later','run',3,'succeeded','{\"stepIndex\":3}')",
        [result],
    )
    .unwrap();
    db.execute_batch(
        "INSERT INTO run_events VALUES('run',1,'{\"seq\":\"1\"}'),('run',2,'{\"seq\":\"2\"}');",
    )
    .unwrap();
    drop(db);

    let store = SqliteStore::open(&path).unwrap();
    assert_eq!(store.run("run").unwrap().unwrap().get(), run);
    assert!(store.run("absent").unwrap().is_none());
    let first = store.run_calls("run", "", 1).unwrap();
    assert_eq!(first.items[0].get(), result);
    assert_eq!(first.next_cursor.as_deref(), Some("1"));
    assert!(first.has_more);
    let last = store
        .run_calls("run", first.next_cursor.as_deref().unwrap(), 1)
        .unwrap();
    assert_eq!(last.items[0].get(), r#"{"stepIndex":3}"#);
    assert!(last.next_cursor.is_none() && !last.has_more);

    let first = store.run_events("run", "", 1).unwrap();
    assert_eq!(first.next_cursor.as_deref(), Some("1"));
    assert!(first.has_more);
    let last = store.run_events("run", "1", 1).unwrap();
    assert_eq!(last.next_cursor.as_deref(), Some("2"));
    assert!(!last.has_more);
    let empty = store.run_events("run", "2", 0).unwrap();
    assert_eq!(empty.next_cursor.as_deref(), Some("2"));
    assert!(empty.items.is_empty());
    for cursor in ["3", "01", "9223372036854775808", "-1"] {
        assert_eq!(
            store.run_events("run", cursor, 1).unwrap_err().kind(),
            io::ErrorKind::InvalidInput
        );
    }
    assert_eq!(
        store.run_calls("run", "", 201).unwrap_err().kind(),
        io::ErrorKind::InvalidInput
    );
    assert_eq!(
        store.run_calls("absent", "", 1).unwrap_err().kind(),
        io::ErrorKind::NotFound
    );
}

fn batch_input(request: &str, tool: &str) -> BatchInput {
    BatchInput {
        request_id: request.into(),
        kind: "tool-batch".into(),
        steps: vec![BatchStep {
            tool: tool.into(),
            args: None,
        }],
    }
}

fn rejection(error: UpdateError, code: &str) {
    let UpdateError::NotCommitted(error) = error else {
        panic!("unexpected commit error: {error}");
    };
    let rejection = error
        .get_ref()
        .and_then(|error| error.downcast_ref::<BatchRejection>())
        .unwrap();
    assert_eq!(rejection.code, code);
}

#[tokio::test]
async fn batch_admission_is_atomic_and_idempotent_across_threads_and_reopen() {
    let fixture = Fixture::new();
    let store = Arc::new(SqliteStore::open(&fixture.path()).unwrap());
    let cancel = CancellationToken::new();
    let limits = BatchLimits {
        queue_capacity: 1,
        ..Default::default()
    };
    let submitters: Vec<_> = (0..6)
        .map(|_| {
            let store = store.clone();
            let cancel = cancel.clone();
            std::thread::spawn(move || {
                batch::submit(
                    &*store,
                    &cancel,
                    batch_input("client:1", "docker_containers_list"),
                    limits,
                    Ok(()),
                )
                .unwrap()
            })
        })
        .collect();
    let submissions: Vec<_> = submitters
        .into_iter()
        .map(|thread| thread.join().unwrap())
        .collect();
    assert_eq!(submissions.iter().filter(|run| !run.duplicate).count(), 1);
    let accepted = &submissions[0].accepted;
    assert!(
        submissions
            .iter()
            .all(|run| run.accepted.run.get() == accepted.run.get() && run.receipt.watermark == 4)
    );
    let run: Value = serde_json::from_str(accepted.run.get()).unwrap();
    let id = run["id"].as_str().unwrap();
    assert_eq!(run["lastSeq"], "1");
    assert_eq!(store.run_events(id, "", 1).unwrap().items.len(), 1);
    replicated(&*store, 4).await.unwrap();
    rejection(
        batch::submit(
            &*store,
            &cancel,
            batch_input("client:1", "docker_images_list"),
            limits,
            Ok(()),
        )
        .unwrap_err(),
        "request-conflict",
    );
    rejection(
        batch::submit(
            &*store,
            &cancel,
            batch_input("client:2", "docker_images_list"),
            limits,
            Ok(()),
        )
        .unwrap_err(),
        "queue-full",
    );
    rejection(
        batch::submit(
            &*store,
            &cancel,
            batch_input("client:3", "docker_container_remove"),
            limits,
            Ok(()),
        )
        .unwrap_err(),
        "tool-denied",
    );
    assert!(store.accepted_request("client:2").unwrap().is_none());
    drop(store);
    let store = SqliteStore::open(&fixture.path()).unwrap();
    let retry = batch::submit(
        &store,
        &cancel,
        batch_input("client:1", "docker_containers_list"),
        limits,
        Err(BatchRejection {
            status: 503,
            code: "worker-unavailable",
            message: "任务 Worker 尚未就绪",
        }),
    )
    .unwrap();
    assert!(retry.duplicate);
    assert_eq!(retry.accepted.run.get(), accepted.run.get());
}

#[test]
fn batch_event_failure_rolls_back_task_run_and_outbox() {
    let fixture = Fixture::new();
    let store = SqliteStore::open(&fixture.path()).unwrap();
    let db = Connection::open(fixture.path()).unwrap();
    db.execute_batch("CREATE TRIGGER test_reject_initial_event BEFORE INSERT ON run_events BEGIN SELECT RAISE(ABORT,'injected'); END;").unwrap();
    let outcome = batch::submit(
        &store,
        &CancellationToken::new(),
        batch_input("client:1", "docker_images_list"),
        BatchLimits::default(),
        Ok(()),
    );
    assert!(matches!(outcome, Err(UpdateError::NotCommitted(_))));
    assert!(store.accepted_request("client:1").unwrap().is_none());
    assert_eq!(store.committed_watermark().unwrap(), 0);
    assert_eq!(
        db.query_row("SELECT COUNT(*) FROM tasks", [], |row| row.get::<_, i64>(0))
            .unwrap(),
        0
    );
    assert!(store.write_faulted());
}

struct TestBatchTools<F>(F);
impl<F> BatchTools for TestBatchTools<F>
where
    F: Fn(ToolIntent, CancellationToken) -> ToolFuture + Send + Sync,
{
    fn available(&self) -> bool {
        true
    }
    fn execute(&self, intent: ToolIntent, cancel: CancellationToken) -> ToolFuture {
        (self.0)(intent, cancel)
    }
}

async fn batch_worker(cancel: &CancellationToken) -> Worker {
    let binary = std::env::var_os("ELYSIAN_TEST_CANDIDATE")
        .unwrap_or_else(|| env!("CARGO_BIN_EXE_elysian-candidate").into());
    Worker::spawn(
        cancel,
        WorkerOptions {
            path: binary.into(),
            args: vec!["__agent-worker".into()],
            handshake_timeout: Duration::from_secs(5),
        },
    )
    .await
    .unwrap()
}

fn run_document(store: &SqliteStore, id: &str) -> Value {
    serde_json::from_str(store.run(id).unwrap().unwrap().get()).unwrap()
}

fn submit_batch(store: &SqliteStore, request: &str, limits: BatchLimits) -> String {
    let mut payload = batch_input(request, "docker_images_list");
    payload.steps.push(BatchStep {
        tool: "docker_self_container".into(),
        args: None,
    });
    let accepted =
        batch::submit(store, &CancellationToken::new(), payload, limits, Ok(())).unwrap();
    serde_json::from_str::<Value>(accepted.accepted.run.get()).unwrap()["id"]
        .as_str()
        .unwrap()
        .into()
}

fn batch_replica(path: &Path, id: &str) -> std::path::PathBuf {
    let hash = Sha256::digest(id.as_bytes());
    path.with_file_name("agent-records")
        .join("batch-runs")
        .join(format!("{hash:x}.jsonl"))
}

#[tokio::test]
async fn batch_runtime_persists_intent_before_each_real_worker_call() {
    let fixture = Fixture::new();
    let path = fixture.path();
    let store = Arc::new(SqliteStore::open(&path).unwrap());
    let observed = Arc::new(std::sync::Mutex::new(Vec::new()));
    let order = observed.clone();
    let tools = Arc::new(TestBatchTools(move |intent: ToolIntent, _| -> ToolFuture {
        let order = order.clone();
        let path = path.clone();
        Box::pin(async move {
            let file = fs::read_to_string(batch_replica(&path, &intent.run_id)).unwrap();
            assert!(file.lines().any(|line| {
                let line: Value = serde_json::from_str(line).unwrap();
                line["type"] == "calls"
                    && line["key"] == intent.call_id
                    && line["document"]["status"] == "running"
            }));
            order.lock().unwrap().push(intent.tool);
            Ok(RawValue::from_string("[ {\"n\":9007199254740993,\"zero\":-0} ]".into()).unwrap())
        })
    }));
    let runtime = BatchRuntime::open(store.clone(), tools).unwrap();
    let id = submit_batch(&store, "batch:execute", BatchLimits::default());
    let cancel = CancellationToken::new();
    let mut worker = batch_worker(&cancel).await;
    assert_eq!(
        runtime.run_next(&mut worker, &cancel).await.unwrap(),
        Some(id.clone())
    );
    assert_eq!(runtime.run_next(&mut worker, &cancel).await.unwrap(), None);
    assert_eq!(
        *observed.lock().unwrap(),
        ["docker_images_list", "docker_self_container"]
    );
    let run = run_document(&store, &id);
    assert_eq!(run["status"], "succeeded");
    assert_eq!(run["lastSeq"], "7");
    assert_eq!(run["usage"]["calls"], 2);
    let calls = store.run_calls(&id, "", 0).unwrap();
    assert!(calls.items.iter().all(|raw| {
        raw.get()
            .contains(r#""result":[{"n":9007199254740993,"zero":-0}]"#)
    }));
    replicated(&*store, store.committed_watermark().unwrap())
        .await
        .unwrap();
    worker.close().await;
}

#[tokio::test]
async fn batch_runtime_keeps_received_result_when_cancelled_and_stops_remaining_steps() {
    let fixture = Fixture::new();
    let store = Arc::new(SqliteStore::open(&fixture.path()).unwrap());
    let entered = Arc::new(Notify::new());
    let notify = entered.clone();
    let tools = Arc::new(TestBatchTools(
        move |_: ToolIntent, token: CancellationToken| -> ToolFuture {
            let notify = notify.clone();
            Box::pin(async move {
                notify.notify_one();
                token.cancelled().await;
                Ok(RawValue::from_string(r#"{"alreadyCompleted":true}"#.into()).unwrap())
            })
        },
    ));
    let runtime = BatchRuntime::open(store.clone(), tools).unwrap();
    let id = submit_batch(&store, "batch:cancel", BatchLimits::default());
    let cancel = CancellationToken::new();
    let mut worker = batch_worker(&cancel).await;
    let wait = async {
        entered.notified().await;
        runtime.cancel(&id, &cancel).unwrap();
    };
    let (executed, ()) = tokio::time::timeout(Duration::from_secs(10), async {
        tokio::join!(runtime.run_next(&mut worker, &cancel), wait)
    })
    .await
    .unwrap();
    assert_eq!(executed.unwrap(), Some(id.clone()));
    let facts = run_document(&store, &id);
    assert_eq!(facts["status"], "cancelled");
    assert!(!facts["cancelRequestedAt"].as_str().unwrap().is_empty());
    let calls = store.run_calls(&id, "", 0).unwrap();
    assert_eq!(calls.items.len(), 1);
    let call: Value = serde_json::from_str(calls.items[0].get()).unwrap();
    assert_eq!(call["status"], "succeeded");
    assert_eq!(call["result"]["alreadyCompleted"], true);
    worker.close().await;
}

#[tokio::test]
async fn batch_runtime_recovers_abandoned_calls_without_restarting_them() {
    let fixture = Fixture::new();
    let store = Arc::new(SqliteStore::open(&fixture.path()).unwrap());
    let id = submit_batch(&store, "batch:crashed", BatchLimits::default());
    let db = Connection::open(fixture.path()).unwrap();
    db.execute("UPDATE runs SET state='running',document=json_set(document,'$.status','running','$.usage.calls',1) WHERE id=?",[&id]).unwrap();
    let call = serde_json::json!({"id":"old-call","runId":id,"tool":"docker_images_list","status":"running","startedAt":"2026-11-30T00:00:00Z","stepIndex":0,"args":{},"truncated":false});
    db.execute(
        "INSERT INTO calls VALUES('old-call',?,0,'running',?)",
        rusqlite::params![id, call.to_string()],
    )
    .unwrap();
    drop(db);
    let runtime = BatchRuntime::open(
        store.clone(),
        Arc::new(TestBatchTools(|_, _| -> ToolFuture {
            panic!("中断批处理不得重新派发");
        })),
    )
    .unwrap();
    let run = run_document(&store, &id);
    assert_eq!(run["status"], "interrupted");
    assert_eq!(run["endReason"], "panel-restarted");
    let calls = store.run_calls(&id, "", 0).unwrap();
    let call: Value = serde_json::from_str(calls.items[0].get()).unwrap();
    assert_eq!(call["status"], "interrupted");
    assert_eq!(call["error"]["code"], "outcome-unknown");
    let cancel = CancellationToken::new();
    let mut worker = batch_worker(&cancel).await;
    assert_eq!(runtime.run_next(&mut worker, &cancel).await.unwrap(), None);
    worker.close().await;
}

#[tokio::test]
async fn batch_runtime_never_dispatches_when_replica_diverges() {
    let fixture = Fixture::new();
    let store = SqliteStore::open(&fixture.path()).unwrap();
    let id = submit_batch(&store, "batch:no-replica", BatchLimits::default());
    replicated(&store, store.committed_watermark().unwrap())
        .await
        .unwrap();
    drop(store);
    let replica = batch_replica(&fixture.path(), &id);
    fs::write(
        &replica,
        b"foreign
",
    )
    .unwrap();
    let store = Arc::new(SqliteStore::open(&fixture.path()).unwrap());
    let entered = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let observed = entered.clone();
    let runtime = BatchRuntime::open(
        store.clone(),
        Arc::new(TestBatchTools(move |_, _| -> ToolFuture {
            observed.store(true, std::sync::atomic::Ordering::Relaxed);
            Box::pin(async {
                Err(Failure {
                    code: "fixture".into(),
                    message: "unexpected dispatch".into(),
                    evidence: None,
                })
            })
        })),
    )
    .unwrap();
    let cancel = CancellationToken::new();
    let mut worker = batch_worker(&cancel).await;
    assert_eq!(
        runtime.run_next(&mut worker, &cancel).await.unwrap(),
        Some(id.clone())
    );
    assert!(!entered.load(std::sync::atomic::Ordering::Relaxed));
    assert_eq!(
        run_document(&store, &id)["endReason"],
        "record-storage-unavailable"
    );
    assert_eq!(
        fs::read(replica).unwrap(),
        b"foreign
"
    );
    worker.close().await;
}

#[tokio::test]
async fn batch_runtime_does_not_dispatch_another_run_when_a_tool_never_acknowledges_cancellation() {
    let fixture = Fixture::new();
    let store = Arc::new(SqliteStore::open(&fixture.path()).unwrap());
    let started = Arc::new(Notify::new());
    let finished = Arc::new(Notify::new());
    let enter = started.clone();
    let release = finished.clone();
    let tools = Arc::new(TestBatchTools(move |_, _| -> ToolFuture {
        let enter = enter.clone();
        let release = release.clone();
        Box::pin(async move {
            enter.notify_one();
            release.notified().await;
            Ok(RawValue::from_string("true".into()).unwrap())
        })
    }));
    let runtime = BatchRuntime::open(store.clone(), tools).unwrap();
    let limits = BatchLimits {
        cancel_grace_seconds: 0,
        ..Default::default()
    };
    let id = submit_batch(&store, "batch:unresponsive", limits);
    let queued = submit_batch(&store, "batch:queued", limits);
    let cancel = CancellationToken::new();
    let mut worker = batch_worker(&cancel).await;
    let request_cancel = async {
        started.notified().await;
        runtime.cancel(&id, &cancel).unwrap();
    };
    let (result, ()) = tokio::time::timeout(Duration::from_secs(8), async {
        tokio::join!(runtime.run_next(&mut worker, &cancel), request_cancel)
    })
    .await
    .unwrap();
    assert_eq!(result.unwrap(), Some(id.clone()));
    let facts = run_document(&store, &id);
    assert_eq!(facts["status"], "interrupted");
    assert_eq!(facts["endReason"], "tool-unresponsive");
    let calls = store.run_calls(&id, "", 0).unwrap();
    let call: Value = serde_json::from_str(calls.items[0].get()).unwrap();
    assert_eq!(call["status"], "interrupted");
    rejection(
        runtime.run_next(&mut worker, &cancel).await.unwrap_err(),
        "runtime-unavailable",
    );
    assert_eq!(run_document(&store, &queued)["status"], "queued");
    finished.notify_one();
    worker.close().await;
}

#[tokio::test]
#[ignore = "requires the frozen Go Harness fixture"]
async fn frozen_go_store_interop() {
    let path = std::env::var_os("ELYSIAN_TEST_HARNESS_GO_FILE").unwrap();
    let path = Path::new(&path);
    if std::env::var_os("ELYSIAN_TEST_HARNESS_GO_LOCKED").is_some() {
        assert!(
            matches!(SqliteStore::open(path), Err(err) if err.kind() == io::ErrorKind::WouldBlock)
        );
        return;
    }
    if std::env::var_os("ELYSIAN_TEST_HARNESS_REJECT_MIGRATION").is_some() {
        assert!(SqliteStore::open(path).is_err());
        return;
    }
    if std::env::var_os("ELYSIAN_TEST_HARNESS_BATCH_WORKER").is_some() {
        let store = Arc::new(SqliteStore::open(path).unwrap());
        let runtime = BatchRuntime::open(
            store.clone(),
            Arc::new(TestBatchTools(|_: ToolIntent, _| -> ToolFuture {
                Box::pin(async {
                    Ok(
                        RawValue::from_string(r#"{"count":9007199254740993,"zero":-0}"#.into())
                            .unwrap(),
                    )
                })
            })),
        )
        .unwrap();
        let cancel = CancellationToken::new();
        let mut worker = batch_worker(&cancel).await;
        assert_eq!(
            runtime
                .run_next(&mut worker, &cancel)
                .await
                .unwrap()
                .as_deref(),
            Some("go-batch-run")
        );
        assert_eq!(runtime.run_next(&mut worker, &cancel).await.unwrap(), None);
        replicated(&*store, store.committed_watermark().unwrap())
            .await
            .unwrap();
        worker.close().await;
        return;
    }
    let store = SqliteStore::open(path).unwrap();
    let cancel = CancellationToken::new();
    if std::env::var_os("ELYSIAN_TEST_HARNESS_BATCH").is_some() {
        let limits = BatchLimits::default();
        let result = batch::submit(
            &store,
            &cancel,
            batch_input("go:batch", "docker_self_container"),
            limits,
            Ok(()),
        )
        .unwrap();
        assert!(result.duplicate);
        let result = batch::submit(
            &store,
            &cancel,
            batch_input("rust:batch", "docker_images_list"),
            limits,
            Ok(()),
        )
        .unwrap();
        assert!(!result.duplicate);
        replicated(&store, result.receipt.watermark).await.unwrap();
        return;
    }
    if let Some(id) = std::env::var_os("ELYSIAN_TEST_HARNESS_HISTORY") {
        let id = id.to_str().unwrap();
        let fixture: Value =
            serde_json::from_slice(&fs::read(path.with_file_name("history.json")).unwrap())
                .unwrap();
        assert_eq!(
            store.run(id).unwrap().unwrap().get(),
            fixture["run"].as_str().unwrap()
        );
        let calls = store.run_calls(id, "", 0).unwrap();
        assert_eq!(
            calls
                .items
                .iter()
                .map(|item| item.get())
                .collect::<Vec<_>>(),
            fixture["calls"]
                .as_array()
                .unwrap()
                .iter()
                .map(|item| item.as_str().unwrap())
                .collect::<Vec<_>>()
        );
        let mut cursor = String::new();
        let mut events = Vec::new();
        loop {
            let page = store.run_events(id, &cursor, 1).unwrap();
            cursor = page.next_cursor.unwrap();
            events.extend(page.items);
            if !page.has_more {
                break;
            }
        }
        assert_eq!(
            events.iter().map(|item| item.get()).collect::<Vec<_>>(),
            fixture["events"]
                .as_array()
                .unwrap()
                .iter()
                .map(|item| item.as_str().unwrap())
                .collect::<Vec<_>>()
        );
        return;
    }
    if std::env::var_os("ELYSIAN_TEST_HARNESS_RECOVER_ONLY").is_some() {
        replicated(&store, store.committed_watermark().unwrap())
            .await
            .unwrap();
        return;
    }
    if std::env::var_os("ELYSIAN_TEST_HARNESS_RUST_FRESH").is_some() {
        let receipt = store
            .update(&cancel, &mut |tx| {
                tx.save_session(&session("rust-fresh", "Rust 首写"))
            })
            .unwrap();
        replicated(&store, receipt.watermark).await.unwrap();
        return;
    }

    let before = store.committed_watermark().unwrap();
    let receipt = store
        .update(&cancel, &mut |tx| {
            let mut prior = tx.session("go-session")?.unwrap();
            assert_eq!(prior.title, "Go 原会话");
            assert_eq!(prior.active_run_id, "pending-run");
            assert_eq!(prior.active_workflow_id, "pending-workflow");
            prior.title = "Rust 接续 <&>\u{2028}".into();
            tx.save_session(&prior)?;
            tx.save_session(&session("rust-session", "Rust 新会话"))
        })
        .unwrap();
    assert_eq!(receipt.watermark, before + 2);
    if std::env::var_os("ELYSIAN_TEST_HARNESS_EXIT_AFTER_COMMIT").is_some() {
        assert!(matches!(
            replicated(&store, receipt.watermark).await,
            Err(ReplicaError::Unavailable(_))
        ));
        // Skip the final checkpoint while the replica is unavailable.
        std::process::exit(0);
    }
    replicated(&store, receipt.watermark).await.unwrap();
}

#[tokio::test]
async fn batch_pool_joins_inflight_workers_before_releasing_the_store() {
    use elysian_panel::harness::batch::pool::{BatchPool, DispatchGate, DispatchPermit};
    let fixture = Fixture::new();
    let store = Arc::new(SqliteStore::open(&fixture.path()).unwrap());
    let entered = Arc::new(tokio::sync::Semaphore::new(0));
    let started = entered.clone();
    let tools = Arc::new(TestBatchTools(
        move |_, token: CancellationToken| -> ToolFuture {
            let started = started.clone();
            Box::pin(async move {
                started.add_permits(1);
                token.cancelled().await;
                Ok(RawValue::from_string(r#"{"finished":true}"#.into()).unwrap())
            })
        },
    ));
    let binary = std::env::var_os("ELYSIAN_TEST_CANDIDATE")
        .unwrap_or_else(|| env!("CARGO_BIN_EXE_elysian-candidate").into());
    let gate: DispatchGate = Arc::new(|| Box::pin(async { Ok(Box::new(()) as DispatchPermit) }));
    let pool = BatchPool::open(
        store.clone(),
        tools,
        WorkerOptions {
            path: binary.into(),
            args: vec!["__agent-worker".into()],
            handshake_timeout: Duration::from_secs(5),
        },
        BatchLimits::default(),
        gate,
    )
    .unwrap();
    let service = pool.service();
    let mut ids = Vec::new();
    for name in ["parallel:one", "parallel:two"] {
        let submission = service
            .submit(batch_input(name, "docker_images_list"))
            .unwrap();
        let document: Value = serde_json::from_str(submission.accepted.run.get()).unwrap();
        ids.push(document["id"].as_str().unwrap().to_owned());
    }
    tokio::time::timeout(Duration::from_secs(6), entered.acquire_many(2))
        .await
        .unwrap()
        .unwrap()
        .forget();
    tokio::time::timeout(Duration::from_secs(8), pool.close())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(service.worker(), "stopped");
    drop(service);
    drop(store);
    let store = SqliteStore::open(&fixture.path()).unwrap();
    for id in ids {
        let run = run_document(&store, &id);
        assert_eq!(run["status"], "interrupted");
        assert_eq!(run["endReason"], "panel-stopped");
        let result = store.run_calls(&id, "", 0).unwrap();
        assert_eq!(result.items.len(), 1);
        let call: Value = serde_json::from_str(result.items[0].get()).unwrap();
        assert_eq!(call["result"]["finished"], true);
    }
}

#[tokio::test]
async fn expired_batch_cleanup_keeps_held_resources_and_replica_evidence() {
    let fixture = Fixture::new();
    let store = SqliteStore::open(&fixture.path()).unwrap();
    let expired = submit_batch(&store, "batch:expired", BatchLimits::default());
    let protected = submit_batch(&store, "batch:protected", BatchLimits::default());
    let path = &fixture.path();
    let db = Connection::open(path).unwrap();
    db.execute(
        "UPDATE runs SET state='interrupted',ended_at='2025-01-01T00:00:00Z',
        document=json_set(document,'$.status','interrupted','$.endedAt','2025-01-01T00:00:00Z')",
        [],
    )
    .unwrap();
    db.execute(
        "INSERT INTO resource_leases(id,run_id,operation_id,state,document)
        VALUES('held-lease',?,'fixture','unknown','{}')",
        [&protected],
    )
    .unwrap();
    drop(db);
    replicated(&store, store.committed_watermark().unwrap())
        .await
        .unwrap();
    let expired_file = batch_replica(path, &expired);
    let protected_file = batch_replica(path, &protected);
    assert!(expired_file.is_file());
    let protected_bytes = fs::read(&protected_file).unwrap();
    store
        .update(&CancellationToken::new(), &mut |tx| {
            tx.prune_batches("2025-02-01T00:00:00Z")
        })
        .unwrap();
    assert!(store.run(&expired).unwrap().is_none());
    assert!(store.run(&protected).unwrap().is_some());
    tokio::time::timeout(Duration::from_secs(5), async {
        while expired_file.exists() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(fs::read(protected_file).unwrap(), protected_bytes);
}

#[tokio::test]
async fn batch_pool_retries_worker_start_without_claiming_the_run_early() {
    use elysian_panel::harness::batch::pool::{BatchPool, DispatchGate, DispatchPermit};
    use std::os::unix::fs::symlink;
    let fixture = Fixture::new();
    let store = Arc::new(SqliteStore::open(&fixture.path()).unwrap());
    let id = submit_batch(&store, "batch:retry-spawn", BatchLimits::default());
    let binary = std::env::var_os("ELYSIAN_TEST_CANDIDATE")
        .unwrap_or_else(|| env!("CARGO_BIN_EXE_elysian-candidate").into());
    let worker = fixture.0.join("worker");
    let tools = Arc::new(TestBatchTools(|_, _| -> ToolFuture {
        Box::pin(async { Ok(RawValue::from_string("[]".into()).unwrap()) })
    }));
    let gate: DispatchGate = Arc::new(|| Box::pin(async { Ok(Box::new(()) as DispatchPermit) }));
    let pool = BatchPool::open(
        store.clone(),
        tools,
        WorkerOptions {
            path: worker.clone(),
            args: vec!["__agent-worker".into()],
            handshake_timeout: Duration::from_secs(5),
        },
        BatchLimits {
            concurrency: 1,
            ..Default::default()
        },
        gate,
    )
    .unwrap();
    let service = pool.service();
    tokio::time::timeout(Duration::from_secs(4), async {
        while service.worker() != "unavailable" {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(run_document(&store, &id)["status"], "queued");
    assert_eq!(store.run_events(&id, "", 0).unwrap().items.len(), 1);
    symlink(binary, &worker).unwrap();
    tokio::time::timeout(Duration::from_secs(8), async {
        loop {
            let state = run_document(&store, &id);
            if state["status"] == "succeeded" {
                break;
            }
            assert!(
                matches!(state["status"].as_str(), Some("queued" | "running")),
                "{state}"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(store.run_calls(&id, "", 0).unwrap().items.len(), 2);
    pool.close().await.unwrap();
}
