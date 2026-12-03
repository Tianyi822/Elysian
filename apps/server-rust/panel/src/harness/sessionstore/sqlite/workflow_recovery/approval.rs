use super::{
    Flow, V2, attempt_state, bound_node_state, chat, event, fail_tree, read, read_run, refresh,
    release_session, retirement, terminal, update_node,
};
use crate::harness::{
    sessionstore::sqlite::{approvals, history},
    state::{batch::reject, tool_execution::Approval},
};
use rusqlite::{Connection, OptionalExtension, params};
use serde::Deserialize;
use serde_json::{json, value::RawValue};
use std::io;

#[derive(Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct Binding {
    workflow_id: String,
    workflow_step_id: String,
    workflow_attempt: i64,
    scope_id: String,
    node_id: String,
}

pub(in crate::harness::sessionstore::sqlite) fn decide(
    db: &Connection,
    approval: &Approval,
    raw: &RawValue,
    decision: &str,
    at: &str,
) -> io::Result<Option<Box<RawValue>>> {
    let workflow: Option<String> = db
        .query_row(
            "SELECT r.workflow_id FROM runs r JOIN approvals a ON a.run_id=r.id
             WHERE a.id=?1 AND r.id=?2 AND r.workflow_id<>''",
            params![approval.id, approval.run_id],
            |r| r.get(0),
        )
        .optional()
        .map_err(io::Error::other)?;
    let Some(workflow) = workflow else {
        return Ok(None);
    };
    let run = read_run(db, &approval.run_id)?;
    let flow = read(db, &workflow, &json!({}))?;
    let binding: Binding = serde_json::from_str(raw.get())?;
    check_binding(db, &run, &flow, approval, &binding)?;
    if decision == "approved" {
        let limits: Option<i64> = db
            .query_row(
                "SELECT document->>'$.limits.queueCapacity' FROM runs WHERE id=?",
                [&run.id],
                |r| r.get(0),
            )
            .map_err(io::Error::other)?;
        if history::queued_count(db)? as i64 >= limits.unwrap_or(0) {
            return Err(reject(429, "queue-full", "任务队列已满，审批保持待处理"));
        }
    }
    let result =
        approvals::transition(db, &approval.id, "pending", decision, Some((decision, at)))?;
    let seq = retirement::next_sequence(&run.last_seq)?;
    chat::recovery::event(
        db,
        &run.id,
        seq,
        &format!("approval/{decision}"),
        at,
        Some(json!({"approvalId":approval.id})),
    )?;
    if decision == "approved" {
        db.execute(
            "UPDATE runs SET state='queued',document=json_set(document,
            '$.status','queued','$.phase','queued','$.lastSeq',?2) WHERE id=?1",
            params![run.id, seq.to_string()],
        )
        .map_err(io::Error::other)?;
        sync_run(db, &run, &flow, "queued", at)?;
    } else {
        deny(db, &run, &flow, seq, at)?;
    }
    Ok(Some(result))
}

fn check_binding(
    db: &Connection,
    run: &retirement::InterruptedRun,
    flow: &Flow,
    approval: &Approval,
    binding: &Binding,
) -> io::Result<()> {
    let waiting: bool = db
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM runs r
        JOIN sessions s ON s.id=r.session_id AND s.active_workflow_id=r.workflow_id
        WHERE r.id=?1 AND r.workflow_id=?2 AND r.session_id=?3 AND r.state='waiting-approval'
          AND r.document->>'$.status'=r.state AND COALESCE(r.document->>'$.cancelRequestedAt','')=''
          AND NOT EXISTS(SELECT 1 FROM context_exclusions x WHERE (x.kind='run' AND x.id=r.id)
            OR (x.kind='workflow' AND x.id=r.workflow_id)))",
            params![run.id, flow.id, flow.session_id],
            |r| r.get(0),
        )
        .map_err(io::Error::other)?;
    let conflict = || reject(409, "run-state-conflict", "运行已不在审批等待状态");
    if !waiting
        || run.workflow_id != flow.id
        || run.session_id != flow.session_id
        || terminal(&flow.status)
        || !flow.cancel_requested_at.is_empty()
    {
        return Err(conflict());
    }

    let v2 = flow.language_version == V2;
    if v2 {
        if bound_node_state(db, run)? != "waiting-approval" {
            return Err(conflict());
        }
    } else if flow.active_run_id != run.id || flow.current_step_id != run.workflow_step_id {
        return Err(conflict());
    }
    let gate = approval.kind == "workflow-gate";
    let step = if gate && v2 {
        db.query_row(
            "SELECT step_id FROM workflow_nodes WHERE id=?",
            [&run.workflow_step_id],
            |r| r.get(0),
        )
        .map_err(io::Error::other)?
    } else {
        run.workflow_step_id.clone()
    };
    let matches: bool = db.query_row("SELECT EXISTS(SELECT 1 FROM workflow_attempts a
        JOIN approvals p ON p.run_id=a.run_id AND p.id=?3
        LEFT JOIN operations o ON o.id=p.operation_id AND o.run_id=a.run_id
        LEFT JOIN workflow_nodes n ON n.id=a.step_id AND n.workflow_id=a.workflow_id
        WHERE a.workflow_id=?1 AND a.run_id=?2 AND a.step_id=?4 AND a.state='waiting-approval'
          AND (?5=0 OR a.number=?5)
          AND (?6='' OR ?6=n.scope_id) AND (?7='' OR ?7=n.id)
          AND ((?8 AND p.operation_id IS NULL AND ?9='') OR (NOT ?8 AND o.id=?9
             AND o.state IN ('waiting-approval','waiting-resource') AND o.document->>'$.approvalId'=p.id)))",
        params![flow.id,run.id,approval.id,run.workflow_step_id,binding.workflow_attempt,
            binding.scope_id,binding.node_id,gate,approval.operation_id], |r| r.get(0)).map_err(io::Error::other)?;
    if !matches
        || (!binding.workflow_id.is_empty() && binding.workflow_id != flow.id)
        || (!binding.workflow_step_id.is_empty() && binding.workflow_step_id != step)
        || (gate && !empty_operation(&approval.operation))
    {
        return Err(reject(
            409,
            "approval-invalid",
            "审批与历史工作流步骤身份不符",
        ));
    }
    Ok(())
}

// Historical gates omit the operation fields and have a NULL SQL foreign key.
pub(super) fn empty_operation(operation: &RawValue) -> bool {
    if operation.get() == "null" {
        return true;
    }
    serde_json::from_str::<serde_json::Value>(operation.get()).is_ok_and(|value| {
        value.is_object()
            && ["id", "runId", "dispatchId", "callId", "approvalId"]
                .into_iter()
                .all(|key| {
                    value
                        .get(key)
                        .is_none_or(|field| field.as_str() == Some(""))
                })
    })
}

pub(super) fn sync_run(
    db: &Connection,
    run: &retirement::InterruptedRun,
    flow: &Flow,
    status: &str,
    at: &str,
) -> io::Result<()> {
    attempt_state(db, run, status, None)?;
    if flow.language_version == V2 {
        update_node(db, &run.workflow_step_id, status, None, None)?;
        refresh(db, flow, at)?;
    } else if flow.status != status {
        event(
            db,
            &flow.id,
            json!({"status":status}),
            &format!("workflow/{status}"),
            "",
            at,
        )?;
    }
    Ok(())
}

fn deny(
    db: &Connection,
    run: &retirement::InterruptedRun,
    flow: &Flow,
    seq: i64,
    at: &str,
) -> io::Result<()> {
    const CODE: &str = "approval-denied";
    const MESSAGE: &str = "操作者拒绝本次操作，运行已结束";
    let failure = json!({"code":CODE,"message":MESSAGE});
    db.execute(
        "UPDATE runs SET state='failed',ended_at=?2,document=json_set(json_remove(document,'$.wait'),
        '$.status','failed','$.endedAt',?2,'$.endReason',?3,'$.memoryStatus','stale',
        '$.error',json(?4),'$.lastSeq',?5) WHERE id=?1",
        params![run.id, at, CODE, failure.to_string(), seq.to_string()],
    )
    .map_err(io::Error::other)?;
    retirement::release_waiters(db, &run.id, at)?;
    chat::interrupt_models(db, &run.id, at)?;
    attempt_state(db, run, "failed", Some((at, seq)))?;
    if flow.language_version == V2 {
        update_node(
            db,
            &run.workflow_step_id,
            "recovery-required",
            Some(&failure),
            Some(at),
        )?;
        if !flow.gate_closed {
            return fail_tree(db, flow, CODE, MESSAGE, at);
        }
        event(
            db,
            &flow.id,
            json!({}),
            "workflow/node-failed",
            &format!("{}:{CODE}", run.workflow_step_id),
            at,
        )?;
    } else {
        event(
            db,
            &flow.id,
            json!({"status":"failed","error":failure,"endedAt":at}),
            "workflow/failed",
            MESSAGE,
            at,
        )?;
    }
    release_session(db, &read(db, &flow.id, &json!({}))?, at)
}
