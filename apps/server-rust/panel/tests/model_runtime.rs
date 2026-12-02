use axum::{
    Json, Router,
    body::Body,
    extract::Request as HttpRequest,
    http::{StatusCode, header},
    response::{IntoResponse, Response as HttpResponse},
};
use elysian_agent_worker::process::{AgentFailure, AgentOperation, AgentReply, Options, Worker};
use elysian_panel::harness::{
    batch::pool::{DispatchGate, DispatchPermit},
    model::{
        Capabilities, CompletionClient, Message, Profile, ProfileInput, Progress, Request, Store,
        Tool,
    },
    model_runtime::{Error, Invocation, ModelRuntime},
    sessionstore::{ReadView, SessionStore, sqlite::SqliteStore},
    state::{Session, batch::BatchRejection},
};
use futures_util::{StreamExt, stream};
use rusqlite::{Connection, params};
use serde_json::{Value, json, value::RawValue};
use std::{
    convert::Infallible,
    fs,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    time::Duration,
};
use tokio::{net::TcpListener, sync::Notify};
use tokio_util::sync::CancellationToken;

const RUN: &str = "model-fixture-run";
#[path = "model_runtime/admission.rs"]
mod admission;
#[path = "model_runtime/chat_worker.rs"]
mod chat_worker;
#[path = "model_runtime/dispatch.rs"]
mod dispatch;
#[path = "model_runtime/recovery.rs"]
mod recovery;
#[path = "model_runtime/tool_execution.rs"]
mod tool_execution;
const SESSION: &str = "model-fixture-session";
const AT: &str = "2026-11-30T12:34:56Z";
const ARGS: &str = r#"{"n":9007199254740993,"zero":-0}"#;

struct Fixture(PathBuf);
impl Fixture {
    fn new() -> Self {
        let mut nonce = [0; 8];
        getrandom::fill(&mut nonce).unwrap();
        let root =
            std::env::temp_dir().join(format!("ely-model-{:016x}", u64::from_ne_bytes(nonce)));
        fs::create_dir(&root).unwrap();
        Self(root)
    }

    fn database(&self) -> PathBuf {
        self.0.join("harness.sqlite")
    }

    fn replica(&self) -> PathBuf {
        self.0.join("agent-records/sessions").join(format!(
            "{}.jsonl",
            elysian_panel::tools::digest(SESSION.as_bytes())
        ))
    }

    fn seed(&self, url: &str, run_changes: Value) -> (Arc<SqliteStore>, Store) {
        self.seed_with_context(url, run_changes, 8192)
    }

    fn seed_with_context(
        &self,
        url: &str,
        run_changes: Value,
        context_tokens: i64,
    ) -> (Arc<SqliteStore>, Store) {
        let profiles = Store::open(&self.0.join("models.json")).unwrap();
        let mut input = profile_input(url, "frozen-key", true);
        input.context_tokens = context_tokens;
        let pinned = profiles.create_profile(input).unwrap();
        profiles
            .update_profile(&pinned.id, 1, profile_input(url, "new-key", false))
            .unwrap();
        let path = self.database();
        let store = Arc::new(SqliteStore::open(&path).unwrap());
        let session = Session {
            id: SESSION.into(),
            title: "迁移夹具".into(),
            model_profile_id: pinned.id.clone(),
            model_revision: 1,
            active_run_id: RUN.into(),
            created_at: AT.into(),
            last_activity_at: AT.into(),
            last_seq: "1".into(),
            ..Default::default()
        };
        store
            .update(&CancellationToken::new(), &mut |tx| {
                tx.save_session(&session)
            })
            .unwrap();
        let mut run = json!({"id":RUN,"sessionId":SESSION,"taskId":"chat-task","requestId":"chat-input",
            "status":"running","createdAt":AT,"startedAt":AT,"driverVersion":"v2","historySeq":"1","lastSeq":"0",
            "model":pinned,"selection":{"reasoningLevel":"high"},"snapshot":{"toolLoading":"on-demand/v2","unported":{"exact":"1.00e2"}},
            "budgetPolicy":"resource-budget/v2","recoveryPolicy":"evidence-recovery/v2",
            "limits":{"modelTimeoutSeconds":5,"modelResponseBytes":65536},"usage":{"calls":0,"resultBytes":0}});
        run.as_object_mut()
            .unwrap()
            .extend(run_changes.as_object().unwrap().clone());
        let task = json!({"id":"chat-task","requestId":"chat-input","sessionId":SESSION,"driverVersion":"v2","kind":"agent","createdAt":AT,"goal":"请求","steps":null});
        let db = Connection::open(path).unwrap();
        db.busy_timeout(Duration::from_secs(5)).unwrap();
        db.execute("INSERT INTO tasks(id,request_id,input,document,session_id) VALUES('chat-task','chat-input','{}',?,?)",
            params![task.to_string(), SESSION]).unwrap();
        let number = run["runNumber"].as_i64().unwrap_or_default();
        db.execute("INSERT INTO runs(id,task_id,state,created_at,document,session_id,request_id,run_number) VALUES(?,'chat-task','running',?,?,?,'chat-input',?)",
            params![RUN, AT, run.to_string(), SESSION, number]).unwrap();
        (store, profiles)
    }
}

fn profile_input(url: &str, credential: &str, active: bool) -> ProfileInput {
    ProfileInput {
        provider: "openai-compatible".into(),
        api_format: "chat-completions".into(),
        base_url: url.into(),
        model: "fixture".into(),
        active,
        context_tokens: 8192,
        output_tokens: 1024,
        credential: Some(credential.into()),
        capabilities: Capabilities {
            text: true,
            tools: true,
            source: "fixture".into(),
            reasoning_levels: vec!["high".into()],
            ..Default::default()
        },
    }
}

fn accept_worker_test_chat(fixture: &Fixture, url: &str) -> (Arc<SqliteStore>, Store, String) {
    use elysian_panel::harness::{
        chat::Admission,
        state::{batch::BatchLimits, chat::Target},
    };
    let profiles = Store::open(&fixture.0.join("models.json")).unwrap();
    let Profile { id, revision, .. } = profiles
        .create_profile(profile_input(url, "frozen-key", true))
        .unwrap();
    let store = Arc::new(SqliteStore::open(&fixture.database()).unwrap());
    let token = CancellationToken::new();
    store
        .update(&token, &mut |tx| {
            tx.save_session(&Session {
                id: SESSION.into(),
                title: "fixture".into(),
                model_profile_id: id.clone(),
                model_revision: revision,
                created_at: AT.into(),
                last_activity_at: AT.into(),
                last_seq: "0".into(),
                ..Default::default()
            })
        })
        .unwrap();
    let (accepted, duplicate) = Admission {store: &*store, profiles: &profiles, limits: BatchLimits::default()}
        .submit(Target::Session(SESSION),
            serde_json::from_value(json!({"requestId":"worker-run","content":"查阅清单","reasoningLevel":"high"})).unwrap(),
            &token,
            |_, _, _, _| Ok(RawValue::from_string(format!(
                r#"{{"digest":"worker-fixture","recoveryPolicy":"evidence-recovery/v2","environment":{{"sessionId":"{SESSION}"}},"toolLoading":"on-demand/v2","unported":{{"exact":"1.00e2"}}}}"#
            )).unwrap())
        ).unwrap();
    assert!(!duplicate);
    let run: Value = serde_json::from_str(accepted.run.get()).unwrap();
    let run_id = run["id"].as_str().unwrap().to_owned();
    profiles
        .update_profile(&id, revision, profile_input(url, "new-key", false))
        .unwrap();
    (store, profiles, run_id)
}
impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn allow() -> DispatchGate {
    Arc::new(|| Box::pin(async { Ok(Box::new(()) as DispatchPermit) }))
}

fn invoke() -> Invocation {
    Invocation {
        request: Request {
            max_tokens: 128,
            messages: vec![Message {
                role: "user".into(),
                content: "查阅清单".into(),
                ..Default::default()
            }],
            tools: vec![Tool {
                name: "lookup".into(),
                description: "read-only fixture".into(),
                parameters: RawValue::from_string(r#"{"type":"object"}"#.into()).unwrap(),
            }],
            ..Default::default()
        },
        estimated_tokens: 33,
        memory_revision: 2,
        context_refs: Some(vec![]),
        context_item_ids: vec!["fact".into()],
        ..Default::default()
    }
}

fn response(tool: bool) -> Value {
    let mut response = json!({"choices":[{"message":{"role":"assistant","content":"完成"},"finish_reason":"stop"}],
        "usage":{"prompt_tokens":14,"completion_tokens":9,"total_tokens":23,"prompt_cache_hit_tokens":2}});
    if tool {
        response["choices"][0]["message"]["tool_calls"] = json!([{"id":"model-call","type":"function","function":{"name":"lookup","arguments":ARGS}}]);
        response["choices"][0]["finish_reason"] = json!("tool_calls");
    }
    response
}

fn assert_replicated(path: &Path, watermark: i64) {
    let data = fs::read_to_string(path).unwrap();
    let last: Value = serde_json::from_str(data.lines().last().unwrap()).unwrap();
    assert_eq!(last["sequence"], watermark.to_string());
}

#[tokio::test]
async fn real_worker_receives_model_calls_only_after_the_sqlite_and_jsonl_receipts() {
    let fixture = Fixture::new();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let (store, profiles, run_id) = accept_worker_test_chat(
        &fixture,
        &format!("http://{}", listener.local_addr().unwrap()),
    );
    let turns = Arc::new(AtomicUsize::new(0));
    let server = Router::new().fallback({
        let store = store.clone();
        let turns = turns.clone();
        let replica = fixture.replica();
        let run_id = run_id.clone();
        move |req: HttpRequest| {
            let (store, turns, replica) = (store.clone(), turns.clone(), replica.clone());
            let run_id = run_id.clone();
            async move {
                let index = turns.fetch_add(1, Ordering::SeqCst);
                assert_eq!(req.headers()[header::AUTHORIZATION], "Bearer frozen-key");
                let body = axum::body::to_bytes(req.into_body(), 65536).await.unwrap();
                let wire: Value = serde_json::from_slice(&body).unwrap();
                assert_eq!(wire["reasoning_effort"], "high");
                let started = store
                    .model_requests(&run_id, &index.to_string(), 1)
                    .unwrap();
                let started: Value = serde_json::from_str(started.items[0].get()).unwrap();
                assert_eq!(started["status"], "running");
                assert!(started.get("response").is_none());
                assert_replicated(&replica, store.committed_watermark().unwrap());
                Json(response(index == 0))
            }
        }
    });
    let remote = tokio::spawn(async move { axum::serve(listener, server).await.unwrap() });
    let runtime = ModelRuntime::new(
        store.clone(),
        profiles,
        CompletionClient::default(),
        allow(),
    );
    let cancel = CancellationToken::new();
    let binary = std::env::var_os("ELYSIAN_TEST_CANDIDATE")
        .unwrap_or_else(|| env!("CARGO_BIN_EXE_elysian-candidate").into());
    let worker = Worker::spawn(
        &cancel,
        Options {
            path: binary.into(),
            args: vec!["__agent-worker".into()],
            handshake_timeout: Duration::from_secs(5),
        },
    )
    .await
    .unwrap();
    assert!(
        !runtime
            .claim_chat(&run_id, "changed", &cancel)
            .await
            .unwrap()
    );
    assert!(
        runtime
            .claim_chat(&run_id, "worker-fixture", &cancel)
            .await
            .unwrap()
    );
    assert!(
        !runtime
            .claim_chat(&run_id, "worker-fixture", &cancel)
            .await
            .unwrap()
    );
    let receipt_store = store.clone();
    let replica = fixture.replica();
    let tool_handled = Arc::new(AtomicBool::new(false));
    let handled = tool_handled.clone();
    let broker_run_id = run_id.clone();
    let broker_runtime = runtime.clone();
    worker
        .run_agent(&cancel, &run_id, 2, move |token, operation| {
            let (store, runtime, replica, handled) = (
                receipt_store.clone(),
                broker_runtime.clone(),
                replica.clone(),
                handled.clone(),
            );
            let id = broker_run_id.clone();
            async move {
                match operation {
                    AgentOperation::Model => {
                        let observation = runtime
                            .invoke(&id, invoke(), Progress::default(), &token)
                            .await
                            .map_err(|error| AgentFailure::Failed(error.to_string()))?;
                        Ok(AgentReply::Model(observation.worker_response().unwrap()))
                    }
                    AgentOperation::Tool {
                        response_id,
                        call_id,
                        index,
                        step,
                    } => {
                        assert_eq!(
                            (index, call_id.as_str(), step.tool.as_str()),
                            (0, "model-call", "lookup")
                        );
                        assert_eq!(step.args.unwrap().get(), ARGS);
                        let record = store.model_request(&id, &response_id).unwrap().unwrap();
                        assert_eq!(record.status, "succeeded");
                        assert_eq!(record.event_seq, "4");
                        assert_eq!(record.response.unwrap().tool_calls[0].arguments.get(), ARGS);
                        assert_replicated(&replica, store.committed_watermark().unwrap());
                        assert!(!handled.swap(true, Ordering::SeqCst));
                        Ok(AgentReply::Confirmed)
                    }
                    AgentOperation::Finalize { response_id } => {
                        let final_record = store.model_request(&id, &response_id).unwrap().unwrap();
                        assert_eq!(final_record.response.unwrap().content, "完成");
                        Ok(AgentReply::Confirmed)
                    }
                }
            }
        })
        .await
        .unwrap();
    assert_eq!(turns.load(Ordering::SeqCst), 2);
    assert!(tool_handled.load(Ordering::SeqCst));
    let run: Value = serde_json::from_str(store.run(&run_id).unwrap().unwrap().get()).unwrap();
    assert_eq!(run["lastSeq"], "6");
    assert_eq!(run["usage"]["modelRequests"], 2);
    assert_eq!(run["usage"]["tokens"], 46);
    assert_eq!(run["usage"]["actualTokens"], 46);
    assert_eq!(run["usage"]["cachedTokens"], 4);
    assert_eq!(run["snapshot"]["unported"]["exact"], "1.00e2");
    let events = store.run_events(&run_id, "0", 8).unwrap();
    assert_eq!(events.items.len(), 6);
    assert!(events.items[0].get().contains("run/queued"));
    assert!(events.items[1].get().contains("run/started"));
    assert!(events.items[2].get().contains("model/started"));
    assert!(events.items[5].get().contains("model/finished"));
    let results = store.model_requests(&run_id, "1", 1).unwrap();
    let final_result: Value = serde_json::from_str(results.items[0].get()).unwrap();
    let response_id = final_result["id"].as_str().unwrap();
    let db = Connection::open(fixture.database()).unwrap();
    db.busy_timeout(Duration::from_secs(5)).unwrap();
    db.execute(
        "INSERT INTO operations(id,run_id,model_request_id,call_index,state,document)
         VALUES('unconfirmed',?,'fixture',0,'unknown','{}')",
        [&run_id],
    )
    .unwrap();
    assert!(matches!(runtime.complete_chat(&run_id, response_id).await,
        Err(Error::Model(error)) if error.code == "outcome-unknown"));
    assert_eq!(
        store.session(SESSION).unwrap().unwrap().active_run_id,
        run_id
    );
    db.execute(
        "UPDATE operations SET state='reconciled' WHERE id='unconfirmed'",
        [],
    )
    .unwrap();
    let receipt = runtime.complete_chat(&run_id, response_id).await.unwrap();
    assert_eq!(
        runtime.complete_chat(&run_id, response_id).await.unwrap(),
        receipt
    );
    store
        .await_replicated(receipt.watermark, &cancel)
        .await
        .unwrap();
    assert_replicated(&fixture.replica(), receipt.watermark);
    assert!(
        store
            .session(SESSION)
            .unwrap()
            .unwrap()
            .active_run_id
            .is_empty()
    );
    let messages = store.session_messages(SESSION, 0, 20).unwrap();
    assert_eq!(messages.items.len(), 2);
    let assistant: Value = serde_json::from_str(messages.items[1].get()).unwrap();
    assert_eq!(assistant["content"], "完成");
    assert_eq!(assistant["runStatus"], "succeeded");
    let terminal: Value = serde_json::from_str(store.run(&run_id).unwrap().unwrap().get()).unwrap();
    assert_eq!(terminal["phase"], "completed");
    assert_eq!(terminal["lastSeq"], "7");
    worker.close().await;
    remote.abort();
}

#[tokio::test]
async fn cancelled_model_persists_bounded_draft_without_releasing_a_tool_projection() {
    use elysian_panel::{
        docker::{Docker, Mode, Policy},
        harness::batch::pool::BatchPool,
        http::{Assets, Entry, Panel, Ports},
        startup::DockerBatchTools,
    };
    use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
    use tower::ServiceExt;

    let fixture = Fixture::new();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let (store, profiles) = fixture.seed(
        &format!("http://{}", listener.local_addr().unwrap()),
        json!({
            "wait":{"kind":"model","requestId":"original-attempt","attempts":2},
        }),
    );
    let sent = Arc::new(AtomicUsize::new(0));
    let actual = sent.clone();
    let server = Router::new().fallback(move || {
        let actual = actual.clone();
        async move {
            actual.fetch_add(1, Ordering::SeqCst);
            let first = axum::body::Bytes::from_static(
                b"data: {\"choices\":[{\"delta\":{\"content\":\"partial\"}}]}\n\n",
            );
            let body = stream::iter([Ok::<_, Infallible>(first)]).chain(stream::pending());
            HttpResponse::builder()
                .header(header::CONTENT_TYPE, "text/event-stream")
                .body(Body::from_stream(body))
                .unwrap()
        }
    });
    let remote = tokio::spawn(async move { axum::serve(listener, server).await.unwrap() });
    let runtime = ModelRuntime::new(
        store.clone(),
        profiles,
        CompletionClient::default(),
        allow(),
    );
    let state = fixture.0.join("state");
    fs::create_dir(&state).unwrap();
    fs::set_permissions(&state, fs::Permissions::from_mode(0o700)).unwrap();
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64;
    let sessions = fs::OpenOptions::new()
        .create_new(true)
        .write(true)
        .mode(0o600)
        .open(state.join("panel-sessions.json"))
        .unwrap();
    serde_json::to_writer(sessions, &json!({"version":1,"sessions":[
        {"id":"draft-test","username":"admin","createdAt":now,"lastUsedAt":now,"pwdEpoch":"none"}
    ]})).unwrap();
    let docker = Docker::discover(
        Mode::Demo,
        fixture.0.join("absent.sock"),
        Policy {
            mount_root: "/srv".into(),
            reserved_ports: [22, 48100, 48101],
        },
    )
    .await;
    let pool = BatchPool::open(
        store.clone(),
        Arc::new(DockerBatchTools::new(docker, None)),
        Options {
            path: fixture.0.join("unused-worker"),
            args: vec![],
            handshake_timeout: Duration::from_secs(1),
        },
        Default::default(),
        allow(),
    )
    .unwrap();
    let panel = Panel::open(
        &fixture.0,
        false,
        false,
        Assets::new(&[]),
        Ports {
            frontend_port: 48100,
            backend_port: 48101,
        },
        "fixture".into(),
    )
    .unwrap()
    .with_agent(pool.service())
    .with_model_runtime(&runtime)
    .router(Entry::Public);
    let timeline = || async {
        let response = panel
            .clone()
            .oneshot(
                HttpRequest::builder()
                    .uri(format!("/api/agent/runs/{RUN}/timeline"))
                    .header(header::HOST, "192.0.2.10:48100")
                    .header(header::COOKIE, "elysian_session=draft-test")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(response.into_body(), 65_536)
            .await
            .unwrap();
        serde_json::from_slice::<Value>(&bytes).unwrap()
    };
    let emitted = Arc::new(Notify::new());
    let cancel = CancellationToken::new();
    let drive = {
        let (runtime, emitted, cancel) = (runtime.clone(), emitted.clone(), cancel.clone());
        tokio::spawn(async move {
            let mut progress = |value: &str| {
                assert_eq!(value, "partial");
                emitted.notify_one();
            };
            runtime
                .invoke(
                    RUN,
                    invoke(),
                    Progress {
                        content: Some(&mut progress),
                        reasoning: None,
                    },
                    &cancel,
                )
                .await
        })
    };
    tokio::time::timeout(Duration::from_secs(3), emitted.notified())
        .await
        .unwrap();
    let live = timeline().await;
    assert_eq!(live["entries"][0]["text"], "partial");
    assert_eq!(live["entries"][0]["status"], "running");
    assert_eq!(live["entries"][0]["incomplete"], false);
    let requests = store.model_requests(RUN, "0", 8).unwrap();
    let record: Value = serde_json::from_str(requests.items[0].get()).unwrap();
    assert!(record.get("content").is_none());
    let duplicate = runtime
        .invoke(
            RUN,
            invoke(),
            Progress::default(),
            &CancellationToken::new(),
        )
        .await;
    assert!(matches!(duplicate, Err(Error::Storage(_))));
    assert_eq!(sent.load(Ordering::SeqCst), 1);
    cancel.cancel();
    let result = drive.await.unwrap();
    assert!(matches!(result, Err(Error::Model(error)) if error.code == "model-cancelled"));
    let requests = store.model_requests(RUN, "0", 8).unwrap();
    assert_eq!(requests.items.len(), 1);
    let request: Value = serde_json::from_str(requests.items[0].get()).unwrap();
    assert_eq!(request["status"], "cancelled");
    assert_eq!(request["attempt"], 3);
    assert_eq!(request["logicalId"], "original-attempt");
    assert_eq!(request["content"], "partial");
    assert_eq!(request["error"]["code"], "cancelled");
    assert!(request.get("response").is_none());
    let persisted = timeline().await;
    assert_eq!(persisted["entries"][0]["text"], "partial");
    assert_eq!(persisted["entries"][0]["status"], "cancelled");
    assert_eq!(persisted["entries"][0]["incomplete"], true);
    drop(panel);
    pool.close().await.unwrap();
    remote.abort();
}

#[tokio::test]
async fn a_corrupt_replica_blocks_network_dispatch_and_frozen_runs_write_nothing() {
    let fixture = Fixture::new();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let (store, profiles) = fixture.seed(
        &format!("http://{}", listener.local_addr().unwrap()),
        json!({ "policyFrozen": true }),
    );
    let count = Arc::new(AtomicUsize::new(0));
    let sent = count.clone();
    let server = Router::new().fallback(move || {
        let sent = sent.clone();
        async move {
            sent.fetch_add(1, Ordering::SeqCst);
            (StatusCode::OK, Json(response(false))).into_response()
        }
    });
    let remote = tokio::spawn(async move { axum::serve(listener, server).await.unwrap() });
    let runtime = ModelRuntime::new(
        store.clone(),
        profiles,
        CompletionClient::default(),
        allow(),
    );
    let cancel = CancellationToken::new();
    let before = store.committed_watermark().unwrap();
    let frozen = runtime
        .invoke(RUN, invoke(), Progress::default(), &cancel)
        .await;
    assert!(matches!(frozen, Err(Error::Model(error)) if error.code == "model-cancelled"));
    assert_eq!(store.committed_watermark().unwrap(), before);
    let db = Connection::open(fixture.database()).unwrap();
    db.busy_timeout(Duration::from_secs(5)).unwrap();
    db.execute(
        "UPDATE runs SET document=json_remove(document,'$.policyFrozen') WHERE id=?",
        [RUN],
    )
    .unwrap();
    store
        .await_replicated(store.committed_watermark().unwrap(), &cancel)
        .await
        .unwrap();
    fs::write(fixture.replica(), b"unverified file").unwrap();
    let failure = runtime
        .invoke(RUN, invoke(), Progress::default(), &cancel)
        .await;
    assert!(
        matches!(failure, Err(Error::Model(error)) if error.code == "record-storage-unavailable")
    );
    assert_eq!(count.load(Ordering::SeqCst), 0);
    let request = store.model_requests(RUN, "0", 8).unwrap();
    let first: Value = serde_json::from_str(request.items[0].get()).unwrap();
    assert_eq!(first["status"], "failed");
    assert_eq!(first["error"]["code"], "record-storage-unavailable");
    assert!(first.get("response").is_none());
    remote.abort();
}

#[tokio::test]
async fn maintenance_entering_after_intent_prevents_provider_io() {
    let fixture = Fixture::new();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let (store, profiles) = fixture.seed(
        &format!("http://{}", listener.local_addr().unwrap()),
        json!({}),
    );
    let count = Arc::new(AtomicUsize::new(0));
    let admit: DispatchGate = Arc::new(move || {
        let first = count.fetch_add(1, Ordering::SeqCst) == 0;
        Box::pin(async move {
            if first {
                Ok(Box::new(()) as DispatchPermit)
            } else {
                Err(BatchRejection {
                    status: 409,
                    code: "maintenance-active",
                    message: "面板正在维护，任务派发和审批恢复已冻结",
                })
            }
        })
    });
    let runtime = ModelRuntime::new(store.clone(), profiles, CompletionClient::default(), admit);
    let result = runtime
        .invoke(
            RUN,
            invoke(),
            Progress::default(),
            &CancellationToken::new(),
        )
        .await;
    assert!(matches!(result, Err(Error::Model(error)) if error.code == "maintenance-active"));
    assert!(
        tokio::time::timeout(Duration::from_millis(100), listener.accept())
            .await
            .is_err()
    );
    let events = store.run_events(RUN, "0", 8).unwrap();
    assert_eq!(events.items.len(), 2);
    assert!(events.items[1].get().contains("maintenance-active"));
}

#[tokio::test]
async fn model_tool_arguments_outside_the_frozen_schema_remain_failed_facts() {
    let fixture = Fixture::new();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let (store, profiles) = fixture.seed(
        &format!("http://{}", listener.local_addr().unwrap()),
        json!({}),
    );
    let server = Router::new().fallback(|| async { Json(response(true)) });
    let remote = tokio::spawn(async move { axum::serve(listener, server).await.unwrap() });
    let runtime = ModelRuntime::new(
        store.clone(),
        profiles,
        CompletionClient::default(),
        allow(),
    );
    let mut invocation = invoke();
    invocation.request.tools[0].parameters = RawValue::from_string(r##"{"type":"object","properties":{"n":{"$ref":"#/$defs/limit"}},"$defs":{"limit":{"type":"integer","maximum":9007199254740992}},"required":["n"]}"##.into()).unwrap();
    let result = runtime
        .invoke(
            RUN,
            invocation,
            Progress::default(),
            &CancellationToken::new(),
        )
        .await;
    assert!(
        matches!(result, Err(Error::Model(problem)) if problem.code == "model-tool-schema-invalid"
        && problem.message.contains("参数.n 不符合 maximum 约束") && problem.correction_key.len() == 64)
    );
    let requests = store.model_requests(RUN, "0", 8).unwrap();
    let failed: Value = serde_json::from_str(requests.items[0].get()).unwrap();
    assert_eq!(failed["status"], "failed");
    assert_eq!(failed["error"]["code"], "model-tool-schema-invalid");
    assert!(
        !failed["error"]["message"]
            .as_str()
            .unwrap()
            .contains("9007199254740993")
    );
    assert!(failed.get("response").is_none());
    remote.abort();
}

#[tokio::test]
#[ignore = "requires a claimed Run and model profile written by the frozen Go baseline"]
async fn frozen_go_model_runtime_interop() {
    let path = PathBuf::from(std::env::var_os("ELYSIAN_TEST_MODEL_RUNTIME_GO_FILE").unwrap());
    let profile_path =
        PathBuf::from(std::env::var_os("ELYSIAN_TEST_MODEL_RUNTIME_GO_PROFILES").unwrap());
    let store = Arc::new(SqliteStore::open(&path).unwrap());
    let profiles = Store::open(&profile_path).unwrap();
    let runtime = ModelRuntime::new(
        store.clone(),
        profiles,
        CompletionClient::default(),
        allow(),
    );
    let committed = runtime
        .invoke(
            RUN,
            invoke(),
            Progress::default(),
            &CancellationToken::new(),
        )
        .await
        .unwrap();
    let projection = committed.worker_response().unwrap();
    assert_eq!(projection.id, committed.record().id);
    assert_eq!(projection.tool_calls[0].args.as_ref().unwrap().get(), ARGS);
    assert_eq!(committed.record().event_seq, "2");
    assert_eq!(store.run_events(RUN, "0", 50).unwrap().items.len(), 2);
}
