use super::*;
use crate::harness::sessionstore::{ReadView, SessionStore, sqlite::SqliteStore};
use std::{fs, path::PathBuf};
use tokio_util::sync::CancellationToken;

mod composites;

const AT: &str = "2026-12-02T00:00:00Z";

struct Scratch(PathBuf);

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn seed(db: &Connection, version: &str, status: &str, budget: i64) {
    let flow = if version.is_empty() { "" } else { "flow" };
    db.execute("INSERT INTO sessions(id,last_activity_at,active_run_id,active_workflow_id,document) VALUES('session',?1,'run',?2,?3)",
        params![AT, flow, json!({"id":"session","lastSeq":"0","lastActivityAt":AT,"activeRunId":"run","activeWorkflowId":flow}).to_string()]).unwrap();
    db.execute("INSERT INTO tasks(id,request_id,input,session_id,document) VALUES('task','req','{}','session',?1)",
        [json!({"id":"task","kind":"agent","sessionId":"session"}).to_string()]).unwrap();
    let mut run = json!({"id":"run","taskId":"task","status":status,"sessionId":"session","lastSeq":"0","phase":"inference"});
    if flow.is_empty() {
        run["budgetPolicy"] = json!("resource-budget/v2");
        run["recoveryPolicy"] = json!("evidence-recovery/v2");
        run["driverVersion"] = json!("v2");
    } else {
        run["workflowId"] = json!(flow);
        run["workflowStepId"] = json!("node");
        run["workflowActiveReserved"] = json!(7);
    }
    db.execute(
        "INSERT INTO runs(id,task_id,state,created_at,document,session_id,workflow_id,request_id)
        VALUES('run','task',?1,?2,?3,'session',?4,'req')",
        params![status, AT, run.to_string(), flow],
    )
    .unwrap();
    if flow.is_empty() {
        return;
    }
    let instance = json!({"id":flow,"sessionId":"session","status":status,"lastSeq":"0","activeRunId":"run",
        "currentStepId":"node","revision":1,"languageVersion":version,
        "usage":{"activeMilliseconds":3,"reservedMilliseconds":7},"limits":{"activeMilliseconds":budget}});
    db.execute("INSERT INTO workflow_instances(id,request_id,canonical_input,session_id,state,ready_at,document)
        VALUES('flow','flow-req','{}','session',?1,?2,?3)", params![status,AT,instance.to_string()]).unwrap();
    db.execute(
        "INSERT INTO workflow_attempts(workflow_id,step_id,number,run_id,state,document)
        VALUES('flow','step',1,'run',?1,json_object('status',?1,'immutable',9007199254740993))",
        [status],
    )
    .unwrap();
    db.execute(
        "INSERT INTO approvals(id,run_id,state,expires_at,document)
        VALUES('approval','run','approved',?1,json_object('id','approval','runId','run',
            'workflowId','flow','status','approved','decision','approved'))",
        [AT],
    )
    .unwrap();
    if version == V2 {
        db.execute_batch("INSERT INTO workflow_scopes(id,workflow_id,parent_node_id,task_id,ordinal,state,document)
            VALUES('scope','flow','','task',0,'ready',json_object('body',json_object('steps',json_array(json_object('id','step')))));
            INSERT INTO workflow_nodes(id,workflow_id,scope_id,step_id,state,document)
            SELECT 'node','flow','scope','step',state,json_object('id','node','status',state,'revision',1,'runId','run','taskId','task') FROM runs;
            INSERT INTO workflow_nodes(id,workflow_id,scope_id,step_id,state,document)
            VALUES ('next','flow','scope','branch','ready',json_object('id','next','status','ready','revision',1));").unwrap();
    }
}

#[tokio::test]
async fn expired_legacy_approval_is_replicated_without_releasing_unknown_work() {
    for version in ["workflow/v1", V2] {
        let scratch =
            Scratch(nix::unistd::mkdtemp(&std::env::temp_dir().join("ely-flow.XXXXXXXX")).unwrap());
        let path = scratch.0.join("harness.sqlite");
        let store = SqliteStore::open(&path).unwrap();
        let db = Connection::open(&path).unwrap();
        db.busy_timeout(std::time::Duration::from_secs(5)).unwrap();
        let tx = db.unchecked_transaction().unwrap();
        seed(&tx, version, "waiting-approval", 100);
        tx.execute_batch(
            "INSERT INTO resource_leases(id,run_id,state,document) VALUES
             ('unknown','run','unknown','{}'), ('waiting','run','waiting','{}');
             INSERT INTO approvals(id,run_id,state,expires_at,document)
             VALUES('future','run','pending','2030-01-01T00:00:00Z',json_object(
                 'id','future','runId','run','status','pending'));",
        )
        .unwrap();
        tx.commit().unwrap();
        let cancel = CancellationToken::new();
        let result = store
            .update(&cancel, &mut |tx| {
                assert_eq!(tx.expire_approvals(AT)?, 1);
                assert_eq!(tx.expire_approvals(AT)?, 0);
                Ok(())
            })
            .unwrap();
        store
            .await_replicated(result.watermark, &cancel)
            .await
            .unwrap();
        let approval = fact(&db, "SELECT document FROM approvals WHERE id='approval'");
        assert_eq!(approval["status"], "expired");
        assert_eq!(approval["decision"], "approved");
        assert_eq!(approval["decidedAt"], AT);
        assert_eq!(
            count(&db, "SELECT COUNT(*) FROM approvals WHERE state='pending'"),
            1
        );
        let run = fact(&db, "SELECT document FROM runs");
        assert_eq!(run["status"], "recovery-required");
        assert_eq!(run["endReason"], "approval-expired");
        assert_eq!(run["lastSeq"], "1");
        let attempt = fact(&db, "SELECT document FROM workflow_attempts");
        assert_eq!(attempt["status"], "recovery-required");
        assert_eq!(attempt["immutable"], 9_007_199_254_740_993_i64);
        assert_eq!(
            fact(&db, "SELECT document FROM run_events")["data"],
            json!({"approvalId":"approval"})
        );
        let flow = fact(&db, "SELECT document FROM workflow_instances");
        assert_eq!(flow["error"]["code"], "approval-expired");
        if version == V2 {
            assert_eq!(flow["status"], "ready");
            assert!(flow.get("activeRunId").is_none());
            assert_eq!(
                fact(&db, "SELECT document FROM workflow_nodes WHERE id='node'")["status"],
                "recovery-required"
            );
        } else {
            assert_eq!(flow["status"], "recovery-required");
            assert_eq!(flow["activeRunId"], "run");
        }
        assert_eq!(
            count(
                &db,
                "SELECT COUNT(*) FROM sessions WHERE active_workflow_id='flow'"
            ),
            1
        );
        assert_eq!(
            count(
                &db,
                "SELECT COUNT(*) FROM resource_leases WHERE id='unknown' AND state='unknown'"
            ),
            1
        );
        assert_eq!(
            count(
                &db,
                "SELECT COUNT(*) FROM resource_leases WHERE id='waiting' AND state='released'"
            ),
            1
        );
    }
}

fn db() -> Connection {
    let db = Connection::open_in_memory().unwrap();
    db.execute_batch(include_str!(concat!(
        env!("OUT_DIR"),
        "/harness-schema.sql"
    )))
    .unwrap();
    db
}

fn fact(db: &Connection, sql: &str) -> Value {
    let row: String = db.query_row(sql, [], |r| r.get(0)).unwrap();
    serde_json::from_str(&row).unwrap()
}

fn count(db: &Connection, sql: &str) -> i64 {
    db.query_row(sql, [], |r| r.get(0)).unwrap()
}

#[test]
fn maintenance_freezes_v1_and_v2_once_and_settles_time() {
    for version in ["workflow/v1", V2] {
        let db = db();
        seed(&db, version, "waiting-approval", 11);
        recover(&db, AT, true).unwrap();
        recover(&db, AT, true).unwrap();
        assert_eq!(count(&db, "SELECT COUNT(*) FROM workflow_events"), 1);
        let flow = fact(&db, "SELECT document FROM workflow_instances");
        assert_eq!(
            flow["usage"],
            json!({"activeMilliseconds":10,"reservedMilliseconds":0})
        );
        assert_eq!(flow["error"]["code"], MAINTENANCE);
        let run = fact(&db, "SELECT document FROM runs");
        assert_eq!(run["workflowFrozenFrom"], "waiting-approval");
        assert_eq!(run["activeMilliseconds"], 7);
        assert_eq!(run["status"], "recovery-required");
        assert_eq!(
            fact(&db, "SELECT document FROM approvals")["status"],
            "revoked"
        );
        if version == V2 {
            assert_eq!(flow["gateClosed"], true);
            assert_eq!(flow["currentStepId"], "next");
            assert!(flow.get("activeRunId").is_none());
            assert_eq!(
                count(
                    &db,
                    "SELECT COUNT(*) FROM workflow_nodes WHERE state='recovery-required' AND document->>'$.revision'=2"
                ),
                2
            );
        }
        recover(&db, AT, false).unwrap();
        assert_eq!(count(&db, "SELECT COUNT(*) FROM workflow_events"), 1);
    }
}

#[test]
fn exhausted_budget_closes_the_workflow_without_releasing_unknown_work() {
    let db = db();
    seed(&db, V2, "waiting-task", 10);
    db.execute_batch(
        "INSERT INTO resource_leases(id,run_id,state,document) VALUES
         ('unknown','run','unknown','{}'), ('waiting','run','waiting','{}');",
    )
    .unwrap();
    recover(&db, AT, true).unwrap();
    assert_eq!(
        fact(&db, "SELECT document FROM workflow_instances")["error"]["code"],
        BUDGET
    );
    assert_eq!(
        fact(&db, "SELECT document FROM workflow_attempts")["immutable"],
        9_007_199_254_740_993_i64
    );
    assert_eq!(
        count(
            &db,
            "SELECT COUNT(*) FROM resource_leases WHERE state='unknown'"
        ),
        1
    );
    assert_eq!(
        count(
            &db,
            "SELECT COUNT(*) FROM resource_leases WHERE state='released'"
        ),
        1
    );
    assert_eq!(
        count(
            &db,
            "SELECT COUNT(*) FROM sessions WHERE active_workflow_id='' AND active_run_id=''"
        ),
        1
    );
}

#[tokio::test]
async fn restart_interrupts_workflow_and_replicates_unknown_dispatch_facts() {
    let scratch =
        Scratch(nix::unistd::mkdtemp(&std::env::temp_dir().join("ely-flow.XXXXXXXX")).unwrap());
    let path = scratch.0.join("harness.sqlite");
    let store = SqliteStore::open(&path).unwrap();
    let db = Connection::open(&path).unwrap();
    db.busy_timeout(std::time::Duration::from_secs(5)).unwrap();
    let tx = db.unchecked_transaction().unwrap();
    seed(&tx, V2, "running", 100);
    seed_operation(&tx);
    tx.commit().unwrap();
    let cancel = CancellationToken::new();
    let result = store
        .update(&cancel, &mut |tx| tx.recover_at_start(AT, false))
        .unwrap();
    store
        .await_replicated(result.watermark, &cancel)
        .await
        .unwrap();
    assert_eq!(
        count(&db, "SELECT COUNT(*) FROM operations WHERE state='unknown'"),
        1
    );
    assert_eq!(
        count(
            &db,
            "SELECT COUNT(*) FROM execution_barriers WHERE state='unknown'"
        ),
        1
    );
    assert_eq!(
        fact(&db, "SELECT document FROM runs")["endReason"],
        "panel-restarted"
    );
    assert_eq!(
        fact(&db, "SELECT document FROM workflow_instances")["gateClosed"],
        true
    );
    assert_eq!(
        fact(&db, "SELECT document FROM workflow_nodes WHERE id='node'")["error"]["code"],
        "panel-restarted"
    );
}

fn seed_operation(db: &Connection) {
    db.execute_batch(
        "INSERT INTO operations(id,run_id,model_request_id,call_index,state,document)
        VALUES('op','run','model',1,'dispatched',json_object('id','op','status','dispatched',
           'dispatchedAt','2026-12-01T00:00:00Z','capability',json_object('name','example')));",
    )
    .unwrap();
}

#[test]
fn compatible_go_policy_checkpoint_resumes_only_with_the_original_protection() {
    let db = db();
    seed(&db, "", "running", 0);
    seed_operation(&db);
    chat::recover_at_start(&db, AT, true).unwrap();
    chat::recover_at_start(&db, AT, true).unwrap();
    let frozen = fact(&db, "SELECT document FROM runs");
    assert_eq!(
        frozen["policyCheckpoint"],
        json!({"status":"running","phase":"inference"})
    );
    assert_eq!(frozen["policyFrozen"], true);
    assert_eq!(frozen["lastSeq"], "1");
    chat::recover_at_start(&db, AT, false).unwrap();
    let restored = fact(&db, "SELECT document FROM runs");
    assert!(restored.get("policyFrozen").is_none());
    assert_eq!(restored["status"], "waiting-recovery");
    assert_eq!(restored["lastSeq"], "3");
    assert_eq!(
        count(
            &db,
            "SELECT COUNT(*) FROM execution_barriers WHERE state='unknown'"
        ),
        1
    );
    assert_eq!(
        count(
            &db,
            "SELECT COUNT(*) FROM run_events WHERE document->>'$.type'='recovery/policy-restored'"
        ),
        1
    );
}

fn seed_control(db: &Connection, version: &str, step: Value, successors: Vec<Value>) {
    // Control fixtures charge wall time even when an emulated test process is descheduled.
    seed(db, version, "queued", 30_000);
    db.execute_batch("DELETE FROM approvals;
        UPDATE tasks SET document=json_set(document,'$.kind','workflow');
        UPDATE runs SET document=json_set(json_remove(document,'$.workflowActiveReserved'),
          '$.driver','workflow-control','$.input','{}','$.workflowAttempt',1,
          '$.limits.queueCapacity',2,'$.snapshot',json_object('digest','frozen','environment',json('{}')));
        UPDATE workflow_instances SET document=json_set(document,
          '$.definitionId','definition','$.definitionRevision',1,'$.inputJson','{\"n\":9007199254740993}',
          '$.usage.reservedMilliseconds',0,'$.snapshot',json_object('digest','frozen','environment',json('{}')));
        UPDATE workflow_attempts SET document=json_set(document,'$.inputJson','{}');").unwrap();
    let steps: Vec<_> = std::iter::once(step).chain(successors).collect();
    let graph = json!({"steps":steps,"outputSchemaJson":"true"});
    if version == V2 {
        db.execute_batch("UPDATE runs SET document=json_set(document,'$.scopeId','scope','$.nodeId','node');
           UPDATE workflow_attempts SET step_id='node';
           UPDATE workflow_nodes SET state='pending',document=json_set(document,'$.status','pending')
             WHERE id='next';").unwrap();
        db.execute("UPDATE workflow_scopes SET state='running', document=json_object('id','scope',
            'taskId','task','inputJson','{\"n\":9007199254740993}','status','running','currentStepId','step',
            'body',json(?))", [graph.to_string()]).unwrap();
    } else {
        db.execute_batch(
            "UPDATE runs SET document=json_set(document,'$.workflowStepId','step');
            UPDATE workflow_instances SET document=json_set(document,'$.currentStepId','step');",
        )
        .unwrap();
        db.execute(
            "INSERT INTO workflow_definitions(id,revision,document) VALUES('definition',1,?)",
            [graph.to_string()],
        )
        .unwrap();
    }
}

fn gate_step() -> Value {
    json!({"id":"step","kind":"approval","instruction":"确认 <范围> & 保留精确数值",
        "input":{"object":{}},"outputSchemaJson":"true",
        "finish":{"object":{"a":{"step":{"stepId":"step","pointer":"/approved"}},"n":{"input":"/n"}}}})
}

fn seed_ready_control(db: &Connection, version: &str, step: Value, successors: Vec<Value>) {
    let kind = step["kind"].as_str().unwrap().to_owned();
    seed_control(db, version, step, successors);
    db.execute_batch(r#"DELETE FROM workflow_attempts;
        DELETE FROM runs;
        UPDATE sessions SET last_seq=7, active_run_id='',
            document=json_set(json_remove(document,'$.activeRunId'),'$.lastSeq','7');
        INSERT INTO working_memories(task_id,revision,document) VALUES('task',3,'{}');
        UPDATE workflow_instances SET state='ready',document=json_set(
            json_remove(document,'$.activeRunId'),'$.status','ready','$.taskId','task',
            '$.limits.activeMilliseconds',100000,'$.limits.attempts',2,
            '$.model',json_object('provider','openai','contextTokens',16384,'outputTokens',4096),
            '$.snapshot',json('{"loadingBudget":{"estimator":"local-text/v1","skillIndexTokens":2048,
                "toolDefinitionTokens":8192,"skillBodyTokens":16384},"toolLoading":"on-demand/v2",
                "environment":{},"tools":[],"digest":"instance-frozen"}'));"#).unwrap();
    if version == V2 {
        db.execute("UPDATE workflow_scopes SET state='ready',document=json_set(document,'$.status','ready')
            WHERE id='scope'", []).unwrap();
        db.execute("UPDATE workflow_nodes SET state='ready',document=json_set(json_remove(document,'$.runId'),
            '$.kind',?1,'$.workflowId','flow','$.scopeId','scope','$.stepId','step','$.status','ready','$.attempt',0)
            WHERE id='node'", [&kind]).unwrap();
        db.execute("UPDATE workflow_nodes SET document=json_set(document,'$.workflowId','flow',
            '$.scopeId','scope','$.stepId','branch','$.kind','approval','$.taskId','task','$.attempt',0)
            WHERE id='next'", []).unwrap();
    }
}

#[tokio::test]
async fn ready_control_restarts_between_condition_promotion_and_successor_approval() {
    use crate::harness::state::batch::BatchLimits;

    for version in ["workflow/v1", V2] {
        let scratch =
            Scratch(nix::unistd::mkdtemp(&std::env::temp_dir().join("ely-flow.XXXXXXXX")).unwrap());
        let path = scratch.0.join("harness.sqlite");
        let store = SqliteStore::open(&path).unwrap();
        let db = Connection::open(&path).unwrap();
        db.busy_timeout(std::time::Duration::from_secs(5)).unwrap();
        let tx = db.unchecked_transaction().unwrap();
        let condition = json!({"id":"step","kind":"condition",
            "input":{"object":{"n":{"input":"/n"}}},"outputSchemaJson":"true",
            "condition":{"op":"gt","left":{"input":"/n"},"right":{"literalJson":"9007199254740992"}},
            "then":"branch","else":"unused"});
        let branch = json!({"id":"branch","kind":"approval","instruction":"继续",
            "input":{"object":{"condition":{"step":{"stepId":"step","pointer":"/matched"}}}},
            "outputSchemaJson":"true","finish":{"input":""}});
        seed_ready_control(&tx, version, condition, vec![branch]);
        tx.commit().unwrap();
        let stop = CancellationToken::new();
        let limits = BatchLimits {
            queue_capacity: 1,
            ..BatchLimits::default()
        };
        let job = store.next_workflow_promotion(1).unwrap().unwrap();
        assert_eq!(store.next_workflow_promotion(0).unwrap(), None);

        let rollback = store.update(&stop, &mut |tx| {
            assert!(tx.promote_workflow(&job, limits, AT)?);
            Err(io::Error::other("simulated write abort"))
        });
        assert!(matches!(
            rollback,
            Err(crate::harness::sessionstore::UpdateError::NotCommitted(_))
        ));
        assert_eq!(count(&db, "SELECT COUNT(*) FROM runs"), 0);
        assert_eq!(
            store.next_workflow_promotion(1).unwrap().as_ref(),
            Some(&job)
        );

        let accepted = store
            .update(&stop, &mut |tx| {
                assert!(tx.promote_workflow(&job, limits, AT)?);
                assert!(!tx.promote_workflow(&job, limits, AT)?);
                Ok(())
            })
            .unwrap();
        store
            .await_replicated(accepted.watermark, &stop)
            .await
            .unwrap();
        let run = fact(&db, "SELECT document FROM runs");
        assert_eq!(run["historySeq"], "7");
        assert_eq!(run["initialMemoryRevision"], 3);
        assert_eq!(run["usage"], json!({"calls":0,"resultBytes":0}));
        assert_eq!(run["input"], r#"{"n":9007199254740993}"#);
        assert_eq!(
            run["snapshot"]["loadingBudget"]["toolDefinitionTokens"],
            1536
        );
        assert_ne!(run["snapshot"]["digest"], "instance-frozen");
        if version == V2 {
            let attempt = fact(&db, "SELECT document FROM workflow_attempts");
            assert_eq!(attempt["expectedRevision"], 2);
            assert_eq!(
                fact(&db, "SELECT document FROM workflow_nodes WHERE id='node'")["revision"],
                3
            );
        }

        drop(store);
        let store = SqliteStore::open(&path).unwrap();
        let accepted = store
            .update(&stop, &mut |tx| {
                tx.recover_at_start(AT, false)?;
                let first = tx.next_workflow_control()?.unwrap();
                assert!(tx.step_workflow_control(&first, AT)?);
                let next = tx.next_workflow_promotion(1)?.unwrap();
                assert!(tx.promote_workflow(&next, limits, AT)?);
                let second = tx.next_workflow_control()?.unwrap();
                assert_ne!(first, second);
                assert!(tx.step_workflow_control(&second, AT)?);
                Ok(())
            })
            .unwrap();
        store
            .await_replicated(accepted.watermark, &stop)
            .await
            .unwrap();
        let gate = fact(&db, "SELECT document FROM approvals");
        assert_eq!(gate["inputJson"], r#"{"condition":true}"#);
        let accepted = store
            .update(&stop, &mut |tx| {
                tx.decide_approval(gate["id"].as_str().unwrap(), "approved", AT)?;
                let run = tx.next_workflow_control()?.unwrap();
                assert!(tx.step_workflow_control(&run, AT)?);
                Ok(())
            })
            .unwrap();
        store
            .await_replicated(accepted.watermark, &stop)
            .await
            .unwrap();
        let flow = fact(&db, "SELECT document FROM workflow_instances");
        assert_eq!(flow["status"], "succeeded");
        assert_eq!(flow["outputJson"], r#"{"n":9007199254740993}"#);
        assert_eq!(
            count(
                &db,
                "SELECT COUNT(*) FROM workflow_attempts WHERE state='succeeded'"
            ),
            2
        );
        assert!(store.next_workflow_promotion(1).unwrap().is_none());
    }
}

#[test]
fn ready_control_keeps_binding_failure_without_an_approval_or_dispatch() {
    use crate::harness::state::batch::BatchLimits;

    for version in ["workflow/v1", V2] {
        let db = db();
        let mut gate = gate_step();
        gate["input"] = json!({"input":"/missing"});
        seed_ready_control(&db, version, gate, vec![]);
        let job = scheduler::next(&db, 1).unwrap().unwrap();
        let tx = db.unchecked_transaction().unwrap();
        assert!(
            !scheduler::promote(
                &tx,
                &job,
                BatchLimits {
                    queue_capacity: 0,
                    ..BatchLimits::default()
                },
                AT
            )
            .unwrap()
        );
        assert!(scheduler::promote(&tx, &job, BatchLimits::default(), AT).unwrap());
        tx.commit().unwrap();
        assert_eq!(
            fact(&db, "SELECT document FROM runs")["endReason"],
            "workflow-binding"
        );
        assert_eq!(
            fact(&db, "SELECT document FROM workflow_attempts")["status"],
            "failed"
        );
        assert_eq!(
            fact(&db, "SELECT document FROM workflow_instances")["status"],
            "recovery-required"
        );
        assert_eq!(
            count(
                &db,
                "SELECT (SELECT COUNT(*) FROM approvals) + (SELECT COUNT(*) FROM operations)"
            ),
            0
        );
        assert!(control::next(&db).unwrap().is_none());
        assert!(scheduler::next(&db, 1).unwrap().is_none());
    }
}

#[tokio::test]
async fn workflow_control_consumes_frozen_go_gate_and_replicates_success_once() {
    for version in ["workflow/v1", V2] {
        let scratch =
            Scratch(nix::unistd::mkdtemp(&std::env::temp_dir().join("ely-flow.XXXXXXXX")).unwrap());
        let path = scratch.0.join("harness.sqlite");
        let store = SqliteStore::open(&path).unwrap();
        let db = Connection::open(&path).unwrap();
        db.busy_timeout(std::time::Duration::from_secs(5)).unwrap();
        let tx = db.unchecked_transaction().unwrap();
        seed_control(&tx, version, gate_step(), vec![]);
        tx.commit().unwrap();
        let cancel = CancellationToken::new();
        assert_eq!(
            store.next_workflow_control().unwrap().as_deref(),
            Some("run")
        );
        let result = store
            .update(&cancel, &mut |tx| {
                assert!(tx.step_workflow_control("run", AT)?);
                assert!(!tx.step_workflow_control("run", AT)?);
                Ok(())
            })
            .unwrap();
        store
            .await_replicated(result.watermark, &cancel)
            .await
            .unwrap();
        assert_eq!(
            count(
                &db,
                "SELECT COUNT(*) FROM runs WHERE state='waiting-approval'"
            ),
            1
        );
        let gate = fact(&db, "SELECT document FROM approvals");
        assert_eq!(gate["workflowStepId"], "step");
        assert_eq!(
            gate["contentDigest"],
            "4bb346160133119284d65d7466acb3d307c284c3e462e4418dc7053e8c11c020"
        );
        assert_eq!(gate["expiresAt"], "2026-12-03T00:00:00Z");
        let id = gate["id"].as_str().unwrap();
        assert!(gate.get("operation").is_none());
        assert!(gate.get("operationId").is_none());
        if version == V2 {
            db.execute("UPDATE approvals SET document=json_set(document,'$.operation',
                json_object('id','','runId','','callId','','capability',json_object('name',''))) WHERE id=?",[id]).unwrap();
        }
        let result = store
            .update(&cancel, &mut |tx| {
                let a = tx.decide_approval(id, "approved", AT)?;
                assert_eq!(a.get(), tx.decide_approval(id, "approved", AT)?.get());
                assert!(tx.decide_approval(id, "denied", AT).is_err());
                assert!(tx.step_workflow_control("run", AT)?);
                assert!(!tx.step_workflow_control("run", AT)?);
                Ok(())
            })
            .unwrap();
        store
            .await_replicated(result.watermark, &cancel)
            .await
            .unwrap();
        assert_eq!(
            fact(&db, "SELECT document FROM approvals")["status"],
            "consumed"
        );
        assert_eq!(
            fact(&db, "SELECT document FROM workflow_instances")["outputJson"],
            r#"{"a":true,"n":9007199254740993}"#
        );
        assert_eq!(
            fact(&db, "SELECT document FROM workflow_attempts")["completionSource"],
            "execution"
        );
        assert_eq!(
            count(
                &db,
                "SELECT COUNT(*) FROM run_events WHERE document->>'$.type'='run/succeeded'"
            ),
            1
        );
        assert_eq!(
            count(
                &db,
                "SELECT COUNT(*) FROM sessions WHERE active_workflow_id='' AND active_run_id=''"
            ),
            1
        );
    }
}

#[test]
fn workflow_control_selects_fixed_condition_successor_and_preserves_unknown_work() {
    for version in ["workflow/v1", V2] {
        let db = db();
        let step = json!({"id":"step","kind":"condition","input":{"object":{}},"outputSchemaJson":"true",
            "condition":{"op":"gt","left":{"input":"/n"},"right":{"literalJson":"9007199254740992"}},
            "then":"branch","else":"unused"});
        let branch = json!({"id":"branch","kind":"approval","input":{"object":{}},"outputSchemaJson":"true"});
        seed_control(&db, version, step, vec![branch]);
        db.execute("INSERT INTO resource_leases(id,run_id,state,document) VALUES('unknown','run','unknown','{}')",[]).unwrap();
        assert!(control::next(&db).unwrap().is_none());
        assert!(!control::step(&db, "run", AT).unwrap());
        db.execute("UPDATE resource_leases SET state='released'", [])
            .unwrap();
        let tx = db.unchecked_transaction().unwrap();
        assert!(control::step(&tx, "run", AT).unwrap());
        tx.commit().unwrap();
        assert_eq!(
            fact(&db, "SELECT document FROM runs")["workflowNext"],
            "branch"
        );
        let flow = fact(&db, "SELECT document FROM workflow_instances");
        assert_eq!(flow["status"], "ready");
        if version == V2 {
            assert_eq!(
                count(
                    &db,
                    "SELECT COUNT(*) FROM workflow_nodes WHERE step_id='branch' AND state='ready'"
                ),
                1
            );
        } else {
            assert_eq!(flow["currentStepId"], "branch");
        }
    }
}

#[test]
fn approval_tampering_and_denial_cannot_advance_old_workflows() {
    for version in ["workflow/v1", V2] {
        for action in ["tampered", "denied", "queue-full", "rolled-back", "expired"] {
            let db = db();
            seed_control(&db, version, gate_step(), vec![]);
            let tx = db.unchecked_transaction().unwrap();
            control::step(&tx, "run", AT).unwrap();
            tx.commit().unwrap();
            let gate = fact(&db, "SELECT document FROM approvals");
            let id = gate["id"].as_str().unwrap();
            let tx = db.unchecked_transaction().unwrap();
            match action {
                "tampered" => {
                    super::super::approvals::decide(&tx, id, "approved", AT).unwrap();
                    tx.execute("UPDATE approvals SET document=json_set(document,'$.contentDigest','changed')",[]).unwrap();
                    control::step(&tx, "run", AT).unwrap();
                    tx.commit().unwrap();
                    assert_eq!(
                        fact(&db, "SELECT document FROM runs")["endReason"],
                        "approval-invalid"
                    );
                    assert_eq!(
                        fact(&db, "SELECT document FROM approvals")["status"],
                        "approved"
                    );
                }
                "denied" => {
                    super::super::approvals::decide(&tx, id, "denied", AT).unwrap();
                    tx.commit().unwrap();
                    assert_eq!(
                        fact(&db, "SELECT document FROM workflow_instances")["status"],
                        "failed"
                    );
                    assert_eq!(
                        fact(&db, "SELECT document FROM workflow_attempts")["status"],
                        "failed"
                    );
                    assert!(control::next(&db).unwrap().is_none());
                }
                "queue-full" => {
                    tx.execute(
                        "UPDATE runs SET document=json_set(document,'$.limits.queueCapacity',0)",
                        [],
                    )
                    .unwrap();
                    assert!(super::super::approvals::decide(&tx, id, "approved", AT).is_err());
                    tx.commit().unwrap();
                    assert_eq!(
                        fact(&db, "SELECT document FROM approvals")["status"],
                        "pending"
                    );
                }
                "expired" => {
                    assert!(
                        super::super::approvals::decide(
                            &tx,
                            id,
                            "approved",
                            "2026-12-03T00:00:00Z"
                        )
                        .is_err()
                    );
                    tx.commit().unwrap();
                    assert_eq!(
                        fact(&db, "SELECT document FROM approvals")["status"],
                        "pending"
                    );
                }
                _ => {
                    super::super::approvals::decide(&tx, id, "approved", AT).unwrap();
                    tx.rollback().unwrap();
                    assert_eq!(
                        fact(&db, "SELECT document FROM approvals")["status"],
                        "pending"
                    );
                    assert_eq!(
                        fact(&db, "SELECT document FROM runs")["status"],
                        "waiting-approval"
                    );
                    assert_eq!(
                        count(
                            &db,
                            "SELECT COUNT(*) FROM run_events WHERE document->>'$.type'='approval/approved'"
                        ),
                        0
                    );
                }
            }
        }
    }
}

#[test]
fn workflow_json_validates_all_conditions_before_short_circuiting() {
    let data = evaluation::Data::new(
        r#"{"a/b":{"~key":[null]},"n":9007199254740993}"#,
        Default::default(),
    )
    .unwrap();
    assert!(
        data.condition(
            r#"{"op":"eq","left":{"input":"/n"},"right":{"literalJson":"900719925474099300e-2"}}"#
        )
        .unwrap()
    );
    assert!(data.condition(r#"{"op":"lt","left":{"literalJson":"-1.5e999999999"},"right":{"literalJson":"-1.2e999999999"}}"#).unwrap());
    assert!(
        data.condition(r#"{"op":"exists","left":{"input":"/a~1b/~0key/0"}}"#)
            .unwrap()
    );
    assert!(
        !data
            .condition(r#"{"op":"exists","left":{"input":"/a~1b/~0key/00"}}"#)
            .unwrap()
    );
    assert!(
        data.condition(
            r#"{"op":"or","children":[{"op":"exists","left":{"input":""}},
       {"op":"exists","left":{"input":"/missing/~2"}}]}"#
        )
        .is_err()
    );
    assert!(
        data.condition(
            r#"{"op":"or","children":[{"op":"exists","left":{"input":""}},
       {"op":"exists","left":{"step":{"stepId":"unreached","pointer":""}}}]}"#
        )
        .unwrap()
    );
    assert!(
        data.binding(r#"{"literalJson":"{\"a\":1,\"a\":2}"}"#)
            .is_err()
    );
    let large = format!(r#"{{"text":"{}"}}"#, "a".repeat(135_000));
    let data = evaluation::Data::new(&large, Default::default()).unwrap();
    assert!(
        data.binding(r#"{"array":[{"input":"/text"},{"input":"/text"}]}"#)
            .is_err()
    );
}

#[test]
fn denying_v2_gate_requests_running_sibling_cancellation_and_holds_unknown_lease() {
    let db = db();
    seed_control(&db, V2, gate_step(), vec![]);
    let tx = db.unchecked_transaction().unwrap();
    control::step(&tx, "run", AT).unwrap();
    tx.execute_batch(
        "INSERT INTO runs(id,task_id,state,created_at,document,session_id,workflow_id,request_id,run_number)
         SELECT 'sibling',task_id,'running',created_at,json_set(document,'$.id','sibling',
           '$.status','running','$.lastSeq','0','$.workflowStepId','next','$.nodeId','next'),
           session_id,workflow_id,'sibling-request',2 FROM runs WHERE id='run';
         UPDATE workflow_nodes SET state='running',document=json_set(document,
           '$.status','running','$.runId','sibling') WHERE id='next';
         INSERT INTO workflow_attempts(workflow_id,step_id,number,run_id,state,document)
           VALUES('flow','next',1,'sibling','running',json_object('status','running'));
         INSERT INTO resource_leases(id,run_id,state,document) VALUES('unknown','sibling','unknown','{}');",
    ).unwrap();
    let gate = fact(&tx, "SELECT document FROM approvals");
    super::super::approvals::decide(&tx, gate["id"].as_str().unwrap(), "denied", AT).unwrap();
    tx.commit().unwrap();
    assert_eq!(
        fact(&db, "SELECT document FROM workflow_instances")["status"],
        "failed"
    );
    assert_eq!(
        fact(&db, "SELECT document FROM runs WHERE id='sibling'")["cancelRequestedAt"],
        AT
    );
    assert_eq!(
        count(
            &db,
            "SELECT COUNT(*) FROM runs WHERE id='sibling' AND state='running'"
        ),
        1
    );
    assert_eq!(
        count(
            &db,
            "SELECT COUNT(*) FROM resource_leases WHERE state='unknown'"
        ),
        1
    );
    assert_eq!(
        count(
            &db,
            "SELECT COUNT(*) FROM sessions WHERE active_workflow_id='flow' AND active_run_id='sibling'"
        ),
        1
    );
}

#[test]
fn control_waits_for_workflow_activity_reservations_and_fails_at_exhaustion() {
    let db = db();
    seed_control(&db, "workflow/v1", gate_step(), vec![]);
    db.execute("UPDATE workflow_instances SET document=json_set(document,'$.usage.reservedMilliseconds',97,'$.limits.activeMilliseconds',100)", []).unwrap();
    assert!(control::next(&db).unwrap().is_none());
    assert!(!control::step(&db, "run", AT).unwrap());
    let tx = db.unchecked_transaction().unwrap();
    tx.execute("UPDATE workflow_instances SET document=json_set(document,'$.usage.activeMilliseconds',100)", []).unwrap();
    assert!(control::step(&tx, "run", AT).unwrap());
    tx.commit().unwrap();
    assert_eq!(
        fact(&db, "SELECT document FROM runs")["endReason"],
        "workflow-budget"
    );
    assert_eq!(
        fact(&db, "SELECT document FROM workflow_instances")["status"],
        "failed"
    );
}
