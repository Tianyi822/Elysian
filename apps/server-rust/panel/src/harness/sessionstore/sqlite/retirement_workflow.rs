use super::{
    invalid,
    retirement::{InterruptedRun, MESSAGE, next_sequence},
};
use rusqlite::{Connection, params};
use serde::Deserialize;
use serde_json::{Value, json};
use std::io;

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct Flow {
    pub(super) id: String,
    pub(super) session_id: String,
    pub(super) status: String,
    last_seq: String,
    #[serde(default)]
    pub(super) language_version: String,
    #[serde(default)]
    pub(super) active_run_id: String,
    #[serde(default)]
    pub(super) current_step_id: String,
    #[serde(default)]
    pub(super) cancel_requested_at: String,
    #[serde(default)]
    pub(super) gate_closed: bool,
    pub(super) error: Option<Value>,
}

pub(super) fn read(tx: &Connection, id: &str, patch: &Value) -> io::Result<Flow> {
    let raw: String = tx
        .query_row(
            "SELECT json_patch(document,?1) FROM workflow_instances WHERE id=?2",
            params![patch.to_string(), id],
            |r| r.get(0),
        )
        .map_err(io::Error::other)?;
    let flow: Flow = serde_json::from_str(&raw)?;
    if flow.id != id {
        return Err(invalid("旧工作流编号不匹配"));
    }
    Ok(flow)
}

pub(super) fn event(
    tx: &Connection,
    id: &str,
    patch: Value,
    kind: &str,
    detail: &str,
    now: &str,
) -> io::Result<()> {
    let flow = read(tx, id, &patch)?;
    let seq = next_sequence(&flow.last_seq)?;
    tx.execute(
        "INSERT INTO workflow_events(workflow_id,seq,document) VALUES(?1,?2,
        json_patch(json_object('workflowId',?1,'seq',CAST(?2 AS TEXT),'type',?3,'at',?4),
          json_object('stepId',NULLIF(?5,''),'runId',NULLIF(?6,''),'detail',NULLIF(?7,''))))",
        params![
            id,
            seq,
            kind,
            now,
            flow.current_step_id,
            flow.active_run_id,
            detail
        ],
    )
    .map_err(io::Error::other)?;
    // A new failure replaces the old error including its optional evidence.
    tx.execute("UPDATE workflow_instances SET state=?1, ready_at=COALESCE(?6,ready_at), document=json_set(
        json_patch(CASE WHEN json_type(?2,'$.error') IS NULL THEN document ELSE json_remove(document,'$.error') END,?2),
        '$.lastSeq',?3,'$.updatedAt',?4,'$.revision',COALESCE(json_extract(document,'$.revision'),0)+1,'$.allowedActions',json('[]')) WHERE id=?5",
        params![flow.status,patch.to_string(),seq.to_string(),now,id,patch["readyAt"].as_str()]).map_err(io::Error::other)?;
    Ok(())
}

fn failure() -> Value {
    json!({"code":"context-retired","message":MESSAGE})
}

pub(super) fn fence(tx: &Connection, id: &str, now: &str) -> io::Result<()> {
    event(
        tx,
        id,
        json!({"gateClosed":true,"status":"recovery-required","error":failure()}),
        "workflow/recovery-required",
        MESSAGE,
        now,
    )
}

pub(super) fn terminal(s: &str) -> bool {
    matches!(s, "succeeded" | "failed" | "cancelled" | "interrupted")
}

pub(super) fn bound_node_state(tx: &Connection, run: &InterruptedRun) -> io::Result<String> {
    let state = tx
        .query_row(
            "SELECT n.state FROM workflow_nodes n JOIN workflow_scopes s ON s.id=n.scope_id
            JOIN json_each(s.document,'$.body.steps') step ON step.value->>'$.id'=n.step_id
            WHERE n.id=?1 AND n.workflow_id=?2 AND s.workflow_id=?2
              AND n.document->>'$.taskId'=?3 AND n.document->>'$.runId'=?4",
            params![run.workflow_step_id, run.workflow_id, run.task_id, run.id],
            |row| row.get(0),
        )
        .map_err(io::Error::other)?;
    Ok(state)
}

pub(super) fn finish(tx: &Connection, run: &InterruptedRun, seq: i64, now: &str) -> io::Result<()> {
    finish_interrupted(tx, run, seq, now, &failure(), "context-retired", MESSAGE)
}

pub(super) fn finish_interrupted(
    tx: &Connection,
    run: &InterruptedRun,
    seq: i64,
    now: &str,
    failure: &Value,
    code: &str,
    message: &str,
) -> io::Result<()> {
    let id = &run.workflow_id;
    let flow = read(tx, id, &json!({}))?;
    let v2 = flow.language_version == "workflow/v2";
    if v2 || (!terminal(&flow.status) && flow.active_run_id == run.id) {
        if v2 {
            bound_node_state(tx, run)?;
        }
        let state: String = tx
            .query_row(
                "SELECT state FROM workflow_attempts WHERE run_id=? AND workflow_id=?",
                params![run.id, id],
                |r| r.get(0),
            )
            .map_err(io::Error::other)?;
        if state != "succeeded" {
            tx.execute("UPDATE workflow_attempts SET state='interrupted',document=json_set(document,'$.status','interrupted','$.endedAt',?,'$.eventSeq',?) WHERE run_id=?",
                params![now,seq.to_string(),run.id]).map_err(io::Error::other)?;
            if v2 {
                finish_node(tx, run, &flow, now, failure, code, message)?;
            } else {
                let mut patch = json!({"status":"recovery-required","error":failure});
                if !flow.cancel_requested_at.is_empty() {
                    patch["status"] = "cancelled".into();
                    patch["endedAt"] = now.into();
                }
                let kind = format!("workflow/{}", patch["status"].as_str().unwrap());
                event(tx, id, patch, &kind, message, now)?;
            }
        }
    }
    let flow = read(tx, id, &json!({}))?;
    if flow.session_id != run.session_id {
        return Err(invalid("工作流会话归属不符"));
    }
    release_session(tx, &flow, now)
}

pub(super) fn release_session(tx: &Connection, flow: &Flow, now: &str) -> io::Result<()> {
    let id = &flow.id;
    let mut active = flow.active_run_id.clone();
    if terminal(&flow.status) {
        active = if flow.language_version == "workflow/v2" {
            tx.query_row("SELECT COALESCE((SELECT id FROM runs WHERE workflow_id=? AND state='running' ORDER BY rowid LIMIT 1),'')",
                [id],|r|r.get(0)).map_err(io::Error::other)?
        } else {
            String::new()
        };
    }
    tx.execute("UPDATE sessions SET active_run_id=?1,active_workflow_id=CASE WHEN ?2 THEN ?3 ELSE active_workflow_id END,
        last_activity_at=?4,document=json_patch(json_set(document,'$.lastActivityAt',?4),
            CASE WHEN ?2 THEN json_object('activeRunId',NULLIF(?1,''),'activeWorkflowId',NULLIF(?3,''))
                ELSE json_object('activeRunId',NULLIF(?1,'')) END) WHERE id=?5 AND active_workflow_id=?6",
        params![active,terminal(&flow.status),if active.is_empty(){""}else{id},now,flow.session_id,id]).map_err(io::Error::other)?;
    Ok(())
}

pub(super) fn finish_node(
    tx: &Connection,
    run: &InterruptedRun,
    flow: &Flow,
    now: &str,
    failure: &Value,
    code: &str,
    message: &str,
) -> io::Result<()> {
    let status = if flow.status == "failed" {
        "failed"
    } else if flow.status == "cancelled" || !flow.cancel_requested_at.is_empty() {
        "cancelled"
    } else {
        "recovery-required"
    };
    let changed=tx.execute("UPDATE workflow_nodes SET state=?1,document=json_set(document,'$.status',?1,'$.error',json(?2),
        '$.endedAt',?3,'$.revision',json_extract(document,'$.revision')+1,'$.allowedActions',json('[]')) WHERE id=?4 AND json_extract(document,'$.revision')>0",
        params![status,failure.to_string(),now,run.workflow_step_id]).map_err(io::Error::other)?;
    if changed != 1 {
        return Err(invalid("运行与工作流节点版本不符"));
    }
    if flow.cancel_requested_at.is_empty() {
        if !flow.gate_closed && !terminal(&flow.status) {
            return event(
                tx,
                &flow.id,
                json!({"status":"recovery-required","gateClosed":true,
                "error":failure,"activeRunId":run.id,"currentStepId":run.workflow_step_id}),
                "workflow/recovery-required",
                message,
                now,
            );
        }
        return event(
            tx,
            &flow.id,
            json!({}),
            "workflow/node-failed",
            &format!("{}:{code}", run.workflow_step_id),
            now,
        );
    }
    if terminal(&flow.status) {
        return Ok(());
    }
    let running: bool = tx
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM runs WHERE workflow_id=? AND state='running')",
            [&flow.id],
            |r| r.get(0),
        )
        .map_err(io::Error::other)?;
    if running {
        if flow.status != "running" {
            event(
                tx,
                &flow.id,
                json!({"status":"running"}),
                "workflow/running",
                "",
                now,
            )?;
        }
    } else {
        tx.execute("UPDATE workflow_scopes SET state='cancelled',document=json_set(document,'$.status','cancelled','$.endedAt',?) WHERE workflow_id=? AND state<>'succeeded'",
            params![now,flow.id]).map_err(io::Error::other)?;
        event(
            tx,
            &flow.id,
            json!({"status":"cancelled","activeRunId":null,"endedAt":now}),
            "workflow/cancelled",
            "",
            now,
        )?;
    }
    Ok(())
}
