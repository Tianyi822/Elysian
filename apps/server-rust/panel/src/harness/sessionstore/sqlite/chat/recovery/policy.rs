use super::{ModelRun, Value, checkpoint, event, has_unsettled, invalid, json, store};
use rusqlite::{Connection, params};
use std::io;

pub(super) fn freeze(db: &Connection, at: &str) -> io::Result<()> {
    let mut stmt = db
        .prepare(
            "SELECT document FROM runs WHERE session_id<>'' AND workflow_id=''
         AND state NOT IN ('succeeded','failed','cancelled','interrupted')
         AND document->>'$.budgetPolicy'='resource-budget/v2' AND document->>'$.driverVersion'='v2'
         AND COALESCE(document->>'$.policyFrozen',0)=0 ORDER BY rowid",
        )
        .map_err(io::Error::other)?;
    let rows = stmt
        .query_map([], |row| row.get::<_, String>(0))
        .and_then(|rows| rows.collect::<rusqlite::Result<Vec<_>>>())
        .map_err(io::Error::other)?;
    for raw in rows {
        let run: ModelRun = serde_json::from_str(&raw)?;
        if !run.continuous() {
            return Err(invalid("持续运行索引与保存的策略不符"));
        }
        let seq = run.next_sequence()?;
        let error = json!({"code":"continuous-policy-frozen","message":"兼容回滚已冻结持续执行策略，保留执行事实与保护；请恢复支持该策略的版本后核实"});
        db.execute(
            "UPDATE runs SET state='recovery-required',document=json_set(document,
             '$.policyCheckpoint',json_patch(json_object('status',state,'phase',COALESCE(document->>'$.phase','')),
               json_object('error',document->'$.error')),
             '$.policyFrozen',json('true'),'$.status','recovery-required','$.phase','policy-frozen',
             '$.lastSeq',?2,'$.error',json(?3)) WHERE id=?1",
            params![run.id, seq.to_string(), error.to_string()],
        ).map_err(io::Error::other)?;
        event(db, &run.id, seq, "recovery/policy-frozen", at, Some(error))?;
    }
    Ok(())
}

pub(super) fn restore(db: &Connection, at: &str) -> io::Result<()> {
    #[derive(serde::Deserialize)]
    struct Checkpoint {
        status: String,
        phase: String,
        error: Option<Value>,
    }

    let mut stmt = db
        .prepare(
            "SELECT r.document,r.document->'$.policyCheckpoint' FROM runs r
         JOIN sessions s ON s.id=r.session_id AND s.active_run_id=r.id
         WHERE r.workflow_id='' AND s.active_workflow_id='' AND r.state='recovery-required'
         AND r.document->>'$.policyFrozen'=1 AND json_type(r.document,'$.policyCheckpoint')='object'
         AND NOT EXISTS(SELECT 1 FROM context_exclusions x WHERE x.kind='run' AND x.id=r.id)
         ORDER BY r.rowid",
        )
        .map_err(io::Error::other)?;
    let rows = stmt
        .query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })
        .and_then(|rows| rows.collect::<rusqlite::Result<Vec<_>>>())
        .map_err(io::Error::other)?;
    for (raw, saved) in rows {
        let mut run: ModelRun = serde_json::from_str(&raw)?;
        if !run.continuous()
            || !run.cancel_requested_at.is_empty()
            || !run.superseded_by_run_id.is_empty()
            || !store::read_session(db, &run.session_id)?.is_some_and(|session| {
                session.active_run_id == run.id && session.active_workflow_id.is_empty()
            })
        {
            continue;
        }
        let saved: Checkpoint = serde_json::from_str(&saved)?;
        if !matches!(
            saved.status.as_str(),
            "queued"
                | "running"
                | "waiting-task"
                | "waiting-recovery"
                | "waiting-input"
                | "waiting-approval"
                | "waiting-resource"
                | "waiting-model"
                | "waiting-storage"
                | "recovery-required"
        ) {
            continue;
        }
        db.execute(
            "UPDATE runs SET state=?2,document=json_patch(json_remove(document,'$.policyFrozen','$.policyCheckpoint','$.error'),
             json_object('status',?2,'phase',NULLIF(?3,''),'error',json(?4))) WHERE id=?1",
            params![run.id, saved.status, saved.phase, saved.error.map(|error| error.to_string())],
        ).map_err(io::Error::other)?;
        if has_unsettled(db, &run.id)?
            || matches!(
                saved.status.as_str(),
                "running" | "queued" | "waiting-task" | "waiting-recovery"
            )
        {
            checkpoint(db, &run, at)?;
            run.last_seq = db
                .query_row(
                    "SELECT document->>'$.lastSeq' FROM runs WHERE id=?",
                    [&run.id],
                    |row| row.get(0),
                )
                .map_err(io::Error::other)?;
        }
        let seq = run.next_sequence()?;
        db.execute(
            "UPDATE runs SET document=json_set(document,'$.lastSeq',?2) WHERE id=?1",
            params![run.id, seq.to_string()],
        )
        .map_err(io::Error::other)?;
        event(
            db,
            &run.id,
            seq,
            "recovery/policy-restored",
            at,
            Some(json!({"message":"已核对原任务身份与执行保护，恢复支持版本的调度策略"})),
        )?;
    }
    Ok(())
}
