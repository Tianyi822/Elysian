use super::{history, retirement, retirement_report, store, tool_execution};
use crate::harness::{
    dispatch::{frozen_builtin, runnable_chat_digest},
    state::{
        batch::reject,
        batch_execution::Failure,
        chat::encode,
        model_request::ModelRun,
        random_id,
        tool_execution::{Approval, Operation},
    },
};
use rusqlite::{Connection, OptionalExtension, params};
use serde_json::{json, value::RawValue};
use std::io;
use time::{Duration, OffsetDateTime, format_description::well_known::Rfc3339};

pub(super) fn list(db: &Connection, workflow: &str, run: &str) -> io::Result<Vec<Box<RawValue>>> {
    let mut query = db
        .prepare(
            "SELECT a.document FROM approvals a JOIN runs r ON r.id=a.run_id
         WHERE (?1='' OR r.workflow_id=?1) AND (?2='' OR a.run_id=?2)
         ORDER BY a.state NOT IN ('pending','approved'), a.rowid DESC LIMIT 200",
        )
        .map_err(io::Error::other)?;
    let rows = query
        .query_map(params![workflow, run], |row| row.get::<_, String>(0))
        .map_err(io::Error::other)?;
    rows.map(|row| Ok(RawValue::from_string(row.map_err(io::Error::other)?)?))
        .collect()
}

pub(super) fn request(
    db: &Connection,
    run: &ModelRun,
    operation: &mut Operation,
    at: &str,
) -> io::Result<()> {
    let pending: i64 = db
        .query_row(
            "SELECT count(*) FROM approvals WHERE state='pending'",
            [],
            |row| row.get(0),
        )
        .map_err(io::Error::other)?;
    if pending >= 32 {
        return Err(reject(429, "approvals-full", "待审批运行已达 32 个上限"));
    }
    operation.approval_id = random_id()?;
    operation.status = "waiting-approval".into();
    operation.policy = "approval-required".into();
    let original = encode(operation)?;
    tool_execution::save_operation(db, operation, &original)?;
    let approval = Approval {
        kind: "operation".into(),
        id: operation.approval_id.clone(),
        run_id: run.id.clone(),
        operation_id: operation.id.clone(),
        status: "pending".into(),
        created_at: operation.created_at.clone(),
        expires_at: (parse(at)? + Duration::hours(24))
            .format(&Rfc3339)
            .map_err(io::Error::other)?,
        decision: String::new(),
        decided_at: String::new(),
        operation: RawValue::from_string(original)?,
    };
    db.execute(
        "INSERT INTO approvals(id,operation_id,run_id,state,expires_at,document)
        VALUES(?1,?2,?3,'pending',?4,?5)",
        params![
            approval.id,
            operation.id,
            run.id,
            approval.expires_at,
            encode(&approval)?
        ],
    )
    .map_err(io::Error::other)?;
    let sequence = event(db, run, "approval/request", &approval, at)?;
    db.execute(
        "UPDATE runs SET state='waiting-approval',document=json_set(document,
        '$.status','waiting-approval','$.phase','waiting-approval','$.lastSeq',?2,
        '$.resume',json_object('responseId',?3,'callIndex',?4)) WHERE id=?1",
        params![
            run.id,
            sequence,
            operation.model_request_id,
            i64::try_from(operation.call_index).map_err(io::Error::other)?
        ],
    )
    .map_err(io::Error::other)?;
    Ok(())
}

pub(super) fn check(db: &Connection, operation: &Operation, at: &str) -> io::Result<()> {
    let (_, approval) = read(db, &operation.approval_id)?;
    if approval.status != "approved"
        || approval.decision != "approved"
        || parse(&approval.expires_at)? <= parse(at)?
        || !approval.binds(&RawValue::from_string(encode(operation)?)?)
    {
        return Err(reject(409, "approval-invalid", "审批已失效或操作发生变化"));
    }
    Ok(())
}

pub(super) fn consume(db: &Connection, id: &str) -> io::Result<()> {
    transition(db, id, "approved", "consumed", None)?;
    Ok(())
}

pub(super) fn decide(
    db: &Connection,
    id: &str,
    decision: &str,
    at: &str,
) -> io::Result<Box<RawValue>> {
    if !matches!(decision, "approved" | "denied") {
        return Err(reject(
            400,
            "invalid-decision",
            "审批决定必须为 approved 或 denied",
        ));
    }
    let (raw, approval) = read(db, id)?;
    if approval.decision == decision {
        return Ok(raw);
    }
    if approval.status != "pending" || parse(&approval.expires_at)? <= parse(at)? {
        return Err(conflict());
    }
    let Some(run) = waiting_run(db, &approval, "waiting-approval")? else {
        return Err(reject(409, "run-state-conflict", "运行已不在审批等待状态"));
    };
    if decision == "approved" && history::queued_count(db)? as i64 >= run.limits.queue_capacity {
        return Err(reject(429, "queue-full", "任务队列已满，审批保持待处理"));
    }
    let result = transition(db, id, "pending", decision, Some((decision, at)))?;
    let kind = if decision == "approved" {
        "approval/approved"
    } else {
        "approval/denied"
    };
    let sequence = event(db, &run, kind, &approval, at)?;
    if decision == "approved" {
        db.execute(
            "UPDATE runs SET state='queued',document=json_set(document,
            '$.status','queued','$.phase','queued','$.lastSeq',?2) WHERE id=?1",
            params![run.id, sequence],
        )
        .map_err(io::Error::other)?;
    } else {
        fail(
            db,
            &run,
            &sequence,
            at,
            Failure::new("approval-denied", "操作者拒绝本次操作，运行已结束"),
        )?;
    }
    Ok(result)
}

pub(super) fn expire(db: &Connection, at: &str) -> io::Result<usize> {
    let mut query = db.prepare("SELECT a.id FROM approvals a JOIN runs r ON r.id=a.run_id
        WHERE a.state IN ('pending','approved') AND r.workflow_id=''
          AND a.document->>'$.operation.capability.name'=?1 AND julianday(a.expires_at)<=julianday(?2)")
        .map_err(io::Error::other)?;
    let ids = query
        .query_map(params![crate::harness::reconciliation::TOOL, at], |row| {
            row.get::<_, String>(0)
        })
        .and_then(|rows| rows.collect::<rusqlite::Result<Vec<_>>>())
        .map_err(io::Error::other)?;
    for id in &ids {
        let (_, approval) = read(db, id)?;
        transition(
            db,
            id,
            &approval.status,
            "expired",
            Some((&approval.decision, at)),
        )?;
        let states = if approval.status == "pending" {
            &["waiting-approval"][..]
        } else {
            &["queued", "waiting-resource"][..]
        };
        for state in states {
            if let Some(run) = waiting_run(db, &approval, state)? {
                let seq = event(db, &run, "approval/expired", &approval, at)?;
                fail(
                    db,
                    &run,
                    &seq,
                    at,
                    Failure::new("approval-expired", "审批已过期，运行已结束"),
                )?;
                break;
            }
        }
    }
    Ok(ids.len())
}

fn waiting_run(db: &Connection, approval: &Approval, state: &str) -> io::Result<Option<ModelRun>> {
    let raw: Option<(String, String, String)> = db
        .query_row(
            "SELECT r.document,o.document,r.document->'$.snapshot' FROM runs r
         JOIN operations o ON o.run_id=r.id AND o.id=?2
         JOIN sessions s ON s.id=r.session_id AND s.active_run_id=r.id
         WHERE r.id=?1 AND r.state=?3 AND r.workflow_id='' AND s.active_workflow_id=''
           AND o.state IN ('waiting-approval','waiting-resource')",
            params![approval.run_id, approval.operation_id, state],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .optional()
        .map_err(io::Error::other)?;
    let Some((run, operation, snapshot)) = raw else {
        return Ok(None);
    };
    let run: ModelRun = serde_json::from_str(&run)?;
    let operation = RawValue::from_string(operation)?;
    let proposed: Operation = serde_json::from_str(operation.get())?;
    let capability: serde_json::Value = serde_json::from_str(proposed.capability.get())?;
    let Some(name) = capability["name"].as_str() else {
        return Ok(None);
    };
    let snapshot = RawValue::from_string(snapshot)?;
    if run.status != state
        || run.policy_frozen
        || !run.cancel_requested_at.is_empty()
        || !run.superseded_by_run_id.is_empty()
        || !approval.binds(&operation)
        || runnable_chat_digest(&snapshot, &run.session_id).is_none()
        || frozen_builtin(&snapshot, &run.session_id, name)
            .ok()
            .and_then(|frozen| frozen.write_decision())
            != Some("human-approval")
    {
        return Ok(None);
    }
    Ok(Some(run))
}

fn read(db: &Connection, id: &str) -> io::Result<(Box<RawValue>, Approval)> {
    let record: Option<(String, String)> = db
        .query_row(
            "SELECT state,document FROM approvals WHERE id=?",
            [id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()
        .map_err(io::Error::other)?;
    let (state, raw) = record.ok_or(io::ErrorKind::NotFound)?;
    let approval: Approval = serde_json::from_str(&raw).map_err(|_| conflict())?;
    if approval.id != id || approval.status != state {
        return Err(conflict());
    }
    Ok((RawValue::from_string(raw)?, approval))
}

fn transition(
    db: &Connection,
    id: &str,
    before: &str,
    after: &str,
    decision: Option<(&str, &str)>,
) -> io::Result<Box<RawValue>> {
    let (decision, at) = decision.unzip();
    let raw: String = db
        .query_row(
            "UPDATE approvals SET state=?3,document=json_set(
        CASE WHEN ?5 IS NULL THEN document
             WHEN ?4='' THEN json_set(document,'$.decidedAt',?5)
             ELSE json_set(document,'$.decision',?4,'$.decidedAt',?5) END,'$.status',?3)
        WHERE id=?1 AND state=?2 RETURNING document",
            params![id, before, after, decision, at],
            |row| row.get(0),
        )
        .optional()
        .map_err(io::Error::other)?
        .ok_or_else(conflict)?;
    Ok(RawValue::from_string(raw)?)
}

fn event(
    db: &Connection,
    run: &ModelRun,
    kind: &str,
    approval: &Approval,
    at: &str,
) -> io::Result<String> {
    let seq = run.next_sequence()?;
    let raw = encode(
        &json!({"runId":run.id,"seq":seq.to_string(),"type":kind,"at":at,
        "data":{"approvalId":approval.id,"operationId":approval.operation_id}}),
    )?;
    db.execute(
        "INSERT INTO run_events(run_id,seq,document) VALUES(?,?,?)",
        params![run.id, seq, raw],
    )
    .map_err(io::Error::other)?;
    Ok(seq.to_string())
}

fn fail(db: &Connection, run: &ModelRun, seq: &str, at: &str, failure: Failure) -> io::Result<()> {
    retirement::release_waiters(db, &run.id, at)?;
    db.execute(
        "UPDATE runs SET state='failed',ended_at=?2,document=json_set(document,
        '$.status','failed','$.phase','completed','$.memoryStatus','stale',
        '$.endReason',?3,'$.error',json(?4),'$.lastSeq',?5,'$.endedAt',?2) WHERE id=?1",
        params![run.id, at, failure.code, encode(&failure)?, seq],
    )
    .map_err(io::Error::other)?;
    let mut session = store::read_session(db, &run.session_id)?.ok_or_else(conflict)?;
    if session.active_run_id != run.id {
        return Err(conflict());
    }
    session.active_run_id.clear();
    session.last_activity_at = at.into();
    store::save_session(db, &session)?;
    retirement_report::save_terminal_result(db, &run.id)
}

fn parse(at: &str) -> io::Result<OffsetDateTime> {
    OffsetDateTime::parse(at, &Rfc3339).map_err(io::Error::other)
}

fn conflict() -> io::Error {
    reject(409, "decision-conflict", "审批已处理、过期或撤销")
}
