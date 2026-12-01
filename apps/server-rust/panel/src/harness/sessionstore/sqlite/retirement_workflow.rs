use super::{
    invalid,
    retirement::{ERROR, InterruptedRun, MESSAGE, next_sequence},
};
use rusqlite::{Connection, params};
use serde::Deserialize;
use serde_json::{Value, json};
use std::io;

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Flow {
    id: String,
    session_id: String,
    status: String,
    last_seq: String,
    #[serde(default)]
    language_version: String,
    #[serde(default)]
    active_run_id: String,
    #[serde(default)]
    current_step_id: String,
    #[serde(default)]
    cancel_requested_at: String,
}

fn read(tx: &Connection, id: &str, patch: &Value) -> io::Result<Flow> {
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

fn event(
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
    tx.execute("UPDATE workflow_instances SET state=?1, document=json_set(
        json_patch(CASE WHEN json_type(?2,'$.error') IS NULL THEN document ELSE json_remove(document,'$.error') END,?2),
        '$.lastSeq',?3,'$.updatedAt',?4,'$.revision',COALESCE(json_extract(document,'$.revision'),0)+1,'$.allowedActions',json('[]')) WHERE id=?5",
        params![flow.status,patch.to_string(),seq.to_string(),now,id]).map_err(io::Error::other)?;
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

fn terminal(s: &str) -> bool {
    matches!(s, "succeeded" | "failed" | "cancelled" | "interrupted")
}

pub(super) fn finish(tx: &Connection, run: &InterruptedRun, seq: i64, now: &str) -> io::Result<()> {
    let id = &run.workflow_id;
    let flow = read(tx, id, &json!({}))?;
    let v2 = flow.language_version == "workflow/v2";
    if v2 || (!terminal(&flow.status) && flow.active_run_id == run.id) {
        if v2 {
            let valid:bool=tx.query_row("SELECT EXISTS(SELECT 1 FROM workflow_nodes n JOIN workflow_scopes s ON s.id=n.scope_id
                JOIN json_each(s.document,'$.body.steps') step ON json_extract(step.value,'$.id')=n.step_id
                WHERE n.id=? AND n.workflow_id=? AND json_extract(n.document,'$.taskId')=? AND json_extract(n.document,'$.runId')=?)",
                params![run.workflow_step_id,id,run.task_id,run.id],|r|r.get(0)).map_err(io::Error::other)?;
            if !valid {
                return Err(invalid("运行与工作流节点身份不符"));
            }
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
                finish_node(tx, run, &flow, now)?;
            } else {
                let mut patch = json!({"status":"recovery-required","error":failure()});
                if !flow.cancel_requested_at.is_empty() {
                    patch["status"] = "cancelled".into();
                    patch["endedAt"] = now.into();
                }
                let kind = format!("workflow/{}", patch["status"].as_str().unwrap());
                event(tx, id, patch, &kind, MESSAGE, now)?;
            }
        }
    }
    let flow = read(tx, id, &json!({}))?;
    let mut active = flow.active_run_id;
    if terminal(&flow.status) {
        active = if v2 {
            tx.query_row("SELECT COALESCE((SELECT id FROM runs WHERE workflow_id=? AND state='running' ORDER BY rowid LIMIT 1),'')",
                [id],|r|r.get(0)).map_err(io::Error::other)?
        } else {
            String::new()
        };
    }
    if flow.session_id != run.session_id {
        return Err(invalid("工作流会话归属不符"));
    }
    tx.execute("UPDATE sessions SET active_run_id=?1,active_workflow_id=CASE WHEN ?2 THEN ?3 ELSE active_workflow_id END,
        last_activity_at=?4,document=json_patch(json_set(document,'$.lastActivityAt',?4),
            CASE WHEN ?2 THEN json_object('activeRunId',NULLIF(?1,''),'activeWorkflowId',NULLIF(?3,''))
                ELSE json_object('activeRunId',NULLIF(?1,'')) END) WHERE id=?5",
        params![active,terminal(&flow.status),if active.is_empty(){""}else{id},now,flow.session_id]).map_err(io::Error::other)?;
    Ok(())
}

fn finish_node(tx: &Connection, run: &InterruptedRun, flow: &Flow, now: &str) -> io::Result<()> {
    let status = if flow.status == "failed" {
        "failed"
    } else if flow.status == "cancelled" || !flow.cancel_requested_at.is_empty() {
        "cancelled"
    } else {
        "recovery-required"
    };
    let changed=tx.execute("UPDATE workflow_nodes SET state=?1,document=json_set(document,'$.status',?1,'$.error',json(?2),
        '$.endedAt',?3,'$.revision',json_extract(document,'$.revision')+1,'$.allowedActions',json('[]')) WHERE id=?4 AND json_extract(document,'$.revision')>0",
        params![status,ERROR,now,run.workflow_step_id]).map_err(io::Error::other)?;
    if changed != 1 {
        return Err(invalid("运行与工作流节点版本不符"));
    }
    if flow.cancel_requested_at.is_empty() {
        return event(
            tx,
            &flow.id,
            json!({}),
            "workflow/node-failed",
            &format!("{}:context-retired", run.workflow_step_id),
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
