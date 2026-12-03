use super::{super::route, *};
use crate::{
    harness::{
        batch::{
            pool::{BatchPool, DispatchPermit},
            runtime::{BatchTools, ToolFuture, ToolIntent},
        },
        reconciliation::{
            DomainFuture, Intent, Reference, TaskObservation, TaskOutcome, TaskProgress,
        },
        sessionstore::{
            ReadView, SessionStore,
            sqlite::{
                SqliteStore, seed_accepted_workflow, seed_database_recovery, seed_waiting_receipt,
            },
        },
    },
    http::{Entry, Ingress},
    task_records::id_for_request,
};
use axum::{
    body::{Body, to_bytes},
    http::header,
};
use elysian_agent_worker::process::Options;
use rusqlite::Connection;
use serde_json::{Value, json, value::RawValue};
use std::{
    fs, io,
    path::PathBuf,
    sync::atomic::{AtomicBool, AtomicU32, Ordering},
    time::Duration,
};
use tokio_util::sync::CancellationToken;

struct NoBatch;
impl BatchTools for NoBatch {
    fn available(&self) -> bool {
        false
    }

    fn execute(&self, _: ToolIntent, _: CancellationToken) -> ToolFuture {
        panic!("recovery must not dispatch tools")
    }
}

#[derive(Default)]
struct Domain {
    available: AtomicBool,
    seals: AtomicU32,
    reviews: AtomicU32,
    task_finished: AtomicBool,
    completed_receipt: Option<&'static str>,
}

impl DomainTasks for Domain {
    fn inspect(&self, reference: &Reference) -> io::Result<Option<TaskObservation>> {
        if reference.id.is_empty() {
            return Ok(None);
        }
        let finished = self.task_finished.load(Ordering::SeqCst);
        Ok(Some(TaskObservation {
            reference: reference.clone(),
            outcome: if finished {
                TaskOutcome::Succeeded
            } else {
                TaskOutcome::Running
            },
            receipt: finished.then(|| {
                RawValue::from_string(
                    self.completed_receipt
                        .unwrap_or(r#"{"state":"succeeded","result":{"database":"cache"}}"#)
                        .into(),
                )
                .unwrap()
            }),
            progress: (!finished).then(|| TaskProgress {
                state: "running",
                message: "正在部署数据库".into(),
                updated_at: "2026-12-01T00:00:00Z".into(),
                ..Default::default()
            }),
        }))
    }

    fn cancel<'a>(&'a self, _: &'a Reference) -> DomainFuture<'a, ()> {
        panic!("unexpected domain cancellation")
    }

    fn seal<'a>(
        &'a self,
        _: &'a str,
        reference: &'a Reference,
        args: &'a RawValue,
        _: &'a CancellationToken,
    ) -> DomainFuture<'a, Reference> {
        Box::pin(async move {
            let input = serde_json::from_str::<Value>(args.get())?;
            assert!(reference.id.is_empty());
            assert_eq!(input["requestId"], reference.request_id);
            self.seals.fetch_add(1, Ordering::SeqCst);
            let mut bound = reference.clone();
            bound.id = id_for_request(&reference.domain, &reference.request_id);
            Ok(bound)
        })
    }

    fn reconcile(
        self: Arc<Self>,
        intent: Intent,
        args: Box<RawValue>,
    ) -> DomainFuture<'static, ()> {
        Box::pin(async move {
            self.reviews.fetch_add(1, Ordering::SeqCst);
            assert_eq!(
                intent.task.id,
                id_for_request(&intent.task.domain, &intent.task.request_id)
            );
            assert_eq!(
                serde_json::from_str::<Value>(args.get())?["requestId"],
                intent.task.request_id
            );
            if self.available.load(Ordering::SeqCst) {
                Ok(())
            } else {
                Err(io::Error::other("回读暂不可用"))
            }
        })
    }
}

#[tokio::test]
async fn pool_observes_a_persisted_database_task_and_releases_its_barrier() {
    let scratch = Scratch(std::env::temp_dir().join(format!(
        "agent-settle-{}",
        crate::random_id::uuid_v4().unwrap()
    )));
    fs::create_dir(&scratch.0).unwrap();
    let path = scratch.0.join("harness.sqlite");
    drop(SqliteStore::open(&path).unwrap());
    seed_waiting_receipt(&Connection::open(&path).unwrap());
    let store = Arc::new(SqliteStore::open(&path).unwrap());
    let mut pool = BatchPool::open(
        store.clone(),
        Arc::new(NoBatch),
        Options {
            path: scratch.0.join("unused-worker"),
            args: Vec::new(),
            handshake_timeout: Duration::from_secs(1),
        },
        Default::default(),
        Arc::new(|| Box::pin(async { Ok(Box::new(()) as DispatchPermit) })),
    )
    .unwrap();
    let domain = Arc::new(Domain::default());
    pool.watch_task_reconciliations(domain.clone());
    let timeline = || async {
        super::super::stream::snapshot(pool.service(), Default::default(), "run".into())
            .await
            .unwrap_or_else(|error| panic!("读取时间线失败 {}", error.code))
            .timeline
    };
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let current = timeline().await;
            if current["entries"][1]["progress"]["state"] == "running" {
                assert_eq!(
                    current["entries"][1]["progress"]["message"],
                    "正在部署数据库"
                );
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    let barrier =
        || serde_json::from_str::<Value>(store.execution_barriers("").unwrap()[0].get()).unwrap();
    assert_eq!(barrier()["status"], "dispatched");
    domain.task_finished.store(true, Ordering::SeqCst);
    tokio::time::timeout(Duration::from_secs(5), async {
        while barrier()["status"] != "confirmed" {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    let call: Value =
        serde_json::from_str(store.run_calls("run", "", 10).unwrap().items[0].get()).unwrap();
    assert_eq!(call["result"]["result"]["database"], "cache");
    assert_eq!(call["status"], "succeeded");
    assert!(timeline().await["entries"][1]["progress"].is_null());
    pool.close().await.unwrap();
}

#[tokio::test]
async fn pool_settles_a_workflow_operation_after_reopening_the_store() {
    let scratch = Scratch(
        nix::unistd::mkdtemp(&std::env::temp_dir().join("ely-flow-task.XXXXXXXX")).unwrap(),
    );
    let path = scratch.0.join("harness.sqlite");
    let store = SqliteStore::open(&path).unwrap();
    let db = Connection::open(&path).unwrap();
    db.busy_timeout(Duration::from_secs(5)).unwrap();
    let tx = db.unchecked_transaction().unwrap();
    seed_waiting_receipt(&tx);
    seed_accepted_workflow(&tx, "workflow/v2", "operation", true);
    tx.commit().unwrap();
    drop(store);
    let store = Arc::new(SqliteStore::open(&path).unwrap());
    let cancel = CancellationToken::new();
    store
        .update(&cancel, &mut |tx| {
            tx.recover_at_start("2026-12-01T00:00:00Z", false)
        })
        .unwrap();
    let mut pool = BatchPool::open(
        store.clone(),
        Arc::new(NoBatch),
        Options {
            path: scratch.0.join("unused-worker"),
            args: Vec::new(),
            handshake_timeout: Duration::from_secs(1),
        },
        Default::default(),
        Arc::new(|| Box::pin(async { Ok(Box::new(()) as DispatchPermit) })),
    )
    .unwrap();
    let receipt = r#"{"exact":9007199254740993}"#;
    let domain = Arc::new(Domain {
        completed_receipt: Some(receipt),
        ..Domain::default()
    });
    domain.task_finished.store(true, Ordering::SeqCst);
    pool.watch_task_reconciliations(domain);
    let output =
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let output: Option<String> = db.query_row(
                "SELECT document->>'$.outputJson' FROM workflow_instances WHERE id='workflow'",
                [], |row| row.get(0),
            ).unwrap();
                if let Some(output) = output {
                    break output;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
    assert_eq!(output, receipt);
    let watermark = store.committed_watermark().unwrap();
    store.await_replicated(watermark, &cancel).await.unwrap();
    let name = format!("{}.jsonl", crate::tools::digest(b"session"));
    let replica = fs::read_to_string(scratch.0.join("agent-records/sessions").join(name)).unwrap();
    assert!(replica.contains("9007199254740993") && replica.contains("workflow_attempts"));
    assert!(
        store
            .monitored_tasks("2026-12-01T00:00:00Z")
            .unwrap()
            .is_empty()
    );
    pool.close().await.unwrap();
}

struct Scratch(PathBuf);
impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[tokio::test]
async fn existing_agent_routes_bind_the_request_and_retry_the_same_admin_decision() {
    let scratch = Scratch(std::env::temp_dir().join(format!(
        "agent-recovery-{}",
        crate::random_id::uuid_v4().unwrap()
    )));
    fs::create_dir(&scratch.0).unwrap();
    let path = scratch.0.join("harness.sqlite");
    drop(SqliteStore::open(&path).unwrap());
    let reference = seed_database_recovery(&Connection::open(&path).unwrap(), false);
    let store = Arc::new(SqliteStore::open(&path).unwrap());
    let pool = BatchPool::open(
        store.clone(),
        Arc::new(NoBatch),
        Options {
            path: scratch.0.join("unused-worker"),
            args: Vec::new(),
            handshake_timeout: Duration::from_secs(1),
        },
        Default::default(),
        Arc::new(|| Box::pin(async { Ok(Box::new(()) as DispatchPermit) })),
    )
    .unwrap();
    let domain = Arc::new(Domain::default());
    let agent = Agent {
        batch: Some(pool.service()),
        recovery: Some(domain.clone()),
        ..Agent::default()
    };
    let post = |path: &'static str, body: Value| {
        let request = axum::http::Request::builder()
            .method("POST")
            .header(header::HOST, "127.0.0.1:48100")
            .header(header::ORIGIN, "http://127.0.0.1:48100")
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(body.to_string()))
            .unwrap();
        route(
            agent.clone(),
            request,
            path,
            Ingress {
                entry: Entry::Public,
                frontend_port: 48100,
            },
            None,
        )
    };
    let read_body = |response: Response| async move {
        let bytes = to_bytes(response.into_body(), 65536).await.unwrap();
        serde_json::from_slice::<Value>(&bytes).unwrap()
    };
    let reconcile = "/execution-barriers/barrier/reconcile";
    let evidence = json!({"decision":"confirmed-stopped","evidence":"回读确认原任务已经退出"});
    assert_eq!(
        read_body(post(reconcile, evidence.clone()).await).await["code"],
        "task-identity-unresolved"
    );
    let verified = post("/runs/run/verify", Value::Null).await;
    assert_eq!(verified.status(), StatusCode::OK);
    assert_eq!(domain.seals.load(Ordering::SeqCst), 1);
    let operations = store.run_operations("run").unwrap();
    assert_eq!(
        serde_json::from_str::<Value>(operations[0].get()).unwrap()["task"]["id"],
        id_for_request(&reference.domain, &reference.request_id)
    );

    let pending = post(reconcile, evidence.clone()).await;
    assert_eq!(pending.status(), StatusCode::CONFLICT);
    assert_eq!(
        read_body(pending).await["code"],
        "task-reconciliation-pending"
    );
    assert_eq!(
        serde_json::from_str::<Value>(store.execution_barriers("").unwrap()[0].get()).unwrap()["status"],
        "unknown"
    );
    domain.available.store(true, Ordering::SeqCst);
    let complete = post(reconcile, evidence.clone()).await;
    assert_eq!(complete.status(), StatusCode::OK);
    assert_eq!(read_body(complete).await["status"], "reconciled");
    assert_eq!(post(reconcile, evidence).await.status(), StatusCode::OK);
    assert_eq!(domain.reviews.load(Ordering::SeqCst), 2);
    pool.close().await.unwrap();
}
