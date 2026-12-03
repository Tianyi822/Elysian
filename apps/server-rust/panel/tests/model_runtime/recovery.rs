use super::*;

fn recover(store: &dyn SessionStore) -> i64 {
    store
        .update(&CancellationToken::new(), &mut |tx| {
            tx.recover_at_start(AT, false)
        })
        .unwrap()
        .watermark
}

#[tokio::test]
async fn restart_resumes_saved_response_at_first_unsettled_call() {
    let fixture = Fixture::new();
    let snapshot = tool_execution::snapshot();
    let capabilities = snapshot["digest"].as_str().unwrap().to_owned();
    let (store, profiles) = fixture.seed(
        "http://127.0.0.1:1",
        json!({
            "snapshot":snapshot,"runNumber":1,"lastSeq":"2","usage":{"modelRequests":1},
            "selection":{"attachments":[{"id":"missing-image"}]},
            "resume":{"responseId":"persisted-model","callIndex":1}
        }),
    );
    let db = Connection::open(fixture.database()).unwrap();
    db.busy_timeout(Duration::from_secs(5)).unwrap();
    db.execute(
        "UPDATE runs SET document=json_set(document,'$.model.capabilities.image',json('true')) WHERE id=?",
        [RUN],
    ).unwrap();
    let response = json!({
        "id":"persisted-model","runId":RUN,"index":0,"status":"succeeded",
        "purpose":"inference","eventSeq":"2","startedAt":AT,"endedAt":AT,"response":{
            "finishReason":"tool_calls","toolCalls":[
                {"id":"first","name":"platform_sample","arguments":{"scope":"host"}},
                {"id":"second","name":"platform_sample","arguments":{"scope":"process"}}
            ]
        }
    });
    db.execute(
        "INSERT INTO model_requests(id,run_id,request_index,state,document) VALUES('persisted-model',?,0,'succeeded',?)",
        params![RUN, response.to_string()],
    ).unwrap();
    let call = json!({
        "id":"first-receipt","modelRequestId":"persisted-model","modelCallId":"first",
        "status":"succeeded","tool":"platform_sample"
    });
    db.execute(
        "INSERT INTO calls(id,run_id,step_index,state,document) VALUES('first-receipt',?,0,'succeeded',?)",
        params![RUN, call.to_string()],
    ).unwrap();
    drop(store);

    let store = Arc::new(SqliteStore::open(&fixture.database()).unwrap());
    recover(&*store);
    let runtime = ModelRuntime::new(store, profiles, CompletionClient::default(), allow());
    let cancel = CancellationToken::new();
    assert!(
        runtime
            .claim_chat(RUN, &capabilities, &cancel)
            .await
            .unwrap()
    );
    let response = runtime
        .next_chat_model(RUN, Progress::default(), &cancel)
        .await
        .unwrap();
    assert_eq!(response.id, "persisted-model");
    assert_eq!(response.start_index, 1);
    assert_eq!(response.tool_calls[1].id, "second");
    assert_eq!(
        response.tool_calls[1].args.as_ref().unwrap().get(),
        r#"{"scope":"process"}"#
    );
    assert_eq!(
        db.query_row(
            "SELECT COUNT(*) FROM model_requests WHERE run_id=?",
            [RUN],
            |row| row.get::<_, i64>(0)
        )
        .unwrap(),
        1
    );
}

#[tokio::test]
#[ignore = "requires the in-flight model request written by frozen Go"]
async fn frozen_go_chat_restart_interop() {
    let path = PathBuf::from(std::env::var_os("ELYSIAN_TEST_MODEL_RUNTIME_GO_FILE").unwrap());
    let store = SqliteStore::open(&path).unwrap();
    let watermark = recover(&store);
    assert_eq!(recover(&store), watermark);
    store
        .await_replicated(watermark, &CancellationToken::new())
        .await
        .unwrap();
}

#[tokio::test]
async fn panel_startup_recovers_the_store_before_serving_requests() {
    use std::process::Stdio;
    use tokio::io::{AsyncBufReadExt, BufReader};

    if !elysian_panel::http::Assets::embedded().contains_index() {
        return;
    }
    let home = Fixture::new();
    let fixture = Fixture(home.0.join("data"));
    fs::create_dir(&fixture.0).unwrap();
    let (store, _) = fixture.seed("http://127.0.0.1:1", json!({}));
    drop(store);
    let binary = std::env::var_os("ELYSIAN_TEST_CANDIDATE")
        .unwrap_or_else(|| env!("CARGO_BIN_EXE_elysian-candidate").into());
    let mut child = tokio::process::Command::new(binary)
        .arg(&home.0)
        .args(["0", "0"])
        .env("HOME", &home.0)
        .env("ELYSIAN_BARE_METAL", "1")
        .env_remove("ELYSIAN_DOCKER")
        .env("ELYSIAN_DOCKER_SOCKET", home.0.join("missing-docker.sock"))
        .env("ELYSIAN_CADDY_SOCKET", home.0.join("missing-caddy.sock"))
        .stdout(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let mut output = BufReader::new(child.stdout.take().unwrap()).lines();
    tokio::time::timeout(Duration::from_secs(8), async {
        while let Some(line) = output.next_line().await.unwrap() {
            if line.starts_with("Rust 候选服务 public=") {
                return;
            }
        }
        panic!("候选面板没有进入服务状态");
    })
    .await
    .unwrap();
    let db = Connection::open(fixture.database()).unwrap();
    db.busy_timeout(Duration::from_secs(5)).unwrap();
    let status: String = db
        .query_row("SELECT state FROM runs WHERE id=?", [RUN], |row| row.get(0))
        .unwrap();
    assert_eq!(status, "queued");
    let pid = nix::unistd::Pid::from_raw(child.id().unwrap().try_into().unwrap());
    nix::sys::signal::kill(pid, nix::sys::signal::Signal::SIGTERM).unwrap();
    assert!(
        tokio::time::timeout(Duration::from_secs(8), child.wait())
            .await
            .unwrap()
            .unwrap()
            .success()
    );
    let store = SqliteStore::open(&fixture.database()).unwrap();
    let events = store.run_events(RUN, "0", 8).unwrap();
    assert_eq!(events.items.len(), 1);
    assert!(events.items[0].get().contains("recovery/restarted"));
}

#[tokio::test]
async fn restart_preserves_run_identity_and_marks_inflight_inference_interrupted() {
    let fixture = Fixture::new();
    let (store, _) = fixture.seed("http://127.0.0.1:1", json!({
        "snapshot":{"digest":"original"},
        "usage":{"modelRequests":1,"tokens":17,"estimatedTokens":17,"actualTokens":0,"cachedTokens":0}
    }));
    let db = Connection::open(fixture.database()).unwrap();
    db.busy_timeout(Duration::from_secs(5)).unwrap();
    let model = json!({"id":"model-before-crash","runId":RUN,"index":0,"status":"running",
        "purpose":"inference","estimatedTokens":17,"startedAt":AT});
    db.execute("INSERT INTO model_requests(id, run_id, request_index,state,document) VALUES('model-before-crash',?,0,'running',?)",
        params![RUN,model.to_string()]).unwrap();
    let watermark = recover(&*store);
    assert_eq!(recover(&*store), watermark);
    store
        .await_replicated(watermark, &CancellationToken::new())
        .await
        .unwrap();
    let raw = store.run(RUN).unwrap().unwrap();
    let run: Value = serde_json::from_str(raw.get()).unwrap();
    assert_eq!(run["status"], "queued");
    assert_eq!(run["phase"], "recovering");
    assert_eq!(run["requestId"], "chat-input");
    assert_eq!(run["snapshot"]["digest"], "original");
    assert_eq!(run["usage"]["estimatedTokens"], 17);
    assert!(run["usage"].get("actualTokens").is_none());
    assert_eq!(store.session(SESSION).unwrap().unwrap().active_run_id, RUN);
    let model = store
        .model_request(RUN, "model-before-crash")
        .unwrap()
        .unwrap();
    assert_eq!(model.status, "interrupted");
    assert_eq!(model.error.unwrap().code, "outcome-unknown");
    assert!(model.response.is_none());
    let events = store.run_events(RUN, "0", 8).unwrap();
    assert_eq!(events.items.len(), 1);
    assert!(events.items[0].get().contains("recovery/restarted"));
    assert_replicated(&fixture.replica(), watermark);
}

#[tokio::test]
async fn restart_retains_unknown_result_protections_and_prevents_reclaim() {
    let fixture = Fixture::new();
    let (store, _) = fixture.seed(
        "http://127.0.0.1:1",
        json!({"snapshot":{"digest":"original"}}),
    );
    let db = Connection::open(fixture.database()).unwrap();
    db.busy_timeout(Duration::from_secs(5)).unwrap();
    let operation = json!({"id":"operation","runId":RUN,"status":"dispatched","dispatchId":"dispatch",
        "dispatchedAt":AT,"capability":{"name":"file_write"},"argumentsJson":"{\"original\":true}"});
    let lease = json!({"id":"lease","runId":RUN,"operationId":"operation","state":"held"});
    db.execute(
        "INSERT INTO operations(id,run_id,model_request_id,call_index,state,document)
         VALUES('operation',?,'model',0,'dispatched',?)",
        params![RUN, operation.to_string()],
    )
    .unwrap();
    db.execute(
        "INSERT INTO resource_leases(id,run_id,operation_id,state,document)
         VALUES('lease',?,'operation','held',?)",
        params![RUN, lease.to_string()],
    )
    .unwrap();
    let watermark = recover(&*store);
    assert_eq!(recover(&*store), watermark);
    let raw = store.run(RUN).unwrap().unwrap();
    let run: Value = serde_json::from_str(raw.get()).unwrap();
    assert_eq!(run["status"], "waiting-recovery");
    assert_eq!(run["recovery"]["deadline"], "2026-11-30T12:36:56Z");
    assert_eq!(run["recovery"]["operationId"], "operation");
    assert_eq!(run["recovery"]["tool"], "file_write");
    assert_eq!(run["error"]["code"], "recovery-evidence-required");
    assert_eq!(store.session(SESSION).unwrap().unwrap().active_run_id, RUN);
    let operations = store.run_operations(RUN).unwrap();
    let operation: Value = serde_json::from_str(operations[0].get()).unwrap();
    assert_eq!(operation["status"], "unknown");
    assert_eq!(operation["dispatchId"], "dispatch");
    assert_eq!(operation["argumentsJson"], "{\"original\":true}");
    assert_eq!(operation["recovery"], run["recovery"]);
    let state: (String, String) = db.query_row(
        "SELECT b.state,l.state FROM execution_barriers b JOIN resource_leases l ON l.operation_id=b.operation_id WHERE b.run_id=?",
        [RUN], |row| Ok((row.get(0)?,row.get(1)?)),
    ).unwrap();
    assert_eq!(state, ("unknown".into(), "unknown".into()));
    // A stale scheduler that requeues the Run still cannot acquire it.
    db.execute(
        "UPDATE runs SET state='queued',document=json_set(document,'$.status','queued') WHERE id=?",
        [RUN],
    )
    .unwrap();
    store
        .update(&CancellationToken::new(), &mut |tx| {
            assert!(!tx.claim_chat(RUN, "original", AT)?);
            Ok(())
        })
        .unwrap();
}

#[test]
fn restart_does_not_revive_an_explicitly_stopped_chat() {
    let fixture = Fixture::new();
    let (store, _) = fixture.seed("http://127.0.0.1:1", json!({"cancelRequestedAt":AT}));
    let watermark = recover(&*store);
    assert_eq!(recover(&*store), watermark);
    let run = store.run(RUN).unwrap().unwrap();
    let run: Value = serde_json::from_str(run.get()).unwrap();
    assert_eq!(run["status"], "interrupted");
    assert_eq!(run["cancelRequestedAt"], AT);
    assert_eq!(run["endReason"], "panel-restarted");
    assert_eq!(store.session(SESSION).unwrap().unwrap().active_run_id, "");
    let messages = store.session_messages(SESSION, 0, 10).unwrap();
    assert_eq!(messages.items.len(), 1);
    let assistant: Value = serde_json::from_str(messages.items[0].get()).unwrap();
    assert_eq!(assistant["runStatus"], "interrupted");
    assert_eq!(assistant["origin"], "runtime");
}

#[test]
fn restart_preserves_a_run_waiting_for_a_known_domain_task() {
    let fixture = Fixture::new();
    let (store, _) = fixture.seed("http://127.0.0.1:1", json!({}));
    let db = Connection::open(fixture.database()).unwrap();
    db.busy_timeout(Duration::from_secs(5)).unwrap();
    db.execute(
        "UPDATE runs SET state='waiting-task', document=json_set(document,'$.status','waiting-task') WHERE id=?",
        [RUN],
    ).unwrap();
    let operation = json!({"id":"operation","runId":RUN,"status":"waiting-task","dispatchId":"dispatch",
        "task":{"id":"domain-task","domain":"docker-container"}});
    db.execute(
        "INSERT INTO operations(id,run_id,model_request_id,call_index,state,document)
         VALUES('operation',?,'model',0,'waiting-task',?)",
        params![RUN, operation.to_string()],
    )
    .unwrap();
    db.execute(
        "INSERT INTO execution_barriers(id,operation_id,run_id,state,document)
         VALUES('barrier','operation',?,'dispatched','{}')",
        [RUN],
    )
    .unwrap();
    db.execute(
        "INSERT INTO resource_leases(id,run_id,operation_id,state,document)
         VALUES('lease',?,'operation','held','{}')",
        [RUN],
    )
    .unwrap();
    let watermark = store.committed_watermark().unwrap();
    assert_eq!(recover(&*store), watermark);
    assert_eq!(store.session(SESSION).unwrap().unwrap().active_run_id, RUN);
    assert!(store.run_events(RUN, "0", 8).unwrap().items.is_empty());
}
