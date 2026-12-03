use super::{cancellation, encode, interrupt_models, protocol, recovery, store};
use crate::harness::{
    sessionstore::ReadInterrupted,
    state::{
        batch_execution::Failure,
        chat::{RECOVERY_POLICY, WorkerExit},
        model_request::{ModelFailure, ModelRun},
    },
};
use rusqlite::{Connection, OptionalExtension, params};
use serde_json::{json, to_value};
use std::io;
use time::{Duration, OffsetDateTime, format_description::well_known::Rfc3339};

use super::super::{history, invalid, retirement, retirement_report, tool_execution};

pub(in crate::harness::sessionstore::sqlite) fn settle(
    db: &Connection,
    id: &str,
    at: &str,
    exit: &WorkerExit,
) -> io::Result<()> {
    let Some(raw) = history::run(db, id)? else {
        // Session deletion can commit while the parent's callback is unwinding.
        return Ok(());
    };
    let run: ModelRun = serde_json::from_str(raw.get())?;
    if run.status != "running" {
        return Ok(());
    }
    if !run.workflow_id.is_empty() {
        return super::super::workflow_recovery::operation::settle_exit(db, &run, exit, at);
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
    if run.policy_frozen || !run.superseded_by_run_id.is_empty() {
        return Ok(());
    }
    if tool_execution::recover_runtime_preparation(db, &run, at)? {
        return Ok(());
    }
    if recovery::has_unsettled(db, id)? {
        return recovery::checkpoint(db, &run, at);
    }
    let mut failure = match exit {
        WorkerExit::Checkpoint => return recovery::checkpoint(db, &run, at),
        WorkerExit::Shutdown if run.continuous() => return recovery::checkpoint(db, &run, at),
        WorkerExit::Shutdown => Failure::new("panel-stopped", "面板停止中断了运行，未自动重跑"),
        WorkerExit::WorkerLost if run.continuous() => {
            let restarts = if run.worker_progress == run.usage.calls {
                run.worker_restarts
            } else {
                0
            };
            if restarts < 3 {
                return save_worker_checkpoint(db, &run, at, restarts + 1);
            }
            Failure::new(
                "no-progress",
                "执行进程已连续恢复三次，仍未取得新的工具执行事实；已保留检查点并停止重复重启，请检查进程故障后继续",
            )
        }
        WorkerExit::WorkerLost => Failure::new("worker-lost", "Worker 中断，未自动重跑"),
        WorkerExit::WaitingModel(failure) => return wait_for_model(db, &run, failure, at),
        WorkerExit::WaitingStorage => return wait_for_storage(db, &run, at, false),
        WorkerExit::WaitingRead if run.continuous() => return wait_for_storage(db, &run, at, true),
        WorkerExit::WaitingRead => Failure::new(ReadInterrupted::CODE, ReadInterrupted::MESSAGE),
        WorkerExit::Failed(failure) => failure.clone(),
    };
    let budget_stop = if run.resource_budget() {
        let budget = match failure.code.as_str() {
            "model-budget" | "token-budget" => {
                Some(("tokens", run.usage.tokens, run.limits.token_budget))
            }
            "run-timeout" => Some((
                "active-time",
                run.active_milliseconds,
                run.limits.run_timeout_seconds.saturating_mul(1000),
            )),
            "result-budget" => Some((
                "results",
                run.usage.result_bytes,
                run.limits.run_result_bytes,
            )),
            _ => None,
        };
        budget.map(|(resource, used, limit)| json!({"resource":resource,"used":used,"limit":limit}))
    } else {
        None
    };
    if budget_stop.is_some() {
        failure.message = "本轮额度已用完，进度已保存".into();
    }
    let seq = run.next_sequence()?;
    let status = if budget_stop.is_some()
        || matches!(
            failure.code.as_str(),
            "no-progress" | "outcome-unknown" | "worker-lost" | "panel-stopped"
        ) {
        "interrupted"
    } else {
        "failed"
    };
    retirement::release_waiters(db, id, at)?;
    interrupt_models(db, id, at)?;
    protocol::exhaust_correction(db, id, false)?;
    recovery::event(
        db,
        id,
        seq,
        &format!("run/{status}"),
        at,
        Some(to_value(&failure)?),
    )?;
    db.execute(
        "UPDATE runs SET state=?6,ended_at=?2,document=json_set(json_remove(
           CASE WHEN document->>'$.pendingFailure.error.code'=?3
                THEN json_set(document,'$.report',document->'$.pendingFailure.report') ELSE document END,
           '$.wait','$.pendingFailure'),
         '$.status',?6,'$.phase','completed','$.memoryStatus','stale','$.endedAt',?2,
         '$.endReason',?3,'$.error',json(?4),'$.lastSeq',?5) WHERE id=?1",
        params![id, at, failure.code, encode(&json!(failure))?, seq.to_string(), status],
    ).map_err(io::Error::other)?;
    if let Some(stop) = budget_stop {
        db.execute(
            "UPDATE runs SET document=json_set(document,'$.budgetStop',json(?2)) WHERE id=?1",
            params![id, encode(&stop)?],
        )
        .map_err(io::Error::other)?;
    }
    session.active_run_id.clear();
    session.last_activity_at = at.into();
    store::save_session(db, &session)?;
    retirement_report::save_terminal_result(db, id)
}

fn save_worker_checkpoint(
    db: &Connection,
    run: &ModelRun,
    at: &str,
    restarts: i64,
) -> io::Result<()> {
    let id = &run.id;
    let seq = run.next_sequence()?;
    interrupt_models(db, id, at)?;
    recovery::event(db, id, seq, "recovery/worker-checkpoint", at, None)?;
    db.execute(
        "UPDATE runs SET state='queued',ended_at='',document=json_set(json_remove(document,
         '$.endReason','$.endedAt','$.error'),'$.status','queued','$.phase','recovering','$.lastSeq',?2,
         '$.workerRestarts',?3,'$.workerProgress',?4) WHERE id=?1",
        params![id, seq.to_string(), restarts, run.usage.calls],
    )
    .map_err(io::Error::other)?;
    Ok(())
}

fn wait_for_model(
    db: &Connection,
    run: &ModelRun,
    failure: &ModelFailure,
    at: &str,
) -> io::Result<()> {
    let id = &run.id;
    let latest: Option<(String,i64)> = db.query_row(
        "SELECT COALESCE(NULLIF(document->>'$.logicalId',''),id),COALESCE(document->>'$.attempt',1)
         FROM model_requests WHERE run_id=?1 AND request_index=?2 AND state='failed'
         AND document->>'$.purpose' IN ('inference','checkpoint') AND document->>'$.error.code'=?3",
        params![id,run.usage.model_requests.saturating_sub(1),failure.code],
        |row| Ok((row.get(0)?,row.get(1)?)),
    ).optional().map_err(io::Error::other)?;
    let Some((request, attempts)) = latest else {
        return recovery::checkpoint(db, run, at);
    };
    let wait =
        json!({"kind":"waiting-model","attempts":attempts,"requestId":request,"reason":failure});
    persist_wait(db, run, wait, attempts, failure.retry_after_seconds, at)
}

fn wait_for_storage(db: &Connection, run: &ModelRun, at: &str, read: bool) -> io::Result<()> {
    if !run.continuous() || run.recovery_policy != RECOVERY_POLICY {
        return recovery::checkpoint(db, run, at);
    }
    if run.policy_frozen || !run.superseded_by_run_id.is_empty() {
        return Ok(());
    }
    interrupt_models(db, &run.id, at)?;
    let attempts = run
        .wait
        .as_ref()
        .filter(|wait| wait.kind == "waiting-storage")
        .map_or(1, |wait| wait.attempts.max(0).saturating_add(1));
    let reason = if read {
        Failure::new(ReadInterrupted::CODE, ReadInterrupted::MESSAGE)
    } else {
        Failure::new(
            "record-storage-unavailable",
            "记录副本暂时无法同步，已保存检查点并暂停新派发，恢复后自动继续",
        )
    };
    let wait = json!({"kind":"waiting-storage","attempts":attempts,"reason":reason});
    persist_wait(db, run, wait, attempts, 0, at)
}

fn persist_wait(
    db: &Connection,
    run: &ModelRun,
    mut wait: serde_json::Value,
    attempts: i64,
    retry_after: i64,
    at: &str,
) -> io::Result<()> {
    const DELAYS: [i64; 5] = [15, 30, 60, 120, 300];
    let delay = DELAYS[(attempts.clamp(1, 5) - 1) as usize].max(retry_after);
    let next_at = OffsetDateTime::parse(at, &Rfc3339)
        .map_err(io::Error::other)?
        .checked_add(Duration::seconds(delay.min(9_223_372_036)))
        .ok_or_else(|| invalid("恢复重试时间无效"))?
        .format(&Rfc3339)
        .map_err(io::Error::other)?;
    wait["nextAt"] = next_at.into();
    let seq = run.next_sequence()?;
    recovery::event(db, &run.id, seq, "recovery/waiting", at, Some(wait.clone()))?;
    db.execute(
        "UPDATE runs SET state=?4,document=json_set(document,'$.status',?4,
         '$.phase',?4,'$.lastSeq',?2,'$.wait',json(?3)) WHERE id=?1 AND state='running'",
        params![
            run.id,
            seq.to_string(),
            encode(&wait)?,
            wait["kind"].as_str()
        ],
    )
    .map_err(io::Error::other)?;
    Ok(())
}

pub(in crate::harness::sessionstore::sqlite) fn resume_waiter(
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
         WHERE r.id=?1 AND r.state IN ('waiting-model','waiting-storage') AND r.document->>'$.status'=r.state
           AND r.document->>'$.snapshot.digest'=?2 AND r.workflow_id='' AND s.active_workflow_id=''
           AND r.document->>'$.wait.kind'=r.state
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
