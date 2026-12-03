use super::super::{
    chat, invalid, retirement, retirement_report, store, tool_execution, workflow_recovery,
};
use crate::harness::{
    reconciliation::{Operation, Recovery, TaskObservation, TaskOutcome},
    state::{batch_execution::Failure, chat::encode, model_request::ModelRun},
};
use rusqlite::{Connection, OptionalExtension, params};
use serde_json::{json, value::RawValue};
use std::io;
use time::{Duration, OffsetDateTime, format_description::well_known::Rfc3339};

const OWNED_WORKFLOW_RECEIPT: &str = "
    (r.workflow_id='' OR r.state IN ('succeeded','failed','cancelled','interrupted') OR
     (r.state<>'running' AND EXISTS(
        SELECT 1 FROM workflow_attempts a JOIN workflow_instances w ON w.id=a.workflow_id
        WHERE a.run_id=r.id AND a.workflow_id=r.workflow_id AND w.session_id=r.session_id)))";

pub(in crate::harness::sessionstore::sqlite) fn monitored_tasks(
    db: &Connection,
    at: &str,
) -> io::Result<Vec<Box<RawValue>>> {
    let mut query = db
        .prepare(
            &format!("SELECT o.document FROM operations o JOIN runs r ON r.id=o.run_id
        WHERE o.state IN ('waiting-task','unknown') AND o.document->>'$.task.domain' IN
          ('database','database-provision','website','container-app-build','docker-image-pull','docker-container-operation')
          AND {OWNED_WORKFLOW_RECEIPT}
          AND (julianday(o.document->>'$.recovery.nextCheckAt') IS NULL
          OR julianday(o.document->>'$.recovery.nextCheckAt')<=julianday(?1))
          AND NOT EXISTS(SELECT 1 FROM execution_barriers b WHERE b.operation_id=o.id
            AND (b.state='reconciled' OR json_type(b.document,'$.reconciliation')='object'))
        ORDER BY o.rowid"),
        )
        .map_err(io::Error::other)?;
    let rows = query
        .query_map([at], |row| row.get::<_, String>(0))
        .map_err(io::Error::other)?;
    rows.map(|row| Ok(RawValue::from_string(row.map_err(io::Error::other)?)?))
        .collect()
}

pub(in crate::harness::sessionstore::sqlite) fn record_task_observation(
    db: &Connection,
    expected: &RawValue,
    observation: Option<&TaskObservation>,
    at: &str,
) -> io::Result<bool> {
    let expected: Operation = serde_json::from_str(expected.get())?;
    type TaskRecord = (String, String, String, i64, String);
    let current: Option<TaskRecord> = db
        .query_row(
            &format!("SELECT o.document,o.state,o.model_request_id,o.call_index,r.document FROM operations o
         JOIN runs r ON r.id=o.run_id WHERE o.id=?1 AND o.run_id=?2
           AND o.state IN ('waiting-task','unknown')
           AND {OWNED_WORKFLOW_RECEIPT}
           AND r.document->>'$.status'=r.state AND COALESCE(r.document->>'$.workflowId','')=r.workflow_id
           AND NOT EXISTS(SELECT 1 FROM execution_barriers b WHERE b.operation_id=o.id
             AND (b.state='reconciled' OR json_type(b.document,'$.reconciliation')='object'))"),
            params![expected.id, expected.run_id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
        )
        .optional()
        .map_err(io::Error::other)?;
    let Some((raw, status, model, index, run)) = current else {
        return Ok(false);
    };
    let operation: Operation = serde_json::from_str(&raw)?;
    let Some(original) = expected.domain_task() else {
        return Ok(false);
    };
    let Some(task) = operation.domain_task() else {
        return Ok(false);
    };
    let observed = observation.map(|observed| &observed.reference);
    if operation.id != expected.id
        || operation.run_id != expected.run_id
        || operation.status != status
        || operation.dispatch_id != expected.dispatch_id
        || operation.arguments_json != expected.arguments_json
        || operation.call_id != expected.call_id
        || (task != original && Some(&task) != observed)
        || observed.is_some_and(|observed| {
            !operation.matches_observation(observed) || !expected.matches_observation(observed)
        })
    {
        return Ok(false);
    }
    let mut run: ModelRun = serde_json::from_str(&run)?;
    if run.id != operation.run_id {
        return Err(invalid("异步任务与运行身份不符"));
    }
    let workflow = !run.workflow_id.is_empty();
    let now = parse_time(at)?;
    let mut recovery = operation.recovery.clone();
    let mut failure_since = operation.task_observation_failed_at.clone();
    let result = match observation.map(|o| (&o.outcome, o.receipt.as_deref())) {
        Some((TaskOutcome::Succeeded | TaskOutcome::SucceededWithEvidence(_), receipt)) => {
            Some((false, None, receipt))
        }
        Some((TaskOutcome::Failed(err), receipt)) => Some((false, Some(err.clone()), receipt)),
        Some((TaskOutcome::Unknown(err), receipt)) => Some((true, Some(err.clone()), receipt)),
        Some((TaskOutcome::Running, _)) => {
            failure_since.clear();
            None
        }
        None if status == "waiting-task" && failure_since.is_empty() => {
            failure_since = at.into();
            None
        }
        None if status == "waiting-task"
            && now - parse_time(&failure_since)? >= Duration::seconds(30) =>
        {
            Some((
                true,
                Some(Failure::new(
                    "task-observation-unavailable",
                    "任务状态无法确认，须核实实际状态，禁止自动重投",
                )),
                None,
            ))
        }
        None => None,
    };
    let active = can_resume(db, &run)?;
    if !workflow && result.as_ref().is_some_and(|(unknown, _, _)| *unknown) && recovery.is_none() {
        recovery = Some(Recovery {
            operation_id: operation.id.clone(),
            tool: operation.tool().into(),
            started_at: at.into(),
            deadline: format_time(now + Duration::minutes(2))?,
            next_check_at: String::new(),
            checks: 0,
            status: "verifying".into(),
            message: "正在核实操作是否结束及实际变更，期间不重复提交".into(),
        });
    }
    if let Some(recovery) = &mut recovery {
        if result.as_ref().is_some_and(|(unknown, _, _)| !unknown) {
            recovery.status = "recovered".into();
            recovery.message = if active {
                "已取得可信结束回执，恢复任务判断"
            } else {
                "已补齐可信结束回执，原运行状态保持不变"
            }
            .into();
            recovery.next_check_at.clear();
        } else if !workflow {
            defer(recovery, &run, now)?;
        }
    }
    if let Some(bound) = observed.filter(|bound| **bound != task) {
        db.execute(
            "UPDATE operations SET document=json_set(document,'$.task',json(?2)) WHERE id=?1",
            params![operation.id, encode(bound)?],
        )
        .map_err(io::Error::other)?;
    }
    if failure_since != operation.task_observation_failed_at || recovery.is_some() {
        let at_failure = (!failure_since.is_empty()).then_some(failure_since.as_str());
        db.execute(
            "UPDATE operations SET document=json_patch(document,json_object(
             'taskObservationFailedAt',?2,'recovery',json(?3))) WHERE id=?1",
            params![
                operation.id,
                at_failure,
                recovery.as_ref().map(encode).transpose()?
            ],
        )
        .map_err(io::Error::other)?;
    }
    let recovery = recovery.as_ref();
    let Some((unknown, failure, receipt)) = result else {
        if let Some(recovery) = recovery.filter(|_| run.status == "waiting-recovery" && active) {
            if recovery.status == "unresolved" {
                interrupt(db, &run, at, recovery)?;
            } else {
                update_recovery(db, &run.id, recovery)?;
            }
        }
        return Ok(false);
    };
    let recorded = RecordedCall::read(db, &operation, &model, index)?;
    if status == "unknown"
        && unknown
        && recorded.settled
        && recorded.error_matches(failure.as_ref())
    {
        if let Some(recovery) = recovery.filter(|_| run.status == "waiting-recovery" && active) {
            if recovery.status == "unresolved" {
                interrupt(db, &run, at, recovery)?;
            } else {
                update_recovery(db, &run.id, recovery)?;
            }
        }
        return Ok(false);
    }
    let old_bytes = if status == "unknown" && recorded.settled {
        recorded.result_bytes
    } else {
        0
    };
    let waiting = workflow_recovery::task_receipt::BoundRun::load(db, &run)?;
    let (receipt, failure, used) = bounded_receipt(&run, old_bytes, receipt, failure, unknown)?;
    if workflow {
        let previous = if recorded.settled {
            old_bytes
        } else {
            run.limits.result_bytes
        };
        workflow_recovery::settle_result_bytes(
            db,
            &run.workflow_id,
            previous,
            receipt.len() as i64,
        )?;
    }
    let call_status = if unknown {
        "interrupted"
    } else if failure.is_some() {
        "failed"
    } else {
        "succeeded"
    };
    let task_state = match observation.map(|o| &o.outcome) {
        Some(TaskOutcome::Succeeded | TaskOutcome::SucceededWithEvidence(_)) => "succeeded",
        Some(TaskOutcome::Failed(_)) => "failed",
        Some(TaskOutcome::Unknown(_)) => "unknown",
        _ => "",
    };
    let state = if unknown { "unknown" } else { "completed" };
    let error = failure.as_ref().map(encode).transpose()?;
    let reserve = (unknown && run.resource_budget())
        .then(|| run.limits.result_bytes.saturating_sub(receipt.len() as i64))
        .filter(|n| *n > 0);
    let evidence = match observation.map(|o| &o.outcome) {
        Some(TaskOutcome::SucceededWithEvidence(evidence)) => Some(evidence),
        _ => failure.as_ref().and_then(|error| error.evidence.as_ref()),
    }
    .map(encode)
    .transpose()?;
    let updated: String = db.query_row("SELECT json_set(json_patch(
         json_remove(CASE WHEN ?8 THEN ?1 ELSE json_remove(?1,'$.modelContent') END,'$.error','$.evidence'),
         json_object('status',?2,'endedAt',?3,'error',json(?5),'evidence',json(?6),'reservedResultBytes',?7)),
         '$.result',json(?4))",
         params![recorded.document,call_status,at,receipt,error,evidence,reserve,recorded.settled], |row| row.get(0))
        .map_err(io::Error::other)?;
    retirement::save_terminal_call(db, &operation.call_id, call_status, &updated)?;
    db.execute("UPDATE operations SET state=?2,document=json_patch(json_remove(document,'$.error'),json_object(
        'status',?2,'endedAt',?3,'error',json(?4),'pendingResult',NULL,'taskObservationFailedAt',NULL)) WHERE id=?1",
        params![operation.id,state,at,error]).map_err(io::Error::other)?;
    settle_protection(db, &operation.id, at, unknown)?;

    let next = index
        .checked_add(1)
        .ok_or_else(|| invalid("模型调用游标超出范围"))?;
    run.last_seq = tool_execution::append_event(
        db,
        &run,
        "call/finished",
        at,
        &operation.call_id,
        recorded.step,
        json!({"operationId":operation.id,"status":call_status,"domainTaskState":task_state}),
    )?;
    // An observed result can close protection on an inactive run without advancing its cursor.
    let cursor =
        (active || waiting.is_some()).then(|| json!({"responseId":model,"callIndex":next}));
    db.execute("UPDATE runs SET document=json_set(CASE WHEN ?4 IS NULL THEN document
        ELSE json_set(document,'$.resume',json(?4)) END,'$.lastSeq',?2,'$.usage.resultBytes',?3) WHERE id=?1",
        params![run.id,run.last_seq,used,cursor.as_ref().map(encode).transpose()?]).map_err(io::Error::other)?;

    if let Some(recovery) = recovery {
        let kind = if unknown {
            "recovery/waiting"
        } else {
            "recovery/recovered"
        };
        if !unknown || active && supports_recovery(&run) {
            record_recovery(db, &mut run, at, kind, recovery)?;
        }
    }
    if let Some(waiting) = waiting {
        return waiting.settle(
            db,
            &mut run,
            workflow_recovery::task_receipt::Receipt {
                call_id: &operation.call_id,
                tool: operation.tool(),
                model_request: &model,
                step_index: recorded.step,
                value: receipt,
                failure: failure.as_ref(),
                unknown,
            },
            at,
        );
    }
    if active && unknown {
        if let Some(recovery) = recovery {
            if !supports_recovery(&run) || recovery.status == "unresolved" {
                interrupt(db, &run, at, recovery)?;
            } else {
                db.execute(
                    "UPDATE runs SET state='waiting-recovery', document=json_set(document,
                    '$.status','waiting-recovery','$.phase','waiting-recovery') WHERE id=?",
                    [&run.id],
                )
                .map_err(io::Error::other)?;
            }
        }
    } else if active && !tool_execution::has_unsettled(db, &run.id)? {
        db.execute(
            "UPDATE runs SET state='queued', document=json_set(json_remove(document,
            '$.error','$.wait','$.pendingResult','$.endedAt','$.endReason'),
            '$.status','queued','$.phase','queued') WHERE id=?1",
            [&run.id],
        )
        .map_err(io::Error::other)?;
        return Ok(true);
    }
    Ok(false)
}

struct RecordedCall {
    document: String,
    step: i64,
    result_bytes: i64,
    settled: bool,
    code: Option<String>,
    message: Option<String>,
}

impl RecordedCall {
    fn read(db: &Connection, operation: &Operation, model: &str, index: i64) -> io::Result<Self> {
        db.query_row("SELECT c.document,c.step_index,
            COALESCE(length(CAST(c.document->'$.result' AS BLOB)),0),
            EXISTS(SELECT 1 FROM run_events e WHERE e.run_id=c.run_id
                AND e.document->>'$.type'='call/finished' AND e.document->>'$.callId'=c.id),
            c.document->>'$.error.code',c.document->>'$.error.message'
            FROM calls c WHERE c.id=?1 AND c.run_id=?2 AND c.document->>'$.operationId'=?3
              AND COALESCE(c.document->>'$.modelRequestId','')=?4 AND ?5>=0 AND c.state IN ('running','interrupted')",
            params![operation.call_id,operation.run_id,operation.id,model,index], |r| Ok(Self {
                document:r.get(0)?, step:r.get(1)?, result_bytes:r.get(2)?, settled:r.get(3)?,
                code:r.get(4)?, message:r.get(5)?,
            })).optional().map_err(io::Error::other)?
            .ok_or_else(|| invalid("异步任务缺少对应的工具调用记录"))
    }

    fn error_matches(&self, failure: Option<&Failure>) -> bool {
        failure.is_some_and(|f| {
            self.code.as_deref() == Some(&f.code) && self.message.as_deref() == Some(&f.message)
        })
    }
}

fn bounded_receipt<'a>(
    run: &ModelRun,
    old_bytes: i64,
    receipt: Option<&'a RawValue>,
    mut failure: Option<Failure>,
    unknown: bool,
) -> io::Result<(&'a str, Option<Failure>, i64)> {
    let base = run
        .usage
        .result_bytes
        .checked_sub(old_bytes)
        .filter(|n| *n >= 0)
        .ok_or_else(|| invalid("异步任务回执计量无效"))?;
    let mut receipt = receipt.map_or("null", RawValue::get);
    let mut bytes = receipt.len() as i64;
    let mut limit_error = None;
    if bytes > run.limits.result_bytes {
        limit_error = Some(("result-too-large", "任务结果超过容量限制"));
        receipt = "null";
        bytes = 4;
    }
    if !run.continuous() && base.saturating_add(bytes) > run.limits.run_result_bytes {
        limit_error = Some(("result-budget", "运行结果总量达到上限"));
        receipt = "null";
        bytes = 4;
    }
    if let Some((code, message)) = limit_error.filter(|_| !unknown) {
        let mut limited = Failure::new(code, message);
        limited.evidence = failure.and_then(|error| error.evidence);
        failure = Some(limited);
    }
    Ok((
        receipt,
        failure,
        base.checked_add(bytes)
            .ok_or_else(|| invalid("异步任务回执计量超出范围"))?,
    ))
}

fn settle_protection(db: &Connection, operation: &str, at: &str, unknown: bool) -> io::Result<()> {
    let status = if unknown { "unknown" } else { "confirmed" };
    db.execute(
        "UPDATE execution_barriers SET state=?2,document=json_set(document,'$.status',?2)
        WHERE operation_id=?1 AND state IN ('dispatched','unknown')",
        params![operation, status],
    )
    .map_err(io::Error::other)?;
    let (state, ended) = if unknown {
        ("unknown", None)
    } else {
        ("released", Some(at))
    };
    db.execute(
        "UPDATE resource_leases SET state=?2,document=json_patch(document,
        json_object('state',?2,'endedAt',?3,'decision',NULL,'evidence',NULL))
        WHERE operation_id=?1 AND state IN ('held','unknown')",
        params![operation, state, ended],
    )
    .map_err(io::Error::other)?;
    Ok(())
}

fn can_resume(db: &Connection, run: &ModelRun) -> io::Result<bool> {
    if !matches!(
        run.status.as_str(),
        "waiting-task" | "waiting-recovery" | "recovery-required"
    ) || run.policy_frozen
        || !run.cancel_requested_at.is_empty()
        || !run.superseded_by_run_id.is_empty()
        || run.session_id.is_empty()
    {
        return Ok(false);
    }
    db.query_row(
        "SELECT EXISTS(SELECT 1 FROM runs r JOIN sessions s
        ON s.id=r.session_id AND s.active_run_id=r.id AND s.active_workflow_id=''
        JOIN tasks t ON t.id=r.task_id AND t.session_id=s.id
        WHERE r.id=?1 AND r.state=?2 AND t.document->>'$.kind'='agent'
        AND NOT EXISTS(SELECT 1 FROM context_exclusions WHERE kind='run' AND id=r.id))",
        params![run.id, run.status],
        |r| r.get(0),
    )
    .map_err(io::Error::other)
}

fn supports_recovery(run: &ModelRun) -> bool {
    run.driver_version == "v2"
        && matches!(
            run.recovery_policy.as_str(),
            "evidence-recovery/v1" | "evidence-recovery/v2"
        )
}

fn defer(recovery: &mut Recovery, run: &ModelRun, now: OffsetDateTime) -> io::Result<()> {
    let expired = now >= parse_time(&recovery.deadline)?;
    if expired && !run.continuous() {
        recovery.status = "unresolved".into();
        recovery.message = "自动核实已超过两分钟，仍缺少可信结束证据；请核实实际状态后继续".into();
    }
    recovery.checks = recovery.checks.saturating_add(1);
    let delay = if expired {
        if run.continuous() {
            recovery.message =
                "仍缺少可信结束证据，已保留保护并每两分钟核实；不会重复派发原操作".into();
        }
        120
    } else {
        (1 << recovery.checks.min(4)).min(15)
    };
    recovery.next_check_at = format_time(now + Duration::seconds(delay))?;
    Ok(())
}

fn update_recovery(db: &Connection, run: &str, recovery: &Recovery) -> io::Result<()> {
    db.execute(
        "UPDATE runs SET document=json_set(document,'$.recovery',json(?2)) WHERE id=?1",
        params![run, encode(recovery)?],
    )
    .map_err(io::Error::other)?;
    Ok(())
}

fn record_recovery(
    db: &Connection,
    run: &mut ModelRun,
    at: &str,
    kind: &str,
    recovery: &Recovery,
) -> io::Result<()> {
    let seq = run.next_sequence()?;
    chat::recovery::event(
        db,
        &run.id,
        seq,
        kind,
        at,
        Some(serde_json::to_value(recovery)?),
    )?;
    run.last_seq = seq.to_string();
    db.execute("UPDATE runs SET document=json_set(document,'$.recovery',json(?2),'$.lastSeq',?3) WHERE id=?1",
        params![run.id,encode(recovery)?,run.last_seq]).map_err(io::Error::other)?;
    Ok(())
}

fn interrupt(db: &Connection, run: &ModelRun, at: &str, recovery: &Recovery) -> io::Result<()> {
    let seq = run.next_sequence()?;
    let failure = Failure::new("outcome-unknown", &recovery.message);
    chat::recovery::event(
        db,
        &run.id,
        seq,
        "run/interrupted",
        at,
        Some(serde_json::to_value(&failure)?),
    )?;
    db.execute("UPDATE runs SET state='interrupted',ended_at=?2,document=json_set(document,
        '$.status','interrupted','$.phase','completed','$.memoryStatus','stale','$.error',json(?3),
        '$.endReason','outcome-unknown','$.endedAt',?2,'$.lastSeq',?4,'$.recovery',json(?5)) WHERE id=?1",
        params![run.id,at,encode(&failure)?,seq.to_string(),encode(recovery)?]).map_err(io::Error::other)?;
    let mut session =
        store::read_session(db, &run.session_id)?.ok_or_else(|| invalid("异步任务会话已变化"))?;
    session.active_run_id.clear();
    session.last_activity_at = at.into();
    store::save_session(db, &session)?;
    retirement_report::save_terminal_result(db, &run.id)
}

fn parse_time(value: &str) -> io::Result<OffsetDateTime> {
    OffsetDateTime::parse(value, &Rfc3339).map_err(io::Error::other)
}

fn format_time(value: OffsetDateTime) -> io::Result<String> {
    value.format(&Rfc3339).map_err(io::Error::other)
}
