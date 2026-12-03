use super::*;

pub(crate) fn accepted_workflow(db: &Connection, version: &str, driver: &str, final_step: bool) {
    let task_schema = r#"{"type":"object","required":["exact"]}"#;
    let mut step = json!({"id":"step","kind":driver,"capability":TOOL,
        "input":{"input":""},"outputSchemaJson":task_schema});
    if final_step {
        step["finish"] = json!({"step":{"stepId":"step","pointer":""}});
    } else {
        step["next"] = json!("next");
    }
    let graph = json!({"entry":"step","outputSchemaJson":"true","steps":[step,
        {"id":"next","kind":"approval","instruction":"确认","input":{"input":""},
          "outputSchemaJson":"true","finish":{"input":""}}
    ]});
    let v2 = version == "workflow/v2";
    let step_id = if v2 { "node" } else { "step" };
    let run = json!({"driver":driver,"workflowId":"workflow","workflowStepId":step_id,
        "workflowAttempt":1,"workflowOutputSchemaJson":task_schema,
        "scopeId":if v2 {"scope"} else {""},"nodeId":if v2 {"node"} else {""}});
    let workflow = json!({"id":"workflow","sessionId":"session","status":"waiting-task",
        "activeRunId":"run","currentStepId":step_id,"taskId":"task","inputJson":"{}",
        "definitionId":"definition","definitionRevision":1,"languageVersion":version,
        "readyAt":AT,"lastSeq":"0","revision":7,"snapshot":{},
        "limits":{"attempts":2,"activeMilliseconds":100000},"usage":{"resultBytes":4160,"calls":2}});
    let attempt = json!({"runId":"run","workflowId":"workflow","status":"waiting-task","stepId":step_id,
        "number":1,"scopeId":if v2 {"scope"} else {""},"nodeId":if v2 {"node"} else {""}});
    db.execute_batch(
        "UPDATE sessions SET active_workflow_id='workflow',document=json_set(document,'$.activeWorkflowId','workflow');
         UPDATE tasks SET document=json_object('kind','workflow','id','task','sessionId','session');
         UPDATE runs SET workflow_id='workflow',document=json_set(json_remove(document,
            '$.budgetPolicy','$.recoveryPolicy','$.report'),'$.limits.runResultBytes',8192);",
    ).unwrap();
    if driver == "operation" {
        db.execute_batch(
            "UPDATE operations SET model_request_id='',call_index=0,
            document=json_remove(document,'$.modelRequestId','$.modelCallId');
            UPDATE calls SET document=json_remove(document,'$.modelRequestId','$.modelCallId');",
        )
        .unwrap();
    }
    db.execute(
        "UPDATE runs SET document=json_patch(document,?)",
        [run.to_string()],
    )
    .unwrap();
    db.execute("INSERT INTO workflow_instances(id,request_id,canonical_input,session_id,state,ready_at,document)
        VALUES('workflow','workflow-request','{}','session','waiting-task',?1,?2)",
        params![AT,workflow.to_string()]).unwrap();
    db.execute(
        "INSERT INTO workflow_attempts(workflow_id,step_id,number,run_id,state,document)
        VALUES('workflow',?1,1,'run','waiting-task',?2)",
        params![step_id, attempt.to_string()],
    )
    .unwrap();
    if v2 {
        let scope = json!({"id":"scope","workflowId":"workflow","taskId":"task","status":"running",
            "currentStepId":"step","inputJson":"{}","body":graph});
        db.execute("INSERT INTO workflow_scopes(id,workflow_id,parent_node_id,task_id,ordinal,state,document)
            VALUES('scope','workflow','','task',0,'running',?)", [scope.to_string()]).unwrap();
        for (id, step_id, state, kind) in [
            ("node", "step", "waiting-task", driver),
            ("successor", "next", "pending", "approval"),
        ] {
            let node = json!({"id":id,"workflowId":"workflow","taskId":"task","scopeId":"scope",
                "stepId":step_id,"status":state,"kind":kind,"revision":4,"attempt":1,
                "runId":if id == "node" {"run"} else {""}});
            db.execute(
                "INSERT INTO workflow_nodes(id,workflow_id,scope_id,step_id,state,document)
                VALUES(?1,'workflow','scope',?2,?3,?4)",
                params![id, step_id, state, node.to_string()],
            )
            .unwrap();
        }
    } else {
        db.execute(
            "INSERT INTO workflow_definitions(id,revision,document) VALUES('definition',1,?)",
            [graph.to_string()],
        )
        .unwrap();
    }
}

#[test]
fn accepted_workflow_operation_settles_once_and_advances_its_frozen_graph() {
    let result = r#"{"exact":9007199254740993}"#;
    for version in ["workflow/v1", "workflow/v2"] {
        for final_step in [false, true] {
            let (mut db, reference) = waiting_fixture();
            accepted_workflow(&db, version, "operation", final_step);
            let expected = monitored_tasks(&db, AT).unwrap().pop().unwrap();
            let observed = task(&reference, TaskOutcome::Succeeded, result);
            let tx = db.transaction().unwrap();
            assert!(record_task_observation(&tx, &expected, Some(&observed), AT).unwrap());
            tx.rollback().unwrap();
            assert_eq!(read_fact(&db, "runs")["status"], "waiting-task");
            assert_eq!(read_fact(&db, "execution_barriers")["status"], "dispatched");
            assert_eq!(
                read_fact(&db, "workflow_instances")["usage"]["resultBytes"],
                4160
            );
            let tx = db.transaction().unwrap();
            assert!(record_task_observation(&tx, &expected, Some(&observed), AT).unwrap());
            tx.commit().unwrap();
            assert!(!record_task_observation(&db, &expected, Some(&observed), AT).unwrap());
            assert!(monitored_tasks(&db, AT).unwrap().is_empty());
            let run = read_fact(&db, "runs");
            assert_eq!(run["status"], "succeeded");
            assert_eq!(run["lastSeq"], "1");
            assert_eq!(run["workflowOutputCallId"], "call");
            let attempt = read_fact(&db, "workflow_attempts");
            assert_eq!(attempt["completionSource"], "execution");
            assert_eq!(attempt["outputCallId"], "call");
            assert_eq!(attempt["eventSeq"], "1");
            let workflow = read_fact(&db, "workflow_instances");
            assert_eq!(workflow["usage"]["resultBytes"], 64 + result.len());
            assert_eq!(
                workflow["status"],
                if final_step { "succeeded" } else { "ready" }
            );
            let session = read_fact(&db, "sessions");
            assert!(session.get("activeRunId").is_none());
            if final_step {
                assert_eq!(workflow["outputJson"], result);
                assert!(session.get("activeWorkflowId").is_none());
            } else {
                assert_eq!(session["activeWorkflowId"], "workflow");
            }
            if version == "workflow/v2" {
                let scope = read_fact(&db, "workflow_scopes");
                assert_eq!(
                    scope["status"],
                    if final_step { "succeeded" } else { "ready" }
                );
                let state: String = db
                    .query_row(
                        "SELECT state FROM workflow_nodes WHERE id='successor'",
                        [],
                        |row| row.get(0),
                    )
                    .unwrap();
                assert_eq!(state, if final_step { "skipped" } else { "ready" });
            }
            assert_eq!(read_fact(&db, "resource_leases")["state"], "released");
        }
    }
}

#[test]
fn accepted_workflow_preserves_an_unknown_or_rejected_operation_and_its_gate() {
    for version in ["workflow/v1", "workflow/v2"] {
        for mode in ["unknown", "invalid-output", "failed"] {
            let (db, reference) = waiting_fixture();
            accepted_workflow(&db, version, "operation", true);
            let expected = monitored_tasks(&db, AT).unwrap().pop().unwrap();
            let failure = Failure::new("fixture-failure", "域任务受理后未能完成");
            let (outcome, state, reason) = match mode {
                "unknown" => (
                    TaskOutcome::Unknown(failure),
                    "interrupted",
                    "outcome-unknown",
                ),
                "failed" => (TaskOutcome::Failed(failure), "failed", "domain-task-failed"),
                _ => (TaskOutcome::Succeeded, "failed", "invalid-workflow-output"),
            };
            assert!(
                record_task_observation(&db, &expected, Some(&task(&reference, outcome, "{}")), AT)
                    .unwrap()
            );
            let workflow = read_fact(&db, "workflow_instances");
            assert_eq!(workflow["status"], "recovery-required");
            if version == "workflow/v2" {
                assert_eq!(workflow["gateClosed"], true);
            }
            let run = read_fact(&db, "runs");
            assert_eq!(run["status"], state);
            assert_eq!(run["endReason"], reason);
            assert_eq!(read_fact(&db, "workflow_attempts")["status"], state);
            assert_eq!(
                read_fact(&db, "execution_barriers")["status"],
                if mode == "unknown" {
                    "unknown"
                } else {
                    "confirmed"
                }
            );
            if mode == "unknown" {
                assert_eq!(read_fact(&db, "resource_leases")["state"], "unknown");
                let late = task(&reference, TaskOutcome::Succeeded, r#"{"exact":4}"#);
                assert!(!record_task_observation(&db, &expected, Some(&late), AT).unwrap());
                assert_eq!(read_fact(&db, "resource_leases")["state"], "released");
                assert_eq!(read_fact(&db, "runs")["status"], "interrupted");
                assert_eq!(
                    read_fact(&db, "workflow_instances")["status"],
                    "recovery-required"
                );
            }
        }
    }
}

#[test]
fn accepted_workflow_agent_keeps_its_cursor_and_frozen_run_identity() {
    for version in ["workflow/v1", "workflow/v2"] {
        for paused in ["", "cancelled", "maintenance"] {
            let (db, reference) = waiting_fixture();
            accepted_workflow(&db, version, "agent", true);
            if paused == "cancelled" {
                db.execute_batch("UPDATE runs SET document=json_set(document,'$.cancelRequestedAt','2026-12-01T00:00:00Z')").unwrap();
            } else if paused == "maintenance" {
                super::super::super::workflow_recovery::recover(&db, AT, true).unwrap();
            }
            let observed = task(&reference, TaskOutcome::Succeeded, r#"{"exact":4}"#);
            let expected = monitored_tasks(&db, AT).unwrap().pop().unwrap();
            assert_eq!(
                record_task_observation(&db, &expected, Some(&observed), AT).unwrap(),
                paused.is_empty()
            );
            let run = read_fact(&db, "runs");
            assert_eq!(run["id"], "run");
            assert_eq!(read_fact(&db, "execution_barriers")["status"], "confirmed");
            if paused.is_empty() {
                assert_eq!(run["status"], "queued");
                assert_eq!(run["resume"], json!({"responseId":"model","callIndex":2}));
                assert_eq!(read_fact(&db, "workflow_attempts")["status"], "queued");
                assert_eq!(read_fact(&db, "workflow_instances")["status"], "queued");
            } else {
                assert!(run.get("resume").is_none());
                assert_ne!(run["status"], "queued");
            }
        }
    }
}
