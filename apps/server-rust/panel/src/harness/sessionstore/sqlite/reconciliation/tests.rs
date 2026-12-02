use super::*;
use crate::harness::{
    reconciliation::{DOMAIN, TaskObservation, TaskOutcome},
    state::batch_execution::{ExecutionEvidence, Failure},
};
use crate::task_records::id_for_request;

const AT: &str = "2026-12-01T00:00:00Z";
const RECEIPT: &str = r#"{"status":"unknown","result":{"exact":9007199254740993,"raw":1e-1}}"#;
const EVIDENCE: &str = "域任务已经停止并核对实际状态";

fn fixture(task_id: bool) -> (Connection, Reference) {
    let db = Connection::open_in_memory().unwrap();
    db.execute_batch(include_str!(concat!(
        env!("OUT_DIR"),
        "/harness-schema.sql"
    )))
    .unwrap();
    let reference = seed(&db, task_id);
    (db, reference)
}

pub(crate) fn seed(db: &Connection, task_id: bool) -> Reference {
    db.execute_batch(
        "INSERT INTO tasks(id,request_id,input,document) VALUES('task','request','{}','{}');
         INSERT INTO runs(id,task_id,state,created_at,document,request_id)
         VALUES('run','task','failed','2026-12-01', 
              '{\"id\":\"run\",\"status\":\"failed\",\"lastSeq\":\"0\",\"report\":{\"fact\":9007199254740993}}','request');",
    ).unwrap();
    let mut reference = Reference {
        domain: DOMAIN.into(),
        id: String::new(),
        request_id: "a".repeat(64),
        target: "Redis/7/cache".into(),
        digest: crate::tools::digest(
            format!(
                r#"{{"engine":"Redis","version":"7","database":"cache","requestId":"{}"}}"#,
                "a".repeat(64),
            )
            .as_bytes(),
        ),
    };
    if task_id {
        reference.id = id_for_request(DOMAIN, &reference.request_id);
    }
    let operation = json!({
        "id":"op", "runId":"run", "status":"unknown", "dispatchId":"dispatch",
        "argumentsJson": format!(r#"{{"engine":"Redis","version":"7","database":"cache","requestId":"{}"}}"#, reference.request_id),
        "capability":{"source":"builtin","name":TOOL,
            "catalogDigest":"f42f36fde5198a06f50b12216e339eb3b7c411bfd61c4518d5d52006c018d91a",
            "metadata":{"version":"1","async":true,"taskDomain":DOMAIN}},
        "task":reference
    });
    db.execute(
        "INSERT INTO operations(id,run_id,model_request_id,call_index,state,document)
         VALUES('op','run','model',1,'unknown',?)",
        [operation.to_string()],
    )
    .unwrap();
    db.execute(
        "INSERT INTO execution_barriers(id,operation_id,run_id,state,document)
         VALUES('barrier','op','run','unknown',?)", [json!({"id":"barrier","operationId":"op","runId":"run","status":"unknown","createdAt":AT}).to_string()],
    ).unwrap();
    db.execute(
        "INSERT INTO resource_leases(id,run_id,operation_id,state,document)
         VALUES('lease','run','op','unknown','{\"state\":\"unknown\"}')",
        [],
    )
    .unwrap();
    db.execute(
        "INSERT INTO calls(id,run_id,step_index,state,document) VALUES('call','run',0,'unknown',?)",
        [RECEIPT],
    )
    .unwrap();
    reference
}

#[test]
fn intent_survives_rollback_of_confirmation_and_receipt_stays_original() {
    let (mut db, reference) = fixture(true);
    let tx = db.transaction().unwrap();
    let action = begin(&tx, "barrier", "confirmed-stopped", EVIDENCE)
        .unwrap()
        .action
        .unwrap();
    let (intent, _) = action;
    assert_eq!(intent.task.id, reference.id);
    tx.commit().unwrap();
    assert!(begin(&db, "barrier", "confirmed-stopped", "其他证据").is_err());

    let tx = db.transaction().unwrap();
    finish(&tx, &intent, AT).unwrap();
    tx.rollback().unwrap();
    let state: String = db
        .query_row("SELECT state FROM resource_leases", [], |r| r.get(0))
        .unwrap();
    assert_eq!(state, "unknown");
    assert_eq!(records(&db, "barrier").unwrap().barrier.status, "unknown");

    let tx = db.transaction().unwrap();
    let saved = finish(&tx, &intent, AT).unwrap();
    tx.commit().unwrap();
    assert_eq!(
        serde_json::from_str::<Value>(saved.get()).unwrap()["status"],
        "reconciled"
    );
    assert!(
        begin(&db, "barrier", "confirmed-stopped", EVIDENCE)
            .unwrap()
            .action
            .is_none()
    );
    assert_eq!(finish(&db, &intent, AT).unwrap().get(), saved.get());
    let (state, receipt, report, events): (String, String, String, i64) = db
        .query_row(
            "SELECT state,(SELECT document FROM calls),(SELECT document->'$.report' FROM runs),
         (SELECT count(*) FROM run_events WHERE document->>'$.type'='recovery/reconciled')
         FROM resource_leases",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )
        .unwrap();
    assert_eq!(state, "released");
    assert_eq!(receipt, RECEIPT);
    assert_eq!(report, r#"{"fact":9007199254740993}"#);
    assert_eq!(events, 1);
    let outbox: i64 = db.query_row(
        "SELECT COUNT(*) FROM agent_record_outbox WHERE fact_type='execution_barriers' AND action='update'",
        [], |row| row.get(0),
    ).unwrap();
    assert_eq!(outbox, 2);
}

#[test]
fn synchronous_website_write_releases_protection_after_admin_evidence() {
    let (mut db, _) = fixture(true);
    let descriptors: Vec<&RawValue> =
        serde_json::from_str(include_str!("../../../../tools/website-catalog.json")).unwrap();
    let descriptor = descriptors
        .iter()
        .find(|raw| serde_json::from_str::<Value>(raw.get()).unwrap()["name"] == "website_remove")
        .unwrap();
    let mut capability: Value = serde_json::from_str(descriptor.get()).unwrap();
    capability["source"] = "builtin".into();
    capability["catalogDigest"] = crate::tools::digest(descriptor.get().as_bytes()).into();
    let operation = json!({
        "id":"op","runId":"run","status":"unknown","dispatchId":"dispatch","callId":"call",
        "argumentsJson":r#"{"id":"site-one"}"#,"capability":capability
    });
    db.execute(
        "UPDATE operations SET document=?1 WHERE id='op'",
        [operation.to_string()],
    )
    .unwrap();
    db.execute("UPDATE calls SET document=json_set(document,'$.operationId','op','$.reservedResultBytes',256)", []).unwrap();
    let tx = db.transaction().unwrap();
    let reviewed = begin(&tx, "barrier", "confirmed-completed", EVIDENCE).unwrap();
    assert!(reviewed.action.is_none());
    assert_eq!(
        serde_json::from_str::<Value>(reviewed.barrier.get()).unwrap()["status"],
        "reconciled"
    );
    tx.rollback().unwrap();
    assert_eq!(records(&db, "barrier").unwrap().barrier.status, "unknown");
    let tx = db.transaction().unwrap();
    begin(&tx, "barrier", "confirmed-completed", EVIDENCE).unwrap();
    tx.commit().unwrap();
    assert!(begin(&db, "barrier", "confirmed-stopped", EVIDENCE).is_err());
    let (lease, facts, reservation): (String, i64, Option<i64>) = db
        .query_row(
            "SELECT (SELECT state FROM resource_leases),c.document->>'$.result.exact',
           c.document->>'$.reservedResultBytes' FROM calls c WHERE id='call'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .unwrap();
    assert_eq!(
        (lease.as_str(), facts, reservation),
        ("released", 9007199254740993, None)
    );
}

#[test]
fn unknown_dispatch_requires_durable_verification_before_binding() {
    let (mut db, mut reference) = fixture(false);
    assert!(begin(&db, "barrier", "confirmed-stopped", EVIDENCE).is_err());
    let tx = db.transaction().unwrap();
    let intent = begin_verification(&tx, "run", "op", AT, AT).unwrap();
    tx.commit().unwrap();
    assert_eq!(
        serde_json::from_str::<Value>(intent.get()).unwrap()["recovery"]["status"],
        "verifying"
    );
    reference.id = id_for_request(DOMAIN, &reference.request_id);
    let mut wrong = reference.clone();
    wrong.request_id = "d".repeat(64);
    assert!(bind_verified_task(&db, &intent, &wrong).is_err());
    bind_verified_task(&db, &intent, &reference).unwrap();
    bind_verified_task(&db, &intent, &reference).unwrap();
    assert_eq!(
        records(&db, "barrier").unwrap().operation.task.unwrap().id,
        reference.id
    );
    assert!(begin(&db, "barrier", "confirmed-stopped", EVIDENCE).is_ok());
}

pub(crate) fn seed_waiting_receipt(db: &Connection) -> Reference {
    let reference = seed(db, true);
    db.execute_batch("UPDATE tasks SET session_id='session',document=json_object('kind','agent');
        INSERT INTO sessions(id,active_run_id,last_activity_at,document)
         VALUES('session','run','2026-12-01',json_object('id','session','activeRunId','run'));
        UPDATE runs SET session_id='session',state='waiting-task',document=json_set(document,
          '$.status','waiting-task','$.phase','waiting-task','$.sessionId','session','$.taskId','task',
          '$.driverVersion','v2','$.budgetPolicy','resource-budget/v2','$.recoveryPolicy','evidence-recovery/v2',
          '$.usage',json_object('resultBytes',0),'$.limits',json_object('resultBytes',4096));
        UPDATE operations SET state='waiting-task',document=json_set(document,'$.status','waiting-task',
          '$.callId','call','$.modelRequestId','model','$.modelCallId','proposal');
        UPDATE execution_barriers SET state='dispatched',document=json_set(document,'$.status','dispatched');
        UPDATE resource_leases SET state='held',document=json_set(document,'$.state','held');
        UPDATE calls SET state='running',document=json_object('id','call','runId','run','modelRequestId','model',
           'operationId','op','status','running','tool','database_provision','modelCallId','proposal','reservedResultBytes',4096);")
        .unwrap();
    let model = json!({"id":"model","runId":"run","purpose":"inference","status":"succeeded","endedAt":AT,
    "eventSeq":"0","response":{"finishReason":"tool_calls","toolCalls":[
        {"id":"first","name":"database_instances","arguments":{}},
        {"id":"proposal","name":"database_provision","arguments":{}},
        {"id":"last","name":"database_instances","arguments":{}}
    ]}});
    db.execute(
        "INSERT INTO model_requests(id,run_id,request_index,state,document)
        VALUES('model','run',0,'succeeded',?)",
        [model.to_string()],
    )
    .unwrap();
    reference
}

fn waiting_fixture() -> (Connection, Reference) {
    let db = Connection::open_in_memory().unwrap();
    db.execute_batch(include_str!(concat!(
        env!("OUT_DIR"),
        "/harness-schema.sql"
    )))
    .unwrap();
    let reference = seed_waiting_receipt(&db);
    (db, reference)
}

fn read_fact(db: &Connection, table: &str) -> Value {
    let raw: String = db
        .query_row(&format!("SELECT document FROM {table}"), [], |row| {
            row.get(0)
        })
        .unwrap();
    serde_json::from_str(&raw).unwrap()
}

fn operation_document(db: &Connection) -> Box<RawValue> {
    RawValue::from_string(
        db.query_row("SELECT document FROM operations", [], |row| row.get(0))
            .unwrap(),
    )
    .unwrap()
}

fn task(reference: &Reference, outcome: TaskOutcome, receipt: &str) -> TaskObservation {
    TaskObservation {
        reference: reference.clone(),
        outcome,
        receipt: Some(RawValue::from_string(receipt.into()).unwrap()),
        progress: None,
    }
}

#[test]
fn async_receipt_is_atomic_after_restart_and_duplicate_observations_are_noops() {
    let (mut db, reference) = waiting_fixture();
    db.execute_batch(
        "UPDATE runs SET state='running',document=json_set(document,'$.status','running');",
    )
    .unwrap();
    super::super::chat::recover_at_start(&db, AT).unwrap();
    let op = operation_document(&db);
    assert_eq!(read_fact(&db, "runs")["status"], "waiting-recovery");
    assert_eq!(read_fact(&db, "calls")["status"], "interrupted");
    let receipt = r#"{"state":"succeeded","result":{"exact":9007199254740993}}"#;
    let observation = task(&reference, TaskOutcome::Succeeded, receipt);
    let tx = db.transaction().unwrap();
    assert!(record_task_observation(&tx, &op, Some(&observation), AT).unwrap());
    tx.rollback().unwrap();
    assert_eq!(read_fact(&db, "resource_leases")["state"], "held");
    assert_eq!(read_fact(&db, "execution_barriers")["status"], "dispatched");
    let tx = db.transaction().unwrap();
    assert!(record_task_observation(&tx, &op, Some(&observation), AT).unwrap());
    tx.commit().unwrap();
    assert!(!record_task_observation(&db, &op, Some(&observation), AT).unwrap());
    assert!(monitored_tasks(&db, AT).unwrap().is_empty());
    let run = read_fact(&db, "runs");
    assert_eq!(run["status"], "queued");
    assert_eq!(run["resume"], json!({"responseId":"model","callIndex":2}));
    assert_eq!(run["usage"]["resultBytes"], receipt.len());
    let call = read_fact(&db, "calls");
    assert_eq!(call["status"], "succeeded");
    assert!(
        call["modelContent"]
            .as_str()
            .unwrap()
            .contains("9007199254740993")
    );
    assert_eq!(read_fact(&db, "resource_leases")["state"], "released");
    assert_eq!(read_fact(&db, "execution_barriers")["status"], "confirmed");
    use crate::harness::state::chat_context::replay;
    let model = serde_json::from_value(read_fact(&db, "model_requests")).unwrap();
    let calls: Vec<_> = serde_json::from_value(json!([
        {"modelRequestId":"model","modelCallId":"first","status":"succeeded"},call
    ]))
    .unwrap();
    let reply = replay(
        &serde_json::from_value(run).unwrap(),
        Some(&model),
        &calls,
        false,
    )
    .unwrap()
    .unwrap();
    assert_eq!(reply.start_index, 2);
    assert_eq!(reply.tool_calls[2].id, "last");
    let (events, outbox): (i64, i64) = db.query_row("SELECT
        (SELECT count(*) FROM run_events WHERE document->>'$.type'='call/finished'),
        (SELECT count(*) FROM agent_record_outbox WHERE fact_type='run_events' AND document->>'$.type'='call/finished')",
        [], |row| Ok((row.get(0)?,row.get(1)?))).unwrap();
    assert_eq!((events, outbox), (1, 1));
}

#[test]
fn unavailable_status_waits_then_protects_and_success_can_settle_a_cancelled_run() {
    let (db, reference) = waiting_fixture();
    let op = operation_document(&db);
    assert!(!record_task_observation(&db, &op, None, AT).unwrap());
    assert_eq!(read_fact(&db, "operations")["taskObservationFailedAt"], AT);
    assert!(!record_task_observation(&db, &op, None, "2026-12-01T00:00:29Z").unwrap());
    assert_eq!(read_fact(&db, "operations")["status"], "waiting-task");
    assert!(!record_task_observation(&db, &op, None, "2026-12-01T00:00:30Z").unwrap());
    assert_eq!(read_fact(&db, "runs")["status"], "waiting-recovery");
    assert_eq!(
        read_fact(&db, "calls")["error"]["code"],
        "task-observation-unavailable"
    );
    assert_eq!(read_fact(&db, "resource_leases")["state"], "unknown");
    assert_eq!(read_fact(&db, "runs")["usage"]["resultBytes"], 4);
    assert!(
        monitored_tasks(&db, "2026-12-01T00:00:31Z")
            .unwrap()
            .is_empty()
    );
    let op = monitored_tasks(&db, "2026-12-01T00:00:32Z")
        .unwrap()
        .pop()
        .unwrap();
    db.execute_batch(
        "UPDATE runs SET state='cancelled',document=json_set(document,'$.status','cancelled',
        '$.cancelRequestedAt','2026-12-01T00:00:31Z');",
    )
    .unwrap();
    let receipt = r#"{"state":"failed","effect":"partial"}"#;
    let mut failure = Failure::new("database-deploy-failed", "已创建实例，建库失败");
    failure.evidence = Some(Box::new(ExecutionEvidence {
        execution: "finished".into(),
        changes: "confirmed".into(),
        recovery: "correct".into(),
        ..Default::default()
    }));
    let observation = task(&reference, TaskOutcome::Failed(failure), receipt);
    let original = read_fact(&db, "calls")["modelContent"].clone();
    assert!(
        !record_task_observation(&db, &op, Some(&observation), "2026-12-01T00:00:32Z").unwrap()
    );
    let run = read_fact(&db, "runs");
    assert_eq!(run["status"], "cancelled");
    assert_eq!(run["report"], json!({"fact":9007199254740993_i64}));
    assert_eq!(run["usage"]["resultBytes"], receipt.len());
    let call = read_fact(&db, "calls");
    assert_eq!(call["error"]["code"], "database-deploy-failed");
    assert_eq!(call["evidence"]["changes"], "confirmed");
    assert_eq!(call["modelContent"], original);
    assert_eq!(read_fact(&db, "resource_leases")["state"], "released");
}

#[test]
fn changed_identity_and_existing_review_cannot_release_protection() {
    let (db, reference) = waiting_fixture();
    let op = operation_document(&db);
    let mut wrong = reference.clone();
    wrong.digest = "5".repeat(64);
    let stale = task(&wrong, TaskOutcome::Succeeded, "{}");
    assert!(!record_task_observation(&db, &op, Some(&stale), AT).unwrap());
    assert_eq!(read_fact(&db, "resource_leases")["state"], "held");
    let outcome = TaskOutcome::Unknown(Failure::new("database-provision-unknown", "结果待核实"));
    let unknown = task(&reference, outcome, r#"{"state":"unknown"}"#);
    assert!(!record_task_observation(&db, &op, Some(&unknown), AT).unwrap());
    let op = operation_document(&db);
    assert!(!record_task_observation(&db, &op, Some(&unknown), "2026-12-01T00:00:02Z").unwrap());
    let events: i64 = db
        .query_row(
            "SELECT count(*) FROM run_events WHERE document->>'$.type'='call/finished'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(events, 1);
    let saved = begin(&db, "barrier", "confirmed-stopped", EVIDENCE).unwrap();
    let confirmed = task(
        &reference,
        TaskOutcome::Succeeded,
        r#"{"state":"succeeded"}"#,
    );
    assert!(!record_task_observation(&db, &op, Some(&confirmed), AT).unwrap());
    assert!(
        monitored_tasks(&db, "2026-12-01T00:01:00Z")
            .unwrap()
            .is_empty()
    );
    assert_eq!(read_fact(&db, "resource_leases")["state"], "unknown");
    assert_eq!(
        records(&db, "barrier").unwrap().document.get(),
        saved.barrier.get()
    );
}
