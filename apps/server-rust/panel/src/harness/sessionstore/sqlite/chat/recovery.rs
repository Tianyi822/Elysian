use super::super::{retirement, retirement_report, tool_execution};
use super::{encode, interrupt_models, invalid, store};
use crate::harness::state::{chat::RECOVERY_POLICY, model_request::ModelRun};
use rusqlite::{Connection, params};
use serde_json::{Value, json};
use std::io;
use time::{Duration, OffsetDateTime, format_description::well_known::Rfc3339};

mod policy;

pub(in crate::harness::sessionstore::sqlite) fn recover_at_start(
    db: &Connection,
    at: &str,
    maintenance_fence: bool,
) -> io::Result<()> {
    if maintenance_fence {
        policy::freeze(db, at)?;
    }
    retirement::recover_operations(db, at).map_err(io::Error::other)?;
    if !maintenance_fence {
        policy::restore(db, at)?;
    }
    let mut stmt = db
        .prepare(
            "SELECT r.id, CAST(r.document AS TEXT) FROM runs r JOIN tasks t ON t.id=r.task_id
         WHERE r.state='running' AND r.session_id<>'' AND r.workflow_id=''
           AND t.document->>'kind'='agent' ORDER BY r.rowid",
        )
        .map_err(io::Error::other)?;
    let rows: Vec<(String, String)> = stmt
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
        .and_then(|rows| rows.collect())
        .map_err(io::Error::other)?;
    drop(stmt);
    for (id, raw) in rows {
        let run: ModelRun = serde_json::from_str(&raw)?;
        if run.id != id
            || run.status != "running"
            || run.session_id.is_empty()
            || !run.workflow_id.is_empty()
        {
            return Err(invalid("聊天运行索引与持久事实不符"));
        }
        if run.policy_frozen {
            continue;
        }
        let in_session = store::read_session(db, &run.session_id)?.is_some_and(|session| {
            session.active_run_id == id && session.active_workflow_id.is_empty()
        });
        let requested = !run.cancel_requested_at.is_empty()
            && db
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM run_events
             WHERE run_id=?1 AND document->>'$.type'='run/cancel-requested'
             AND document->>'$.at'=?2)",
                    params![id, run.cancel_requested_at],
                    |row| row.get::<_, bool>(0),
                )
                .map_err(io::Error::other)?;
        if in_session && tool_execution::recover_runtime_preparation(db, &run, at)? {
            continue;
        }
        if run.continuous() && requested && in_session {
            retirement::interrupt_calls(db, &id, at)?;
            super::cancellation::terminal(
                db,
                &id,
                &run.session_id,
                &run.last_seq,
                &run.cancel_requested_at,
                at,
                false,
            )?;
        } else if run.continuous()
            && run.recovery_policy == RECOVERY_POLICY
            && run.cancel_requested_at.is_empty()
            && run.superseded_by_run_id.is_empty()
            && in_session
        {
            checkpoint(db, &run, at)?;
        } else {
            interrupt(db, &run, at)?;
        }
    }
    Ok(())
}

pub(in crate::harness::sessionstore::sqlite) fn checkpoint(
    db: &Connection,
    run: &ModelRun,
    at: &str,
) -> io::Result<()> {
    let id = &run.id;
    let seq = run.next_sequence()?;
    if has_unsettled(db, id)? {
        let recovery = operation_recovery(db, id, at)?;
        let (status, phase) = if recovery.is_some() {
            ("waiting-recovery", "waiting-recovery")
        } else {
            ("recovery-required", "recovering")
        };
        let error = json!({"code":"recovery-evidence-required","message":"仍有未结执行保护，已暂停派发并等待可信结束证据"});
        let run_recovery = recovery.as_ref().map(encode).transpose()?;
        db.execute(
            "UPDATE runs SET state=?2,document=json_set(
             CASE WHEN ?6 IS NULL THEN document ELSE json_set(document,'$.recovery',json(?6)) END,
             '$.status',?2,'$.phase',?3,'$.lastSeq',?4,'$.error',json(?5)) WHERE id=?1",
            params![
                id,
                status,
                phase,
                seq.to_string(),
                encode(&error)?,
                run_recovery
            ],
        )
        .map_err(io::Error::other)?;
        retirement::interrupt_calls(db, id, at)?;
        event(db, id, seq, "recovery/restarted-verification", at, recovery)
    } else {
        interrupt_models(db, id, at)?;
        db.execute(
            "UPDATE runs SET state='queued',ended_at='',document=json_set(json_remove(document,
             '$.endReason','$.endedAt','$.error'),'$.status','queued','$.phase','recovering','$.lastSeq',?2)
             WHERE id=?1",
            params![id, seq.to_string()],
        ).map_err(io::Error::other)?;
        event(
            db,
            id,
            seq,
            "recovery/restarted",
            at,
            Some(json!({"message":"已核对执行检查点，沿用原任务与请求身份继续"})),
        )
    }
}

pub(in crate::harness::sessionstore::sqlite) fn has_unsettled(
    db: &Connection,
    id: &str,
) -> io::Result<bool> {
    db.query_row(
        "SELECT EXISTS(SELECT 1 FROM execution_barriers WHERE run_id=?1 AND state IN ('dispatched','unknown')) OR
         EXISTS(SELECT 1 FROM resource_leases WHERE run_id=?1 AND state IN ('held','unknown')) OR
         EXISTS(SELECT 1 FROM operations WHERE run_id=?1 AND state IN ('dispatched','unknown','waiting-task'))",
        [id], |row| row.get(0),
    ).map_err(io::Error::other)
}

fn operation_recovery(db: &Connection, run: &str, at: &str) -> io::Result<Option<Value>> {
    let deadline = OffsetDateTime::parse(at, &Rfc3339)
        .map_err(io::Error::other)?
        .checked_add(Duration::minutes(2))
        .ok_or_else(|| invalid("核实截止时间无效"))?
        .format(&Rfc3339)
        .map_err(io::Error::other)?;
    let mut stmt = db
        .prepare(
            "SELECT id, document->>'$.capability.name', document->'$.recovery' FROM operations
         WHERE run_id=? AND state IN ('unknown','waiting-task','dispatched') ORDER BY rowid",
        )
        .map_err(io::Error::other)?;
    let rows = stmt
        .query_map([run], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, Option<String>>(2)?,
            ))
        })
        .map_err(io::Error::other)?;
    let mut latest = None;
    for row in rows {
        let (id, tool, existing) = row.map_err(io::Error::other)?;
        let prior = existing
            .as_deref()
            .map(serde_json::from_str)
            .transpose()?
            .filter(|value: &Value| !value.is_null());
        latest = Some(if let Some(prior) = prior {
            prior
        } else {
            let recovery = json!({"operationId":id,"tool":tool,"startedAt":at,"deadline":deadline,"checks":0,
                "status":"verifying","message":"正在核实操作是否结束及实际变更，期间不重复提交"});
            db.execute("UPDATE operations SET document=json_set(document,'$.recovery',json(?2)) WHERE id=?1",
                params![id, encode(&recovery)?]).map_err(io::Error::other)?;
            recovery
        });
    }
    Ok(latest)
}

fn interrupt(db: &Connection, run: &ModelRun, at: &str) -> io::Result<()> {
    let id = &run.id;
    let seq = run.next_sequence()?;
    let error = json!({"code":"panel-restarted","message":"面板重启中断了运行，未自动重跑"});
    retirement::interrupt_calls(db, id, at)?;
    interrupt_models(db, id, at)?;
    retirement::release_waiters(db, id, at)?;
    db.execute(
        "UPDATE runs SET state='interrupted',ended_at=?2,document=json_set(document,
         '$.status','interrupted','$.memoryStatus','stale','$.endedAt',?2,
         '$.endReason','panel-restarted','$.error',json(?3),'$.lastSeq',?4) WHERE id=?1",
        params![id, at, encode(&error)?, seq.to_string()],
    )
    .map_err(io::Error::other)?;
    event(db, id, seq, "run/interrupted", at, Some(error))?;
    if let Some(mut session) = store::read_session(db, &run.session_id)? {
        if session.active_run_id == *id {
            session.active_run_id.clear();
            session.last_activity_at = at.into();
            store::save_session(db, &session)?;
        }
        retirement_report::save_terminal_result(db, id)?;
    }
    Ok(())
}

pub(in crate::harness::sessionstore::sqlite) fn event(
    db: &Connection,
    id: &str,
    seq: i64,
    kind: &str,
    at: &str,
    data: Option<Value>,
) -> io::Result<()> {
    let mut event = json!({"runId":id,"seq":seq.to_string(),"type":kind,"at":at});
    if let Some(data) = data {
        event["data"] = data;
    }
    db.execute(
        "INSERT INTO run_events(run_id,seq,document) VALUES(?,?,?)",
        params![id, seq, encode(&event)?],
    )
    .map_err(io::Error::other)?;
    Ok(())
}
