use super::{cancellation, encode, interrupt_models, recovery, store};
use crate::harness::state::{
    chat::WorkerExit,
    model_request::{ModelFailure, ModelRun},
};
use rusqlite::{Connection, OptionalExtension, params};
use serde_json::{json, to_value};
use std::io;
use time::{Duration, OffsetDateTime, format_description::well_known::Rfc3339};

use super::super::{history, invalid, retirement, retirement_report};

pub(in crate::harness::sessionstore::sqlite) fn settle(
    db: &Connection,
    id: &str,
    at: &str,
    exit: &WorkerExit,
) -> io::Result<()> {
    let raw = history::run(db, id)?.ok_or_else(|| invalid("聊天运行不存在"))?;
    let run: ModelRun = serde_json::from_str(raw.get())?;
    if run.status != "running" {
        return Ok(());
    }
    let mut session =
        store::read_session(db, &run.session_id)?.ok_or_else(|| invalid("聊天会话不存在"))?;
    if run.id != id || session.active_run_id != id || !run.workflow_id.is_empty() {
        return Err(invalid("聊天运行身份已变化"));
    }
    retirement::recover_scoped_operations(db, Some(id), at).map_err(io::Error::other)?;
    if !run.cancel_requested_at.is_empty() {
        retirement::interrupt_calls(db, id, at)?;
        return cancellation::terminal(
            db,
            id,
            &run.session_id,
            &run.last_seq,
            &run.cancel_requested_at,
            at,
            false,
        );
    }
    if recovery::has_unsettled(db, id)? {
        return recovery::checkpoint(db, &run, at);
    }
    let failure = match exit {
        WorkerExit::Checkpoint => return recovery::checkpoint(db, &run, at),
        WorkerExit::WaitingModel(failure) => return wait_for_model(db, &run, failure, at),
        WorkerExit::Failed(failure) => failure,
    };
    let seq = run.next_sequence()?;
    retirement::release_waiters(db, id, at)?;
    interrupt_models(db, id, at)?;
    recovery::event(db, id, seq, "run/failed", at, Some(to_value(failure)?))?;
    db.execute(
        "UPDATE runs SET state='failed',ended_at=?2,document=json_set(json_remove(document,'$.wait'),
         '$.status','failed','$.phase','completed','$.memoryStatus','stale','$.endedAt',?2,
         '$.endReason',?3,'$.error',json(?4),'$.lastSeq',?5) WHERE id=?1",
        params![id, at, failure.code, encode(&json!(failure))?, seq.to_string()],
    ).map_err(io::Error::other)?;
    session.active_run_id.clear();
    session.last_activity_at = at.into();
    store::save_session(db, &session)?;
    retirement_report::save_terminal_result(db, id)
}

fn wait_for_model(
    db: &Connection,
    run: &ModelRun,
    failure: &ModelFailure,
    at: &str,
) -> io::Result<()> {
    const DELAYS: [i64; 5] = [15, 30, 60, 120, 300];
    let id = &run.id;
    let latest: Option<(String,i64)> = db.query_row(
        "SELECT COALESCE(NULLIF(document->>'$.logicalId',''),id),COALESCE(document->>'$.attempt',1)
         FROM model_requests WHERE run_id=?1 AND request_index=?2 AND state='failed'
         AND document->>'$.purpose'='inference' AND document->>'$.error.code'=?3",
        params![id,run.usage.model_requests.saturating_sub(1),failure.code],
        |row| Ok((row.get(0)?,row.get(1)?)),
    ).optional().map_err(io::Error::other)?;
    let Some((request, attempts)) = latest else {
        return recovery::checkpoint(db, run, at);
    };
    let delay = DELAYS[(attempts.clamp(1, 5) - 1) as usize].max(failure.retry_after_seconds);
    let next_at = OffsetDateTime::parse(at, &Rfc3339)
        .map_err(io::Error::other)?
        .checked_add(Duration::seconds(delay.min(9_223_372_036)))
        .ok_or_else(|| invalid("模型重试时间无效"))?
        .format(&Rfc3339)
        .map_err(io::Error::other)?;
    let wait = json!({"kind":"waiting-model","nextAt":next_at,"attempts":attempts,"requestId":request,"reason":failure});
    let seq = run.next_sequence()?;
    recovery::event(db, id, seq, "recovery/waiting", at, Some(wait.clone()))?;
    db.execute(
        "UPDATE runs SET state='waiting-model',document=json_set(document,'$.status','waiting-model',
         '$.phase','waiting-model','$.lastSeq',?2,'$.wait',json(?3)) WHERE id=?1 AND state='running'",
        params![id,seq.to_string(),encode(&wait)?],
    ).map_err(io::Error::other)?;
    Ok(())
}

pub(in crate::harness::sessionstore::sqlite) fn resume_model(
    db: &Connection,
    id: &str,
    digest: &str,
    at: &str,
) -> io::Result<bool> {
    let candidate: Option<(String, String, i64)> = db
        .query_row(
            "SELECT r.document->>'$.lastSeq', r.document->'$.wait',
                COALESCE(r.document->>'$.limits.queueCapacity',32)
         FROM runs r JOIN sessions s ON s.id=r.session_id AND s.active_run_id=r.id
         WHERE r.id=?1 AND r.state='waiting-model' AND r.document->>'$.status'=r.state
           AND r.document->>'$.snapshot.digest'=?2 AND r.workflow_id='' AND s.active_workflow_id=''
           AND r.document->>'$.wait.kind'='waiting-model'
           AND julianday(r.document->>'$.wait.nextAt')<=julianday(?3)
           AND COALESCE(r.document->>'$.cancelRequestedAt','')=''
           AND COALESCE(r.document->>'$.supersededByRunId','')=''
           AND COALESCE(r.document->>'$.policyFrozen',0)=0
           AND NOT EXISTS(SELECT 1 FROM context_exclusions WHERE kind='run' AND id=r.id)",
            params![id, digest, at],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .optional()
        .map_err(io::Error::other)?;
    let Some((last, wait, capacity)) = candidate else {
        return Ok(false);
    };
    if capacity <= 0
        || history::queued_count(db)? >= capacity as usize
        || recovery::has_unsettled(db, id)?
    {
        return Ok(false);
    }
    let seq = super::next_sequence(super::number_cursor(&last)?)?;
    recovery::event(
        db,
        id,
        seq,
        "recovery/resuming",
        at,
        Some(serde_json::from_str(&wait)?),
    )?;
    db.execute(
        "UPDATE runs SET state='queued',document=json_set(document,'$.status','queued',
         '$.phase','recovering','$.lastSeq',?2) WHERE id=?1",
        params![id, seq.to_string()],
    )
    .map_err(io::Error::other)?;
    Ok(true)
}
