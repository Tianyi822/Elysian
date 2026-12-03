use super::*;
use elysian_panel::{
    harness::{dispatch::DispatchAuthorizer, sessionstore::CommitReceipt},
    platform::{Platform, SystemSource},
    tools::{Binding, Catalogs, PLATFORM_SAMPLE_V2, Registry, sampling_v2_digest},
};

fn seed_sample(fixture: &Fixture) -> (Arc<SqliteStore>, Box<RawValue>, CommitReceipt) {
    let tool: Value = serde_json::from_str(PLATFORM_SAMPLE_V2).unwrap();
    let mut capability = tool;
    capability["source"] = "builtin".into();
    capability["ref"] = json!({"id":"","revision":0});
    capability["readOnly"] = true.into();
    capability["catalogDigest"] = sampling_v2_digest().into();
    let mut snapshot =
        json!({"digest":"","environment":{"sessionId":SESSION},"tools":[capability]});
    let snapshot_digest = elysian_panel::tools::digest(snapshot.to_string().as_bytes());
    snapshot["digest"] = snapshot_digest.clone().into();
    let (store, _) = fixture.seed("http://127.0.0.1:1", json!({"snapshot":snapshot}));
    let args = r#"{"scope":"process"}"#;
    let operation = json!({"id":"operation","runId":RUN,"status":"dispatched","dispatchId":"dispatch",
        "callId":"call","dispatchedAt":AT,"snapshotDigest":snapshot_digest,"capability":capability,
        "argumentsJson":args,"modelRequestId":"model","callIndex":0,"modelCallId":"model-call"});
    let mut db = Connection::open(fixture.database()).unwrap();
    db.busy_timeout(Duration::from_secs(5)).unwrap();
    let tx = db.transaction().unwrap();
    let model = json!({"id":"model","runId":RUN,"status":"succeeded","purpose":"inference",
        "response":{"toolCalls":[{"id":"model-call","name":"platform_sample","arguments":{"scope":"process"}}]}});
    tx.execute("INSERT INTO model_requests(id,run_id,request_index,state,document) VALUES('model',?,0,'succeeded',?)",
        params![RUN,model.to_string()]).unwrap();
    tx.execute("INSERT INTO operations(id,run_id,model_request_id,call_index,state,document) VALUES('operation',?,'model',0,'dispatched',?)",
        params![RUN,operation.to_string()]).unwrap();
    let call = json!({"id":"call","runId":RUN,"operationId":"operation","modelRequestId":"model",
        "modelCallId":"model-call","tool":"platform_sample","status":"running","argumentsJson":args});
    tx.execute(
        "INSERT INTO calls(id,run_id,step_index,state,document) VALUES('call',?,0,'running',?)",
        params![RUN, call.to_string()],
    )
    .unwrap();
    tx.commit().unwrap();
    let receipt = CommitReceipt {
        watermark: store.committed_watermark().unwrap(),
    };
    (
        store,
        serde_json::value::to_raw_value(&operation).unwrap(),
        receipt,
    )
}

#[tokio::test]
async fn dispatch_requires_a_current_receipt_and_can_issue_only_once() {
    let fixture = Fixture::new();
    let (store, operation, receipt) = seed_sample(&fixture);
    let authorizer = DispatchAuthorizer::new(store.clone(), allow());
    let authority = authorizer.authority();
    let cancel = CancellationToken::new();
    let bogus = Binding {
        run: RUN.into(),
        operation: "operation".into(),
        dispatch: "dispatch".into(),
        tool: "platform_sample".into(),
        arguments_digest: "not-checked".into(),
        snapshot_digest: "snapshot".into(),
        catalog: sampling_v2_digest(),
    };
    assert!(authority.issue(bogus).is_err());
    assert!(
        authorizer
            .issue(operation.clone(), CommitReceipt { watermark: 0 }, &cancel)
            .await
            .is_err()
    );
    let first = authorizer
        .issue(operation.clone(), receipt, &cancel)
        .await
        .unwrap();
    assert_replicated(&fixture.replica(), receipt.watermark);

    let catalogs = Catalogs::new(
        Registry::new(authority, vec![]),
        Platform::new(Arc::new(SystemSource), fixture.0.clone()),
    );
    let lease = catalogs
        .acquire(&first.catalog, cancel.clone())
        .await
        .unwrap();
    let handler = lease.lookup(&first.tool).unwrap();
    let ticket = first.ticket;
    let args = first.arguments;
    let result = handler
        .execute(ticket.clone(), args.clone(), cancel.clone())
        .await
        .unwrap();
    assert_eq!(result["runtime"], "rust");
    assert!(handler.execute(ticket, args, cancel.clone()).await.is_err());

    assert!(authorizer.issue(operation, receipt, &cancel).await.is_err());
    lease.release().await.unwrap();
    catalogs.close().await.unwrap();
}

#[tokio::test]
async fn persisted_cancellation_invalidates_an_issued_ticket() {
    let fixture = Fixture::new();
    let (store, operation, receipt) = seed_sample(&fixture);
    let authorizer = DispatchAuthorizer::new(store, allow());
    let cancel = CancellationToken::new();
    let call = authorizer.issue(operation, receipt, &cancel).await.unwrap();
    let catalogs = Catalogs::new(
        Registry::new(authorizer.authority(), vec![]),
        Platform::new(Arc::new(SystemSource), fixture.0.clone()),
    );
    let lease = catalogs
        .acquire(&call.catalog, cancel.clone())
        .await
        .unwrap();
    let handler = lease.lookup(&call.tool).unwrap();
    let db = Connection::open(fixture.database()).unwrap();
    db.busy_timeout(Duration::from_secs(5)).unwrap();
    db.execute(
        "UPDATE runs SET document=json_set(document,'$.cancelRequestedAt',?2) WHERE id=?1",
        params![RUN, AT],
    )
    .unwrap();
    assert!(
        handler
            .execute(call.ticket, call.arguments, cancel)
            .await
            .is_err()
    );
    lease.release().await.unwrap();
    catalogs.close().await.unwrap();
}

#[tokio::test]
async fn dispatch_rejects_a_model_call_with_different_arguments() {
    let fixture = Fixture::new();
    let (store, operation, receipt) = seed_sample(&fixture);
    let db = Connection::open(fixture.database()).unwrap();
    db.busy_timeout(Duration::from_secs(5)).unwrap();
    db.execute("UPDATE model_requests SET document=json_set(document,'$.response.toolCalls[0].arguments.scope','both') WHERE id='model'", []).unwrap();
    let authorizer = DispatchAuthorizer::new(store, allow());
    assert!(
        authorizer
            .issue(operation, receipt, &CancellationToken::new())
            .await
            .is_err()
    );
}

#[tokio::test]
async fn dispatch_rejects_a_changed_snapshot_with_the_old_digest() {
    let fixture = Fixture::new();
    let (store, operation, receipt) = seed_sample(&fixture);
    let db = Connection::open(fixture.database()).unwrap();
    db.busy_timeout(Duration::from_secs(5)).unwrap();
    db.execute(
        "UPDATE runs SET document=json_set(document,'$.snapshot.toolLoading','changed') WHERE id=?",
        [RUN],
    )
    .unwrap();
    let authorizer = DispatchAuthorizer::new(store, allow());
    assert!(
        authorizer
            .issue(operation, receipt, &CancellationToken::new())
            .await
            .is_err()
    );
}

#[tokio::test]
#[ignore = "requires the approved file dispatch written by the frozen Go baseline"]
async fn frozen_go_file_dispatch_interop() {
    let path = PathBuf::from(std::env::var_os("ELYSIAN_TEST_MODEL_RUNTIME_GO_FILE").unwrap());
    let store = Arc::new(SqliteStore::open(&path).unwrap());
    let files = elysian_panel::files::Files::new(path.parent().unwrap(), path.parent().unwrap());
    let authorizer = DispatchAuthorizer::new(store.clone(), allow());
    let catalogs = Catalogs::new_with_files(
        Registry::new(authorizer.authority(), vec![]),
        Platform::new(Arc::new(SystemSource), path.parent().unwrap().into()),
        elysian_panel::tools::FileTools::from_dispatch(files.clone()),
    );
    let cancel = CancellationToken::new();
    let records = store
        .dispatch_records("go-file-operation")
        .unwrap()
        .unwrap();
    let receipt = CommitReceipt {
        watermark: records.watermark,
    };
    let first = authorizer
        .issue(records.operation.clone(), receipt, &cancel)
        .await
        .unwrap();
    let lease = catalogs
        .acquire(&first.catalog, cancel.clone())
        .await
        .unwrap();
    let handler = lease.lookup(&first.tool).unwrap();
    let read = handler
        .execute(first.ticket, first.arguments, cancel.clone())
        .await
        .unwrap();
    assert_eq!(
        read["root"],
        std::env::var("ELYSIAN_TEST_MODEL_RUNTIME_GO_ROOT").unwrap()
    );
    assert_eq!(
        read["path"],
        std::env::var("ELYSIAN_TEST_MODEL_RUNTIME_GO_PATH").unwrap()
    );
    assert_eq!(read["content"], include_str!("../../../compat/go-revision"));
    let revocable = store
        .dispatch_records("go-file-revocable-operation")
        .unwrap()
        .unwrap();
    let receipt = CommitReceipt {
        watermark: revocable.watermark,
    };
    let second = authorizer
        .issue(revocable.operation.clone(), receipt, &cancel)
        .await
        .unwrap();
    let db = Connection::open(path).unwrap();
    db.busy_timeout(Duration::from_secs(5)).unwrap();
    let changed = db.execute(
        "UPDATE session_authorizations SET state='revoked',document=json_set(document,'$.status','revoked','$.revokedAt',?1) WHERE id='go-remembered'",
        [AT],
    ).unwrap();
    assert_eq!(changed, 1);
    assert!(
        handler
            .execute(second.ticket, second.arguments, cancel.clone())
            .await
            .is_err()
    );
    assert!(
        authorizer
            .issue(revocable.operation, receipt, &cancel)
            .await
            .is_err()
    );
    lease.release().await.unwrap();
    catalogs.close().await.unwrap();
    files.close_transfers().await;
}
