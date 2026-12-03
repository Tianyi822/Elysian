use super::super::{retirement, retirement_report};
use super::{encode, interrupt_models, invalid, next_sequence, number_cursor, protocol, store};
use crate::harness::state::batch::reject;
use rusqlite::{Connection, OptionalExtension, params};
use serde_json::json;
use std::io;

pub(in crate::harness::sessionstore::sqlite) fn cancel(
    db: &Connection,
    id: &str,
    at: &str,
) -> io::Result<()> {
    let record: Option<(String, String, String, String, String, String)> = db
        .query_row(
            "SELECT r.state,r.session_id,r.workflow_id,r.document->>'status',
              COALESCE(r.document->>'cancelRequestedAt',''),r.document->>'lastSeq'
             FROM runs r JOIN tasks t ON t.id=r.task_id
             WHERE r.id=? AND t.document->>'kind'='agent'",
            [id],
            |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                    row.get(5)?,
                ))
            },
        )
        .optional()
        .map_err(io::Error::other)?;
    let Some((status, session_id, workflow, recorded_status, requested_at, last_seq)) = record
    else {
        return Err(reject(404, "not-found", "运行记录不存在"));
    };
    if status != recorded_status {
        return Err(invalid("聊天运行索引与持久事实不符"));
    }
    if matches!(
        status.as_str(),
        "cancelled" | "succeeded" | "failed" | "interrupted"
    ) || !requested_at.is_empty()
    {
        return Ok(());
    }
    if !workflow.is_empty() || status == "running" {
        return Err(reject(
            503,
            "runtime-unavailable",
            "该运行的取消调度尚未就绪",
        ));
    }
    if session_id.is_empty()
        || !matches!(
            status.as_str(),
            "queued"
                | "waiting-input"
                | "waiting-approval"
                | "waiting-resource"
                | "waiting-task"
                | "waiting-recovery"
                | "waiting-model"
                | "waiting-storage"
                | "recovery-required"
        )
    {
        return Err(invalid("无法识别可取消的聊天运行状态"));
    }
    terminal(db, id, &session_id, &last_seq, at, at, true)
}

pub(in crate::harness::sessionstore::sqlite) fn request_running(
    db: &Connection,
    id: &str,
    at: &str,
) -> io::Result<()> {
    let row: Option<String> = db.query_row(
        "SELECT document->>'$.lastSeq' FROM runs WHERE id=? AND state='running' AND workflow_id=''
         AND COALESCE(document->>'$.cancelRequestedAt','')=''",
        [id], |row| row.get(0),
    ).optional().map_err(io::Error::other)?;
    let Some(last_seq) = row else {
        return cancel(db, id, at);
    };
    let seq = next_sequence(number_cursor(&last_seq)?)?;
    let document =
        encode(&json!({"runId":id,"seq":seq.to_string(),"type":"run/cancel-requested","at":at}))?;
    db.execute(
        "INSERT INTO run_events(run_id,seq,document) VALUES(?,?,?)",
        params![id, seq, document],
    )
    .map_err(io::Error::other)?;
    db.execute(
        "UPDATE runs SET document=json_set(document,'$.cancelRequestedAt',?2,'$.lastSeq',?3) WHERE id=?1",
        params![id, at, seq.to_string()],
    ).map_err(io::Error::other)?;
    Ok(())
}

pub(super) fn terminal(
    db: &Connection,
    id: &str,
    session_id: &str,
    last_seq: &str,
    requested_at: &str,
    at: &str,
    append_request: bool,
) -> io::Result<()> {
    let mut session =
        store::read_session(db, session_id)?.ok_or_else(|| invalid("聊天运行的会话不存在"))?;

    // A pending question and its display call close together. A dispatched tool,
    // its barrier and any held or unknown lease retain their original evidence.
    retirement::release_waiters(db, id, at)?;
    db.execute(
        "UPDATE approvals SET state='revoked',document=json_set(document,'$.status','revoked')
          WHERE run_id=? AND state IN ('pending','approved')",
        [id],
    )
    .map_err(io::Error::other)?;
    interrupt_models(db, id, at)?;
    protocol::exhaust_correction(db, id, true)?;

    let mut seq = number_cursor(last_seq)?;
    let kinds = ["run/cancel-requested", "run/cancelled"];
    for kind in &kinds[usize::from(!append_request)..] {
        seq = next_sequence(seq)?;
        let document = encode(&json!({"runId":id,"seq":seq.to_string(),"type":kind,"at":at}))?;
        db.execute(
            "INSERT INTO run_events(run_id,seq,document) VALUES(?,?,?)",
            params![id, seq, document],
        )
        .map_err(io::Error::other)?;
    }
    db.execute(
        "UPDATE runs SET state='cancelled',ended_at=?2,document=json_set(json_remove(
         CASE WHEN document->'$.pendingFailure' IS NULL THEN document
              ELSE json_remove(document,'$.failureAnalysis') END,'$.wait','$.pendingFailure'),
         '$.status','cancelled','$.cancelRequestedAt',?4,'$.endReason','cancelled','$.endedAt',?2,'$.lastSeq',?3)
         WHERE id=?1",
        params![id, at, seq.to_string(), requested_at],
    ).map_err(io::Error::other)?;
    if session.active_run_id == id {
        session.active_run_id.clear();
        session.last_activity_at = at.into();
        store::save_session(db, &session)?;
    }
    retirement_report::save_terminal_result(db, id)
}
