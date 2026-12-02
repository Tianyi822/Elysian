use super::*;
use serde_json::{Value, json};
use std::{fs, os::unix::fs::DirBuilderExt};

struct Directory(PathBuf);

impl Directory {
    fn new() -> Self {
        let path =
            std::env::temp_dir().join(format!("ledger-{}", crate::random_id::uuid_v4().unwrap()));
        fs::DirBuilder::new().mode(0o700).create(&path).unwrap();
        Self(path)
    }
}

impl Drop for Directory {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn go_record_survives_restart_and_only_matching_evidence_removes_protection() {
    let dir = Directory::new();
    let request = "a".repeat(64);
    let id = task_records::id_for_request(DOMAIN, &request);
    let digest = "d".repeat(64);
    let instance = "b".repeat(64);
    let result = r#"{"nested":[1e0,9007199254740993],"remark":"原回执"}"#;
    let mut raw = json!({
        "id":id, "requestId":request, "target":"MySQL/8.0/tenant", "instanceId":instance,
        "instanceName":"server-name", "digest":digest, "state":"running", "stage":"creating-database",
        "updatedAt":"2026-12-01T00:00:00Z", "writes":[{"stage":"mysql-logical","instanceId":instance,
           "execId":"c".repeat(64)}], "laterGoField":{"retained":true},
        "result": "$RAW",
    }).to_string().replace("\"$RAW\"", result);
    let path = dir.0.join(format!("{id}.json"));
    task_records::write(&path, raw.as_bytes()).unwrap();
    let barrier = ProvisionBarrier::new(dir.0.clone());
    assert!(barrier.blocks(&instance, "renamed").unwrap());
    assert!(barrier.blocks("", "server-name").unwrap());
    assert!(!barrier.blocks("", "other-name").unwrap());
    raw = fs::read_to_string(&path).unwrap();
    assert!(raw.contains(result));
    let mut restarted: Value = serde_json::from_str(&raw).unwrap();
    assert_eq!(restarted["state"], "unknown");
    assert_eq!(restarted["errorCode"], "database-provision-interrupted");
    assert_eq!(restarted["stage"], "creating-database");
    assert_eq!(restarted["writes"][0]["execId"], "c".repeat(64));
    assert_eq!(restarted["laterGoField"]["retained"], true);

    restarted["resolution"] = json!({"id":"decision", "taskId":id,"requestId":request,
        "target":"MySQL/8.0/tenant", "digest":"wrong","decision":"confirmed-stopped",
        "evidence":"administrator-confirmed","effect":"no-change"});
    task_records::write(&path, restarted.to_string().as_bytes()).unwrap();
    assert!(barrier.blocks(&instance, "renamed").is_err());
    restarted["resolution"]["digest"] = digest.into();
    task_records::write(&path, restarted.to_string().as_bytes()).unwrap();
    assert!(!barrier.blocks(&instance, "renamed").unwrap());
}

#[test]
fn a_live_record_stays_running_until_its_execution_guard_exits() {
    let dir = Directory::new();
    let ledger = Arc::new(ProvisionBarrier::new(dir.0.clone()));
    let request = "c".repeat(64);
    let id = task_records::id_for_request(DOMAIN, &request);
    let candidate = Task::accepted(
        Identity {
            id: id.clone(),
            request_id: request,
            target: "Redis/7/cache".into(),
            digest: "a".repeat(64),
        },
        String::new(),
        "cache-name".into(),
    );
    let cancel = CancellationToken::new();
    let Admission::Accepted(active, task) = ledger.admit(candidate.clone(), &cancel).unwrap()
    else {
        panic!("admission did not create the original task");
    };
    assert!(ledger.blocks("", "cache-name").unwrap());
    assert_eq!(
        ledger.existing(&task.identity).unwrap().unwrap().state,
        State::Running
    );
    assert!(
        matches!(ledger.admit(candidate, &cancel).unwrap(), Admission::Existing(existing)
        if existing.state == State::Running && existing.identity.id == id)
    );
    active
        .write(Write {
            stage: "create-container".into(),
            instance_id: "f".repeat(64),
            finished: true,
            ..Write::default()
        })
        .unwrap();
    assert!(ledger.blocks(&"f".repeat(64), "different-name").unwrap());
    drop(active);
    assert_eq!(
        ledger.existing(&task.identity).unwrap().unwrap().state,
        State::Unknown
    );
    assert!(ledger.blocks(&"f".repeat(64), "").unwrap());
}

#[test]
fn cancellation_is_owned_and_preserves_existing_write_evidence() {
    let dir = Directory::new();
    let ledger = Arc::new(ProvisionBarrier::new(dir.0.clone()));
    let candidate = candidate("a");
    let expected = candidate.identity.reference(DOMAIN);
    let cancel = CancellationToken::new();
    let Admission::Accepted(active, _) = ledger.admit(candidate, &cancel).unwrap() else {
        panic!("部署未受理");
    };
    let write = Write {
        stage: "mysql-logical".into(),
        instance_id: "c".repeat(64),
        exec_id: "d".repeat(64),
        ..Write::default()
    };
    active.write(write.clone()).unwrap();
    let mut wrong = expected.clone();
    wrong.digest = "0".repeat(64);
    assert!(ledger.cancel(&wrong).is_err());
    assert!(active.check_running().is_ok());

    ledger.cancel(&expected).unwrap();
    assert!(ledger.inspect(&expected).unwrap().unwrap().cancel_requested);
    assert!(active.stage("new-stage").is_err());
    active
        .write(Write {
            finished: true,
            ..write
        })
        .unwrap();
    active
        .finish(Err(("", "database-provision-unknown", "未确认")))
        .unwrap();
    drop(active);
    let task = ledger.inspect(&expected).unwrap().unwrap();
    assert_eq!(task.state, State::Unknown);
    assert!(task.writes[0].finished && task.cancel_requested);
    assert!(ledger.blocks(&"c".repeat(64), "").unwrap());
}

#[test]
fn sealed_request_reuses_original_receipt_and_missing_ledger_is_not_evidence() {
    let dir = Directory::new();
    let path = dir.0.join("ledger");
    let ledger = Arc::new(ProvisionBarrier::new(path.clone()));
    let input = candidate("a");
    assert!(ledger.seal(input.clone()).is_err());
    ledger.initialize().unwrap();
    let sealed = ledger.seal(input.clone()).unwrap();
    assert_eq!(sealed.state, State::Failed);
    assert_eq!(sealed.effect, "not-dispatched");
    assert_eq!(sealed.stage, "not-accepted");
    assert!(
        matches!(ledger.admit(input, &CancellationToken::new()).unwrap(),
        Admission::Existing(task) if task.error_code == "database-provision-not-accepted")
    );
    fs::remove_file(path.join(format!("{}.json", sealed.identity.id))).unwrap();
    assert!(ledger.seal(candidate("b")).is_err());
}

#[test]
fn resolution_appends_evidence_and_preserves_immutable_receipt() {
    let dir = Directory::new();
    let ledger = Arc::new(ProvisionBarrier::new(dir.0.clone()));
    let candidate = candidate("a");
    let expected = candidate.identity.reference(DOMAIN);
    let Admission::Accepted(active, _) =
        ledger.admit(candidate, &CancellationToken::new()).unwrap()
    else {
        panic!("部署未受理");
    };
    active
        .finish(Err(("", "database-provision-unknown", "原回执")))
        .unwrap();
    drop(active);
    let unknown = ledger.inspect(&expected).unwrap().unwrap();
    let decision = Resolution {
        id: "verification".into(),
        task_id: expected.id,
        request_id: expected.request_id,
        target: expected.target,
        digest: expected.digest,
        decision: "confirmed-stopped".into(),
        evidence: "库及用户均未创建".into(),
        effect: String::new(),
    };
    let public = serde_json::to_value(unknown.public()).unwrap();
    ledger
        .publish_resolution(&unknown, decision.clone(), "no-change".into())
        .unwrap();
    ledger
        .publish_resolution(&unknown, decision.clone(), String::new())
        .unwrap();
    let updated = ledger.existing(&unknown.identity).unwrap().unwrap();
    assert_eq!(serde_json::to_value(updated.public()).unwrap(), public);
    assert_eq!(updated.resolution.unwrap().effect, "no-change");
    assert!(!ledger.blocks(&"c".repeat(64), "cache").unwrap());
    let mut different = decision;
    different.evidence.push('。');
    assert!(
        ledger
            .publish_resolution(&unknown, different, "no-change".into())
            .is_err()
    );
}

fn candidate(request_byte: &str) -> Task {
    let request_id = request_byte.repeat(64);
    Task::accepted(
        Identity {
            id: task_records::id_for_request(DOMAIN, &request_id),
            request_id,
            target: "Redis/7/cache".into(),
            digest: "f".repeat(64),
        },
        "c".repeat(64),
        "cache".into(),
    )
}
