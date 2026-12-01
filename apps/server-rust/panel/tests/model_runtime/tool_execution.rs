use super::*;
use elysian_panel::{
    harness::state::tool_execution::{ExecutedTool, ToolRequest},
    platform::{DiskUsage, HostSource, Platform},
    tools::{Catalogs, PLATFORM_SAMPLE_V2, Registry, digest, sampling_v2_digest},
};

const TOOL: &str = "platform_sample";

#[tokio::test]
#[ignore = "requires a discovery model response and v2 snapshot written by frozen Go"]
async fn frozen_go_tool_search_receipt_interop() {
    let path = PathBuf::from(std::env::var_os("ELYSIAN_TEST_MODEL_RUNTIME_GO_FILE").unwrap());
    let store = Arc::new(SqliteStore::open(&path).unwrap());
    let root = path.parent().unwrap();
    let profiles = Store::open(&root.join("models.json")).unwrap();
    let runtime = ModelRuntime::new(store, profiles, CompletionClient::default(), allow());
    let catalogs = catalogs(&runtime, root, Arc::new(Samples::default()));
    let cancel = CancellationToken::new();
    let request = || ToolRequest {
        tool: "tool_search".into(),
        arguments: RawValue::from_string(r#"{"query":"platform_sample"}"#.into()).unwrap(),
        ..tool_request("go-sample-model")
    };
    let ExecutedTool::Completed(receipt) = runtime
        .execute_tool(&catalogs, request(), &cancel)
        .await
        .unwrap()
    else {
        panic!("discovery did not settle");
    };
    let ExecutedTool::Completed(replay) = runtime
        .execute_tool(&catalogs, request(), &cancel)
        .await
        .unwrap()
    else {
        panic!("discovery receipt was not replayed");
    };
    assert_eq!(receipt.get(), replay.get());
    let call: Value = serde_json::from_str(receipt.get()).unwrap();
    assert_eq!(call["result"]["loaded"], json!([TOOL]));
    assert_eq!(call["result"]["retained"], json!([TOOL]));
    catalogs.close().await.unwrap();
}

#[tokio::test]
#[ignore = "requires a model response and v1 snapshot written by frozen Go"]
async fn frozen_go_platform_tool_receipt_interop() {
    let path = PathBuf::from(std::env::var_os("ELYSIAN_TEST_MODEL_RUNTIME_GO_FILE").unwrap());
    let store = Arc::new(SqliteStore::open(&path).unwrap());
    let root = path.parent().unwrap();
    let profiles = Store::open(&root.join("models.json")).unwrap();
    let runtime = ModelRuntime::new(store, profiles, CompletionClient::default(), allow());
    let catalogs = catalogs(&runtime, root, Arc::new(Samples::default()));
    let cancel = CancellationToken::new();
    let response = runtime
        .next_chat_model(RUN, Progress::default(), &cancel)
        .await
        .unwrap();
    assert_eq!(response.id, "go-sample-model");
    assert_eq!(response.start_index, 0);
    assert_eq!(response.tool_calls[0].id, "sample-call");
    assert_eq!(
        response.tool_calls[0].args.as_ref().unwrap().get(),
        r#"{"scope":"process"}"#
    );
    let request = || ToolRequest {
        arguments: RawValue::from_string(r#"{"scope":"process"}"#.into()).unwrap(),
        ..tool_request("go-sample-model")
    };
    let ExecutedTool::Completed(receipt) = runtime
        .execute_tool(&catalogs, request(), &cancel)
        .await
        .unwrap()
    else {
        panic!("unexpected resource wait")
    };
    let ExecutedTool::Completed(replay) = runtime
        .execute_tool(&catalogs, request(), &cancel)
        .await
        .unwrap()
    else {
        panic!("missing persisted receipt")
    };
    assert_eq!(receipt.get(), replay.get());
    let call: Value = serde_json::from_str(receipt.get()).unwrap();
    assert_eq!(call["result"]["runtime"], "rust");
    assert_eq!(call["result"]["gcCount"], Value::Null);
    catalogs.close().await.unwrap();
}

pub(super) fn snapshot() -> Value {
    let mut descriptor: Value = serde_json::from_str(PLATFORM_SAMPLE_V2).unwrap();
    descriptor["source"] = "builtin".into();
    descriptor["ref"] = json!({"id":"","revision":0});
    descriptor["readOnly"] = true.into();
    descriptor["catalogDigest"] = sampling_v2_digest().into();
    let mut snapshot = json!({"digest":"","environment":{"sessionId":SESSION},
        "toolLoading":"on-demand/v2","eagerTools":[TOOL],"tools":[descriptor]});
    snapshot["digest"] = digest(snapshot.to_string().as_bytes()).into();
    snapshot
}

#[derive(Default)]
struct Samples(AtomicUsize);
impl HostSource for Samples {
    fn now(&self) -> String {
        self.0.fetch_add(1, Ordering::SeqCst);
        AT.into()
    }
    fn read(&self, _: &str) -> Option<String> {
        None
    }
    fn disk(&self, _: &Path) -> Option<DiskUsage> {
        None
    }
}

fn catalogs(runtime: &ModelRuntime, path: &Path, source: Arc<Samples>) -> Catalogs {
    Catalogs::new(
        Registry::new(runtime.dispatch_authorizer().authority(), vec![]),
        Platform::new(source, path.into()),
    )
}

fn tool_request(response_id: &str) -> ToolRequest {
    ToolRequest {
        run_id: RUN.into(),
        response_id: response_id.into(),
        index: 0,
        call_id: "sample-call".into(),
        tool: TOOL.into(),
        arguments: RawValue::from_string(r#"{"scope":"host"}"#.into()).unwrap(),
    }
}

#[tokio::test]
async fn worker_executes_and_replays_a_committed_platform_call() {
    let fixture = Fixture::new();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let (store, profiles) = fixture.seed(&format!("http://{}", listener.local_addr().unwrap()),
        json!({"snapshot":snapshot(),"runNumber":1,"input":"采样并说明读数","limits":{"modelTimeoutSeconds":5,"modelResponseBytes":65536,"resultBytes":4096}}));
    let turns = Arc::new(AtomicUsize::new(0));
    let upstream_turns = turns.clone();
    let server = Router::new().fallback(move |request: HttpRequest| {
        let turns = upstream_turns.clone();
        async move {
            let index = turns.fetch_add(1, Ordering::SeqCst);
            let payload = axum::body::to_bytes(request.into_body(), 64 * 1024).await.unwrap();
            let body:Value=serde_json::from_slice(&payload).unwrap();
            let messages=body["messages"].as_array().unwrap();
            assert!(messages.iter().any(|message| message["role"]=="user" && message["content"].as_str()
                .is_some_and(|text|text.contains("采样并说明读数"))));
            if index == 0 {
                Json(json!({"choices":[{"message":{"role":"assistant","tool_calls":[{
                    "id":"sample-call","type":"function","function":{"name":TOOL,"arguments":"{\"scope\":\"host\"}"}
                }]},"finish_reason":"tool_calls"}],"usage":{"total_tokens":23}}))
            } else {
                let call=messages.iter().find_map(|message|message["tool_calls"].as_array()).unwrap();
                let receipt=messages.iter().find(|message|message["role"]=="tool").unwrap();
                assert_eq!(receipt["tool_call_id"],call[0]["id"]);
                assert_ne!(receipt["tool_call_id"],"sample-call");
                let content:Value=serde_json::from_str(receipt["content"].as_str().unwrap()).unwrap();
                assert_eq!(content["result"]["sampledAt"],AT);
                Json(response(false))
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
    let source = Arc::new(Samples::default());
    let catalogs = catalogs(&runtime, &fixture.0, source.clone());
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
    let ending = Arc::new(std::sync::Mutex::new(None));
    let final_response = ending.clone();
    let broker = runtime.clone();
    let directory = catalogs.clone();
    worker
        .run_agent(&cancel, RUN, 2, move |token, operation| {
            let (runtime, catalogs, ending) = (broker.clone(), directory.clone(), ending.clone());
            async move {
                match operation {
                    AgentOperation::Model => {
                        let response = runtime
                            .next_chat_model(RUN, Progress::default(), &token)
                            .await
                            .map_err(|error| AgentFailure::Failed(error.to_string()))?;
                        Ok(AgentReply::Model(response))
                    }
                    AgentOperation::Tool {
                        response_id,
                        call_id,
                        index,
                        step,
                    } => {
                        assert_eq!(
                            (index, call_id.as_str(), step.tool.as_str()),
                            (0, "sample-call", TOOL)
                        );
                        let request = ToolRequest {
                            run_id: RUN.into(),
                            response_id: response_id.clone(),
                            index,
                            call_id,
                            tool: step.tool,
                            arguments: step.args.unwrap(),
                        };
                        let execution = runtime
                            .execute_tool(&catalogs, request, &token)
                            .await
                            .map_err(|error| AgentFailure::Failed(error.to_string()))?;
                        let ExecutedTool::Completed(receipt) = execution else {
                            panic!("unexpected resource wait")
                        };
                        let replay = runtime
                            .execute_tool(&catalogs, tool_request(&response_id), &token)
                            .await
                            .map_err(|error| AgentFailure::Failed(error.to_string()))?;
                        let ExecutedTool::Completed(saved) = replay else {
                            panic!("missing replay")
                        };
                        assert_eq!(receipt.get(), saved.get());
                        let receipt: Value = serde_json::from_str(receipt.get()).unwrap();
                        assert_eq!(receipt["status"], "succeeded");
                        assert_eq!(receipt["result"]["sampledAt"], AT);
                        Ok(AgentReply::Confirmed)
                    }
                    AgentOperation::Finalize { response_id } => {
                        *ending.lock().unwrap() = Some(response_id);
                        Ok(AgentReply::Confirmed)
                    }
                }
            }
        })
        .await
        .unwrap();
    let ending = final_response.lock().unwrap().take().unwrap();
    runtime.complete_chat(RUN, &ending).await.unwrap();
    worker.close().await;
    catalogs.close().await.unwrap();
    remote.abort();
    assert_eq!(turns.load(Ordering::SeqCst), 2);
    assert_eq!(source.0.load(Ordering::SeqCst), 1);
    let calls = store.run_calls(RUN, "0", 20).unwrap();
    assert_eq!(calls.items.len(), 1);
    assert!(calls.items[0].get().contains("modelContent"));
    let raw = store.run(RUN).unwrap().unwrap();
    let run: Value = serde_json::from_str(raw.get()).unwrap();
    assert_eq!(run["status"], "succeeded");
    assert_eq!(run["usage"]["calls"], 1);
    assert_eq!(run["resume"]["callIndex"], 1);
    let db = Connection::open(fixture.database()).unwrap();
    let (op, lease): (String,String) = db.query_row(
        "SELECT o.state,l.state FROM operations o JOIN resource_leases l ON l.operation_id=o.id WHERE o.run_id=?",
        [RUN], |row| Ok((row.get(0)?,row.get(1)?))).unwrap();
    assert_eq!((op, lease), ("completed".into(), "released".into()));
}

fn seed_waiter(fixture: &Fixture, blocker: &str) -> (Arc<SqliteStore>, Store, Connection, String) {
    let snapshot = snapshot();
    let digest = snapshot["digest"].as_str().unwrap().into();
    let (store, profiles) = fixture.seed(
        "http://127.0.0.1:1",
        json!({"snapshot":snapshot,
        "usage":{"calls":0,"modelRequests":1},
        "limits":{"queueCapacity":32,"resultBytes":4096}}),
    );
    let db = Connection::open(fixture.database()).unwrap();
    db.busy_timeout(Duration::from_secs(5)).unwrap();
    let model = json!({"id":"model","runId":RUN,"index":0,"status":"succeeded","purpose":"inference","toolNames":[TOOL],
        "response":{"toolCalls":[{"id":"sample-call","name":TOOL,"arguments":{"scope":"host"}}]}});
    db.execute("INSERT INTO model_requests(id,run_id,request_index,state,document) VALUES('model',?,0,'succeeded',?)",
        params![RUN,model.to_string()]).unwrap();
    db.execute(
        "INSERT INTO resource_leases(id,state,document) VALUES('blocker',?,?)",
        params![
            blocker,
            r#"{"claims":[{"kind":"global","authority":"","key":"","access":""}]}"#
        ],
    )
    .unwrap();
    (store, profiles, db, digest)
}

#[tokio::test]
async fn resource_wait_keeps_call_identity_without_budget_reservation() {
    let fixture = Fixture::new();
    let (store, profiles, db, snapshot) = seed_waiter(&fixture, "held");
    let runtime = ModelRuntime::new(
        store.clone(),
        profiles,
        CompletionClient::default(),
        allow(),
    );
    let source = Arc::new(Samples::default());
    let catalogs = catalogs(&runtime, &fixture.0, source.clone());
    let cancel = CancellationToken::new();
    assert!(matches!(
        runtime
            .execute_tool(&catalogs, tool_request("model"), &cancel)
            .await
            .unwrap(),
        ExecutedTool::Waiting
    ));
    assert_eq!(runtime.promote_tool_waiters(&cancel).await.unwrap(), 0);
    assert!(store.run_calls(RUN, "0", 6).unwrap().items.is_empty());
    let operations = store.run_operations(RUN).unwrap();
    let waiting: Value = serde_json::from_str(operations[0].get()).unwrap();
    assert_eq!(waiting["status"], "waiting-resource");
    assert!(waiting.get("dispatchId").is_none());
    assert_eq!(source.0.load(Ordering::SeqCst), 0);
    db.execute(
        "UPDATE resource_leases SET state='released' WHERE id='blocker'",
        [],
    )
    .unwrap();
    assert_eq!(runtime.promote_tool_waiters(&cancel).await.unwrap(), 1);
    assert!(runtime.claim_chat(RUN, &snapshot, &cancel).await.unwrap());
    assert!(matches!(
        runtime
            .execute_tool(&catalogs, tool_request("model"), &cancel)
            .await
            .unwrap(),
        ExecutedTool::Completed(_)
    ));
    let operations = store.run_operations(RUN).unwrap();
    assert_eq!(operations.len(), 1);
    let finished: Value = serde_json::from_str(operations[0].get()).unwrap();
    assert_eq!(finished["id"], waiting["id"]);
    assert_eq!(finished["callId"], waiting["callId"]);
    assert_eq!(finished["status"], "completed");
    assert_eq!(source.0.load(Ordering::SeqCst), 1);
    catalogs.close().await.unwrap();
}

#[tokio::test]
async fn unknown_resource_ends_the_run_before_any_tools_are_dispatched() {
    let fixture = Fixture::new();
    let (store, profiles, db, _) = seed_waiter(&fixture, "unknown");
    let runtime = ModelRuntime::new(
        store.clone(),
        profiles,
        CompletionClient::default(),
        allow(),
    );
    let source = Arc::new(Samples::default());
    let catalogs = catalogs(&runtime, &fixture.0, source.clone());
    let result = runtime
        .execute_tool(&catalogs, tool_request("model"), &CancellationToken::new())
        .await;
    assert!(
        matches!(result,Err(Error::Admission(error)) if error.code=="resource-outcome-unknown")
    );
    assert_eq!(source.0.load(Ordering::SeqCst), 0);
    assert!(store.run_calls(RUN, "0", 6).unwrap().items.is_empty());
    assert!(
        store
            .session(SESSION)
            .unwrap()
            .unwrap()
            .active_run_id
            .is_empty()
    );
    let state: String = db
        .query_row(
            "SELECT state FROM resource_leases WHERE id='blocker'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(state, "unknown");
    catalogs.close().await.unwrap();
}
