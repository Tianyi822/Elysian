use super::{history, retirement, retirement_report, store, tool_execution};
use crate::harness::{
    dispatch::{
        frozen_builtin, frozen_mcp, frozen_script, frozen_workspace, operation_access_digest,
        runnable_chat_digest,
    },
    state::{
        batch::reject,
        batch_execution::Failure,
        chat::encode,
        model_request::ModelRun,
        random_id,
        tool_execution::{
            AccessDecision, Approval, Operation, OperationAuthorization, RuntimePreparation,
        },
        valid_request_id,
    },
};
use rusqlite::{Connection, OptionalExtension, params};
use serde_json::{json, value::RawValue};
use std::io;
use time::{Duration, OffsetDateTime, format_description::well_known::Rfc3339};

pub(super) fn list(db: &Connection, workflow: &str, run: &str) -> io::Result<Vec<Box<RawValue>>> {
    let mut query = db
        .prepare(
            "SELECT CASE WHEN a.state='consumed' AND o.state='dispatched'
                        AND o.document->>'$.preparation.state'='pulling'
                    THEN json_set(a.document,'$.operation.preparation',o.document->'$.preparation',
                        '$.status','approved')
                    WHEN o.document->'$.preparation' IS NOT NULL
                    THEN json_set(a.document,'$.operation.preparation',o.document->'$.preparation')
                    ELSE a.document END
         FROM approvals a JOIN runs r ON r.id=a.run_id
         LEFT JOIN operations o ON o.id=a.operation_id AND o.run_id=r.id
           AND a.id=o.document->>'$.approvalId'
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
    save_request(db, run, operation, at, "approval/request")
}

pub(super) fn renew_runtime(
    db: &Connection,
    run: &ModelRun,
    operation: &mut Operation,
    preparation: RuntimePreparation,
    needs_download: bool,
    at: &str,
    event: &str,
) -> io::Result<()> {
    if !operation.approval_id.is_empty() {
        let (_, previous) = read(db, &operation.approval_id)?;
        if !previous.binds(&RawValue::from_string(encode(operation)?)?) {
            return Err(access_changed());
        }
        transition(db, &operation.approval_id, "approved", "revoked", None)?;
    }
    operation.authorization = None;
    operation.decision_source = "human-approval".into();
    let mut access = operation.access.take().ok_or_else(access_changed)?;
    access.revision = access.revision.checked_add(1).ok_or_else(access_changed)?;
    access.reason = preparation.error.clone();
    if preparation.state == "unknown" {
        access
            .reason
            .push_str("；再次确认只核实本机镜像，未确认前不会重新下载或执行。");
    }
    if needs_download {
        let runtime = access.runtime.as_ref().ok_or_else(access_changed)?;
        let mut runtime: serde_json::Value = serde_json::from_str(runtime.get())?;
        runtime["requiresDownload"] = true.into();
        access.runtime = Some(RawValue::from_string(encode(&runtime)?)?);
    }
    access.digest = operation_access_digest(operation, &access).map_err(|_| access_changed())?;
    operation.access = Some(access);
    operation.preparation = Some(preparation);
    save_request(db, run, operation, at, event)
}

fn save_request(
    db: &Connection,
    run: &ModelRun,
    operation: &mut Operation,
    at: &str,
    kind: &str,
) -> io::Result<()> {
    operation.approval_id = random_id()?;
    operation.status = "waiting-approval".into();
    operation.policy = "approval-required".into();
    let original = encode(operation)?;
    tool_execution::save_operation(db, operation, &original)?;
    let approval = Approval {
        access: operation.access.clone(),
        access_decision: None,
        kind: "operation".into(),
        id: operation.approval_id.clone(),
        run_id: run.id.clone(),
        workflow: operation.workflow.clone(),
        operation_id: operation.id.clone(),
        status: "pending".into(),
        created_at: at.into(),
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
    let sequence = event(db, run, kind, &approval, at)?;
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
    super::workflow_recovery::operation::sync(db, run, "waiting-approval", at)?;
    Ok(())
}

/// Returns false only for a recorded denial that still binds to this exact operation.
pub(super) fn check(db: &Connection, operation: &Operation, at: &str) -> io::Result<bool> {
    let (_, approval) = read(db, &operation.approval_id)?;
    if !approval.binds(&RawValue::from_string(encode(operation)?)?) {
        return Err(reject(409, "approval-invalid", "审批已失效或操作发生变化"));
    }
    if let Some(access) = &operation.access {
        let request = approval.access.as_ref().ok_or_else(access_changed)?;
        let input = approval
            .access_decision
            .as_ref()
            .ok_or_else(access_changed)?;
        if request.digest != access.digest
            || input.expected_digest != access.digest
            || input.expected_revision != access.revision
            || !valid_request_id(&input.request_id)
            || operation_access_digest(operation, request).as_deref() != Ok(access.digest.as_str())
        {
            return Err(access_changed());
        }
        if approval.status == "denied"
            && approval.decision == "denied"
            && input.decision == "denied"
            && operation.authorization.is_none()
        {
            return Ok(false);
        }
        if operation
            .authorization
            .as_ref()
            .is_none_or(|authorization| {
                authorization.id != operation.id
                    || authorization.digest != access.digest
                    || authorization.decision != input.decision
                    || !matches!(input.decision.as_str(), "once" | "session")
            })
        {
            return Err(access_changed());
        }
    } else if approval.access.is_some() || approval.access_decision.is_some() {
        return Err(access_changed());
    }
    if approval.status != "approved"
        || approval.decision != "approved"
        || parse(&approval.expires_at)? <= parse(at)?
    {
        return Err(reject(409, "approval-invalid", "审批已失效或操作发生变化"));
    }
    Ok(true)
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
    if approval.access.is_some() {
        return Err(reject(
            400,
            "access-decision-required",
            "请通过运行时授权接口提交决定",
        ));
    }
    if approval.decision == decision {
        return Ok(raw);
    }
    if approval.status != "pending" || parse(&approval.expires_at)? <= parse(at)? {
        return Err(conflict());
    }
    if let Some(result) =
        super::workflow_recovery::approval::decide(db, &approval, &raw, decision, at)?
    {
        return Ok(result);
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
        enqueue(db, &run.id, &sequence)?;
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

pub(super) fn decide_access(
    db: &Connection,
    id: &str,
    input: &AccessDecision,
    at: &str,
) -> io::Result<Box<RawValue>> {
    if !valid_request_id(&input.request_id)
        || input.expected_revision < 1
        || input.expected_digest.is_empty()
        || !matches!(input.decision.as_str(), "once" | "session" | "denied")
    {
        return Err(reject(
            400,
            "invalid-access-decision",
            "授权决定或请求编号无效",
        ));
    }
    let (raw, approval) = read(db, id)?;
    let access = approval
        .access
        .as_ref()
        .ok_or_else(|| reject(400, "invalid-access-decision", "该审批不支持运行时授权"))?;
    if let Some(previous) = &approval.access_decision {
        return if previous == input {
            Ok(raw)
        } else {
            Err(conflict())
        };
    }
    if approval.status != "pending"
        || parse(&approval.expires_at)? <= parse(at)?
        || access.revision != input.expected_revision
        || access.digest != input.expected_digest
    {
        return Err(reject(
            409,
            "access-conflict",
            "授权申请已变化、过期或处理，请重新读取",
        ));
    }
    let Some(run) = waiting_run(db, &approval, "waiting-approval")? else {
        return Err(reject(409, "run-state-conflict", "运行已不在授权等待状态"));
    };
    let snapshot = run
        .snapshot
        .as_ref()
        .filter(|snapshot| snapshot.authorization_mode == "on-demand")
        .ok_or_else(|| reject(409, "run-state-conflict", "运行已不在授权等待状态"))?;
    if input.decision == "session"
        && (snapshot.policy_version == "permission-modes/v2" || !access.session_allowed)
    {
        return Err(reject(
            400,
            "session-authorization-denied",
            "该操作只能授权本次",
        ));
    }
    if history::queued_count(db)? as i64 >= run.limits.queue_capacity {
        return Err(reject(429, "queue-full", "任务队列已满，授权保持待处理"));
    }
    let current: String = db.query_row(
        "SELECT document FROM operations WHERE run_id=?1 AND id=?2 AND state='waiting-approval'",
        params![run.id, approval.operation_id],
        |row| row.get(0),
    ).optional().map_err(io::Error::other)?.ok_or_else(access_changed)?;
    let operation: Operation = serde_json::from_str(&current)?;
    if operation.authorization.is_some()
        || operation.access.as_ref().is_none_or(|stored| {
            stored.digest != access.digest
                || operation_access_digest(&operation, stored).as_deref()
                    != Ok(access.digest.as_str())
        })
        || operation_access_digest(&operation, access).as_deref() != Ok(access.digest.as_str())
    {
        return Err(access_changed());
    }
    let status = if input.decision == "denied" {
        "denied"
    } else {
        let session_authorization_id = if input.decision == "session" {
            remember(db, &run, &operation, access, at)?
        } else {
            String::new()
        };
        let authorization = OperationAuthorization {
            id: operation.id.clone(),
            digest: access.digest.clone(),
            decision: input.decision.clone(),
            session_authorization_id,
            created_at: at.into(),
        };
        db.execute(
            "UPDATE operations SET document=json_set(document,'$.authorization',json(?2))
            WHERE id=?1 AND state='waiting-approval'",
            params![operation.id, encode(&authorization)?],
        )
        .map_err(io::Error::other)?;
        "approved"
    };
    let result: String = db.query_row(
        "UPDATE approvals SET state=?2,document=json_set(document,'$.status',?2,'$.decision',?2,
         '$.decidedAt',?3,'$.accessDecision',json(?4)) WHERE id=?1 AND state='pending' RETURNING document",
        params![id, status, at, encode(input)?], |row| row.get(0),
    ).optional().map_err(io::Error::other)?.ok_or_else(conflict)?;
    let sequence = event(
        db,
        &run,
        &format!("access/{}", input.decision),
        &approval,
        at,
    )?;
    enqueue(db, &run.id, &sequence)?;
    Ok(RawValue::from_string(result)?)
}

fn remember(
    db: &Connection,
    run: &ModelRun,
    operation: &Operation,
    access: &crate::harness::state::tool_execution::Access,
    at: &str,
) -> io::Result<String> {
    let count: i64 = db
        .query_row(
            "SELECT count(*) FROM session_authorizations WHERE session_id=?1 AND state='active'",
            [&run.session_id],
            |row| row.get(0),
        )
        .map_err(io::Error::other)?;
    if count >= 128 {
        return Err(reject(
            429,
            "authorizations-full",
            "本会话允许项达到 128 条，请先撤回不需要的授权",
        ));
    }
    let id = random_id()?;
    let capability: serde_json::Value = serde_json::from_str(operation.capability.get())?;
    let name = capability["name"].as_str().ok_or_else(access_changed)?;
    let mut document = json!({"id":id,"sessionId":run.session_id,"revision":1,
        "status":"active","createdAt":at,"tool":name,"access":access});
    if let Some(execution) = &operation.execution {
        let execution: serde_json::Value = serde_json::from_str(execution.get())?;
        let profile = execution.get("profile").ok_or_else(access_changed)?;
        document["executionProfile"] = profile.clone();
    }
    db.execute(
        "INSERT INTO session_authorizations(id,session_id,scope_key,state,document) VALUES(?1,?2,?3,'active',?4)",
        params![id, run.session_id, access.scope_key, encode(&document)?],
    ).map_err(io::Error::other)?;
    Ok(id)
}

fn enqueue(db: &Connection, run: &str, sequence: &str) -> io::Result<()> {
    db.execute(
        "UPDATE runs SET state='queued',document=json_set(document,
        '$.status','queued','$.phase','queued','$.lastSeq',?2) WHERE id=?1",
        params![run, sequence],
    )
    .map_err(io::Error::other)?;
    Ok(())
}

fn access_changed() -> io::Error {
    reject(409, "access-changed", "待执行操作与授权申请不符")
}

pub(super) fn expire(db: &Connection, at: &str) -> io::Result<usize> {
    let mut query = db
        .prepare(
            "SELECT a.id,a.run_id,r.workflow_id FROM approvals a JOIN runs r ON r.id=a.run_id
        WHERE a.state IN ('pending','approved') AND julianday(a.expires_at)<=julianday(?1)
        ORDER BY a.rowid",
        )
        .map_err(io::Error::other)?;
    let ids = query
        .query_map([at], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
            ))
        })
        .and_then(|rows| rows.collect::<rusqlite::Result<Vec<_>>>())
        .map_err(io::Error::other)?;
    for (id, run, workflow) in &ids {
        if !workflow.is_empty() {
            super::workflow_recovery::expire_approval(db, id, run, workflow, at)?;
            continue;
        }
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
    let decision = if let Some(frozen) = frozen_mcp(&snapshot, &run.session_id, name) {
        let decision = if proposed.runtime_reapproval()
            || approval
                .access
                .as_ref()
                .is_some_and(|access| access.session_allowed)
        {
            Some("human-approval")
        } else {
            frozen.decision
        };
        decision.filter(|_| {
            proposed.snapshot_digest == frozen.digest() && frozen.matches_operation(&proposed)
        })
    } else if let Some(frozen) = frozen_script(&snapshot, &run.session_id, name) {
        (proposed.task_id == run.task_id
            && frozen.authorized(&proposed)
            && (!frozen.tool.is_skill()
                || !super::revocations::contains(
                    db,
                    "skill",
                    &frozen.tool.reference.id,
                    frozen.tool.reference.revision,
                )?))
        .then_some(proposed.decision_source.as_str())
    } else if let Some(frozen) = frozen_workspace(&snapshot, &run.session_id, name) {
        (proposed.task_id == run.task_id && frozen.authorized(&proposed)).then_some(frozen.decision)
    } else {
        frozen_builtin(&snapshot, &run.session_id, name)
            .ok()
            .and_then(|frozen| {
                if let Some(decision) = frozen.file_decision() {
                    frozen.checks_file(&proposed).then_some(decision)
                } else {
                    frozen.write_decision()
                }
            })
    };
    if run.status != state
        || run.policy_frozen
        || !run.cancel_requested_at.is_empty()
        || !run.superseded_by_run_id.is_empty()
        || !approval.binds(&operation)
        || super::revocations::frozen_grant(db, &snapshot)?
        || super::revocations::execution(db, proposed.execution.as_deref())?
        || runnable_chat_digest(&snapshot, &run.session_id).is_none()
        || decision != Some("human-approval")
    {
        return Ok(None);
    }
    Ok(Some(run))
}

pub(super) fn read(db: &Connection, id: &str) -> io::Result<(Box<RawValue>, Approval)> {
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

pub(super) fn transition(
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
