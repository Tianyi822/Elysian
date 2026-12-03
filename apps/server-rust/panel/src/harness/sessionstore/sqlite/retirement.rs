//! The knowledge retirement is one SQLite transaction, before any dispatch or worker starts.
use super::invalid;
use crate::harness::state::number_cursor;
use crate::harness::state::report::terminal_call_content;
use rusqlite::{Connection, Transaction, params};
use serde::{Deserialize, Deserializer};
use serde_json::value::RawValue;
use std::io;
use time::{OffsetDateTime, format_description::well_known::Rfc3339};

pub(super) const MESSAGE: &str = "旧知识能力已退役，原任务已停止";
pub(super) const ERROR: &str =
    r#"{"code":"context-retired","message":"旧知识能力已退役，原任务已停止"}"#;

fn affected(tx: &Connection, table: &str, kind: &str) -> rusqlite::Result<Vec<String>> {
    let mut stmt = tx.prepare(&format!("SELECT t.id FROM {table} t JOIN context_exclusions x
        ON x.kind=? AND x.id=t.id WHERE t.state NOT IN ('succeeded','failed','cancelled','interrupted')"))?;
    stmt.query_map([kind], |row| row.get(0))?.collect()
}

pub(super) fn stop_active(tx: &Transaction<'_>) -> io::Result<()> {
    let runs = affected(tx, "runs", "run").map_err(io::Error::other)?;
    let workflows = affected(tx, "workflow_instances", "workflow").map_err(io::Error::other)?;
    let now = OffsetDateTime::now_utc()
        .format(&Rfc3339)
        .map_err(io::Error::other)?;
    if !runs.is_empty() {
        recover_operations(tx, &now).map_err(io::Error::other)?;
    }
    for id in workflows {
        super::retirement_workflow::fence(tx, &id, &now)?;
    }
    for id in runs {
        interrupt_run(tx, &id, &now)?;
    }
    Ok(())
}

pub(super) fn recover_operations(tx: &Connection, now: &str) -> rusqlite::Result<()> {
    recover_scoped_operations(tx, None, now)
}

pub(super) fn recover_scoped_operations(
    tx: &Connection,
    run: Option<&str>,
    now: &str,
) -> rusqlite::Result<()> {
    let mut stmt = tx.prepare(
        "SELECT id FROM operations WHERE state='dispatched' AND (?1 IS NULL OR run_id=?1)",
    )?;
    let operations = stmt
        .query_map([run], |r| r.get::<_, String>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    for id in operations {
        tx.execute("UPDATE operations SET state='unknown',document=json_set(
            CASE WHEN document->>'$.preparation.state'='pulling' THEN
                json_set(document,'$.preparation',json_object('state','unknown',
                    'error','运行环境准备结果未确认，请先核实镜像状态'))
                ELSE document END,'$.status','unknown',
            '$.endedAt',?,'$.error',json_object('code','outcome-unknown','message','运行中断时操作已派发，结果未确认'))
            WHERE id=?", params![now,id])?;
        tx.execute("INSERT INTO execution_barriers(id,operation_id,run_id,state,document)
            SELECT id,id,run_id,'unknown',json_patch(json_object('id',id,'runId',run_id,'operationId',id,'status','unknown',
            'createdAt',COALESCE(json_extract(document,'$.dispatchedAt'),'')),json_object('workflowId',NULLIF(json_extract(document,'$.workflowId'),'')))
            FROM operations WHERE id=? AND NOT EXISTS(SELECT 1 FROM execution_barriers WHERE operation_id=operations.id)", [&id])?;
    }
    tx.execute("UPDATE execution_barriers SET state='unknown',document=json_set(document,'$.status','unknown')
            WHERE state='dispatched' AND (?1 IS NULL OR run_id=?1)
            AND operation_id IN (SELECT id FROM operations WHERE state<>'waiting-task')", [run])?;
    tx.execute(
        "UPDATE resource_leases SET state='unknown',document=json_set(document,'$.state','unknown')
            WHERE state='held' AND (?1 IS NULL OR run_id=?1)
            AND operation_id NOT IN (SELECT id FROM operations WHERE state='waiting-task')",
        [run],
    )?;
    Ok(())
}

pub(super) fn next_sequence(raw: &str) -> io::Result<i64> {
    number_cursor(raw)?
        .checked_add(1)
        .ok_or_else(|| invalid("历史流水序号已达到上限"))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct InterruptedRun {
    pub(super) id: String,
    pub(super) task_id: String,
    pub(super) last_seq: String,
    #[serde(default)]
    pub(super) session_id: String,
    #[serde(default)]
    pub(super) workflow_id: String,
    #[serde(default)]
    pub(super) workflow_step_id: String,
}

fn interrupt_run(tx: &Transaction<'_>, id: &str, now: &str) -> io::Result<()> {
    let raw: String = tx
        .query_row(
            "SELECT CAST(document AS TEXT) FROM runs WHERE id=?",
            [id],
            |r| r.get(0),
        )
        .map_err(io::Error::other)?;
    let run: InterruptedRun = serde_json::from_str(&raw)?;
    if run.id != id {
        return Err(invalid("旧运行编号不匹配"));
    }
    let seq = next_sequence(&run.last_seq)?;
    tx.execute(
        "UPDATE approvals SET state='revoked',document=json_set(document,'$.status','revoked')
        WHERE run_id=? AND state IN ('pending','approved')",
        [id],
    )
    .map_err(io::Error::other)?;
    interrupt_calls(tx, id, now)?;
    tx.execute("INSERT INTO run_events(run_id,seq,document) VALUES(?1,?2,json_object('runId',?1,'seq',CAST(?2 AS TEXT),
        'type','run/interrupted','at',?3,'data',json(?4)))",params![id,seq,now,ERROR]).map_err(io::Error::other)?;
    tx.execute("UPDATE runs SET state='interrupted',ended_at=?1,document=json_set(json_remove(document,'$.wait','$.task','$.continuation'),
        '$.status','interrupted','$.phase','completed','$.endReason','context-retired','$.error',json(?2),
        '$.endedAt',?1,'$.memoryStatus','stale','$.lastSeq',?3) WHERE id=?4",
        params![now,ERROR,seq.to_string(),id]).map_err(io::Error::other)?;
    if !run.session_id.is_empty() && run.workflow_id.is_empty() {
        super::retirement_report::save_terminal_result(tx, id)?;
    }
    release_waiters(tx, id, now)?;
    if run.session_id.is_empty() {
        return Ok(());
    }
    if tx
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM model_requests WHERE run_id=? AND state='running')",
            [id],
            |r| r.get(0),
        )
        .map_err(io::Error::other)?
    {
        tx.execute("UPDATE runs SET document=json_remove(document,'$.usage.actualTokens','$.usage.cachedTokens') WHERE id=?",[id]).map_err(io::Error::other)?;
        tx.execute("UPDATE model_requests SET state='interrupted',document=json_set(document,'$.status','interrupted',
            '$.endedAt',?,'$.error',json_object('code','outcome-unknown','message','模型请求中断，结果未确认')) WHERE run_id=? AND state='running'",
            params![now,id]).map_err(io::Error::other)?;
    }
    if !run.workflow_id.is_empty() {
        return super::retirement_workflow::finish(tx, &run, seq, now);
    }
    tx.execute(
        "UPDATE sessions SET active_run_id='',last_activity_at=?1,
        document=json_set(json_remove(document,'$.activeRunId'),'$.lastActivityAt',?1)
        WHERE id=?2 AND active_run_id=?3",
        params![now, run.session_id, id],
    )
    .map_err(io::Error::other)?;
    Ok(())
}

pub(super) fn interrupt_calls(tx: &Connection, id: &str, now: &str) -> io::Result<()> {
    let mut stmt = tx
        .prepare("SELECT id FROM calls WHERE run_id=? AND state='running' ORDER BY rowid")
        .map_err(io::Error::other)?;
    let calls = stmt
        .query_map([id], |row| row.get::<_, String>(0))
        .and_then(|rows| rows.collect::<rusqlite::Result<Vec<_>>>())
        .map_err(io::Error::other)?;
    for call in calls {
        save_stopped_call(tx, id, &call, now, "interrupted")?;
    }
    Ok(())
}

pub(super) fn release_waiters(tx: &Connection, id: &str, now: &str) -> io::Result<()> {
    let mut stmt = tx
        .prepare(
            "SELECT id, json_extract(document,'$.callId') FROM user_inputs
        WHERE run_id=? AND state='pending'",
        )
        .map_err(io::Error::other)?;
    let rows = stmt
        .query_map([id], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })
        .and_then(|rows| rows.collect::<rusqlite::Result<Vec<_>>>())
        .map_err(io::Error::other)?;
    for (question, call) in rows {
        tx.execute("UPDATE user_inputs SET state='cancelled',document=json_set(document,'$.status','cancelled','$.endedAt',?) WHERE id=?",
            params![now,question]).map_err(io::Error::other)?;
        save_stopped_call(tx, id, &call, now, "cancelled")?;
    }
    tx.execute("UPDATE resource_leases SET state='released',document=json_set(document,'$.state','released','$.endedAt',?)
        WHERE run_id=? AND state='waiting'",params![now,id]).map_err(io::Error::other)?;
    Ok(())
}

const CALL_INTERRUPTED: &str = r#"{"code":"outcome-unknown","message":"调用中断，结果未确认"}"#;

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct CallFact {
    #[serde(default)]
    model_content: String,
    attempts: Option<Vec<Box<RawValue>>>,
    #[serde(default, deserialize_with = "present_result")]
    result: Option<Box<RawValue>>,
    error: Option<Box<RawValue>>,
    evidence: Option<Box<RawValue>>,
    #[serde(default)]
    truncated: bool,
}

// Go's json.RawMessage distinguishes an omitted result from a recorded JSON null.
fn present_result<'de, D: Deserializer<'de>>(
    decoder: D,
) -> Result<Option<Box<RawValue>>, D::Error> {
    Box::<RawValue>::deserialize(decoder).map(Some)
}

pub(super) fn save_stopped_call(
    tx: &Connection,
    run: &str,
    id: &str,
    now: &str,
    status: &str,
) -> io::Result<()> {
    let error = (status == "interrupted").then_some(CALL_INTERRUPTED);
    let document: String = tx
        .query_row(
            "SELECT json_set(
        CASE WHEN ?1 IS NULL THEN document ELSE json_set(document,'$.error',json(?1)) END,
        '$.status',?2,'$.endedAt',?3) FROM calls WHERE id=?4 AND run_id=?5",
            params![error, status, now, id, run],
            |row| row.get(0),
        )
        .map_err(io::Error::other)?;
    save_terminal_call(tx, id, status, &document)
}

pub(super) fn save_terminal_call(
    tx: &Connection,
    id: &str,
    status: &str,
    document: &str,
) -> io::Result<()> {
    let fact: CallFact = serde_json::from_str(document)?;
    let content = if fact.model_content.is_empty() {
        terminal_call_content(
            status,
            fact.attempts.as_deref().unwrap_or_default(),
            fact.result.as_deref(),
            fact.error.as_deref(),
            fact.evidence.as_deref(),
            fact.truncated,
        )?
    } else {
        fact.model_content
    };
    tx.execute(
        "UPDATE calls SET state=?1,document=json_set(?2,'$.modelContent',?3) WHERE id=?4",
        params![status, document, content, id],
    )
    .map_err(io::Error::other)?;
    Ok(())
}
