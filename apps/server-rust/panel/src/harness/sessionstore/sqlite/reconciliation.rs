use super::{invalid, retirement::next_sequence};
use crate::harness::{
    reconciliation::{Intent, Operation, Reference, Review, arguments_digest},
    state::batch::reject,
};
use rusqlite::{Connection, OptionalExtension, params};
use serde::Deserialize;
use serde_json::{Value, json, value::RawValue};
use std::io;

mod task_receipt;
pub(super) use task_receipt::{monitored_tasks, record_task_observation};

pub(super) fn pending(db: &Connection) -> io::Result<Vec<Intent>> {
    let mut query = db
        .prepare(
            "SELECT document->'$.reconciliation' FROM execution_barriers
         WHERE state='unknown' AND document->>'$.reconciliation.task.domain' IN (?1, ?2, ?3, ?4, ?5, 'website')
         ORDER BY rowid LIMIT 16",
        )
        .map_err(io::Error::other)?;
    let rows = query
        .query_map(
            [
                crate::harness::reconciliation::DOMAIN,
                crate::container_apps::TOOL_DOMAIN,
                crate::docker::image_tasks::DOMAIN,
                crate::docker::container_operations::DOMAIN,
                crate::database::legacy_tasks::DOMAIN,
            ],
            |row| row.get::<_, String>(0),
        )
        .map_err(io::Error::other)?;
    rows.map(|raw| Ok(serde_json::from_str(&raw.map_err(io::Error::other)?)?))
        .collect()
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Barrier {
    id: String,
    status: String,
    run_id: String,
    operation_id: String,
    created_at: String,
    #[serde(default)]
    decision: String,
    #[serde(default)]
    evidence: String,
    reconciliation: Option<Intent>,
}

struct Records {
    barrier: Barrier,
    document: Box<RawValue>,
    operation: Operation,
    run_state: String,
    workflow_id: String,
}

fn records(db: &Connection, id: &str) -> io::Result<Records> {
    let mut query = db.prepare(
        "SELECT b.document,b.state,b.run_id,b.operation_id,o.document,o.state,r.state,r.workflow_id
         FROM execution_barriers b JOIN operations o ON o.id=b.operation_id AND o.run_id=b.run_id
         JOIN runs r ON r.id=b.run_id WHERE b.id=?",
    ).map_err(io::Error::other)?;
    let mut rows = query.query([id]).map_err(io::Error::other)?;
    let row = rows
        .next()
        .map_err(io::Error::other)?
        .ok_or(io::ErrorKind::NotFound)?;
    let column = |index| row.get::<_, String>(index).map_err(io::Error::other);
    let document = RawValue::from_string(column(0)?)?;
    let barrier: Barrier = serde_json::from_str(document.get())?;
    let operation: Operation = serde_json::from_str(&column(4)?)?;
    if barrier.id != id
        || barrier.status != column(1)?
        || barrier.run_id != column(2)?
        || barrier.operation_id != column(3)?
        || operation.id != barrier.operation_id
        || operation.run_id != barrier.run_id
        || operation.status != column(5)?
    {
        return Err(invalid("核实屏障与持久执行身份不符"));
    }
    Ok(Records {
        barrier,
        document,
        operation,
        run_state: column(6)?,
        workflow_id: column(7)?,
    })
}

pub(super) fn begin(
    db: &Connection,
    id: &str,
    decision: &str,
    evidence: &str,
    observed_run: Option<&str>,
    worker_active: bool,
) -> io::Result<Review> {
    if !matches!(decision, "confirmed-completed" | "confirmed-stopped")
        || evidence.is_empty()
        || evidence.len() > 8192
    {
        return Err(reject(
            400,
            "invalid-reconciliation",
            "必须提供外部核实证据和有效的核实决定",
        ));
    }
    let Records {
        barrier,
        mut document,
        operation,
        run_state,
        workflow_id,
    } = records(db, id)?;
    if (barrier.status == "reconciled" || barrier.reconciliation.is_some())
        && (barrier.decision != decision || barrier.evidence != evidence)
    {
        return Err(changed());
    }
    if barrier.status == "reconciled" {
        return Ok(Review {
            barrier: document,
            action: None,
        });
    }
    if barrier.status != "unknown" || operation.status != "unknown" {
        return Err(reject(
            409,
            "barrier-state-conflict",
            "只能核实已标记结果未知的操作",
        ));
    }
    if observed_run != Some(barrier.run_id.as_str()) || worker_active || run_state == "running" {
        return Err(reject(
            409,
            "verification-running",
            "原执行仍在运行，保护保留",
        ));
    }
    if barrier.reconciliation.is_none() && operation.manually_reconcilable() {
        let at = crate::harness::state::stamp()?;
        let barrier = settle_reconciled(
            db,
            &barrier,
            &operation,
            &workflow_id,
            decision,
            evidence,
            &at,
        )?;
        return Ok(Review {
            barrier,
            action: None,
        });
    }
    let task = operation.domain_task().ok_or_else(unavailable)?;
    if task.id.is_empty() || task.request_id.is_empty() {
        return Err(reject(
            409,
            "task-identity-unresolved",
            "须先核实异步任务的完整受理身份",
        ));
    }
    let intent = Intent {
        id: id.into(),
        operation_id: operation.id.clone(),
        tool: operation.tool().into(),
        task,
        arguments_digest: arguments_digest(&operation.arguments_json)?,
        decision: decision.into(),
        evidence: evidence.into(),
    };
    if let Some(saved) = barrier.reconciliation {
        if saved != intent {
            return Err(changed());
        }
    } else {
        let raw: String = db.query_row(
            "UPDATE execution_barriers
             SET document=json_set(document,'$.decision',?2,'$.evidence',?3,'$.reconciliation',json(?4))
             WHERE id=?1 RETURNING document",
            params![id, decision, evidence, serde_json::to_string(&intent)?],
            |row| row.get(0),
        ).map_err(io::Error::other)?;
        document = RawValue::from_string(raw)?;
    }
    Ok(Review {
        barrier: document,
        action: Some((intent, operation.arguments_json)),
    })
}

pub(super) fn finish(db: &Connection, intent: &Intent, at: &str) -> io::Result<Box<RawValue>> {
    let Records {
        barrier,
        document,
        operation,
        run_state,
        workflow_id,
    } = records(db, &intent.id)?;
    if barrier.reconciliation.as_ref() != Some(intent)
        || barrier.decision != intent.decision
        || barrier.evidence != intent.evidence
    {
        return Err(changed());
    }
    if barrier.status == "reconciled" {
        return Ok(document);
    }
    if barrier.status != "unknown"
        || operation.status != "unknown"
        || operation.domain_task().as_ref() != Some(&intent.task)
        || operation.tool() != intent.tool
        || arguments_digest(&operation.arguments_json)? != intent.arguments_digest
        || run_state == "running"
    {
        return Err(reject(409, "task-identity-changed", "核实任务身份已变化"));
    }
    settle_reconciled(
        db,
        &barrier,
        &operation,
        &workflow_id,
        &intent.decision,
        &intent.evidence,
        at,
    )
}

fn settle_reconciled(
    db: &Connection,
    barrier: &Barrier,
    operation: &Operation,
    workflow: &str,
    decision: &str,
    evidence: &str,
    at: &str,
) -> io::Result<Box<RawValue>> {
    if !workflow.is_empty() {
        super::workflow_recovery::release_call_reservation(db, workflow, operation)?;
    }
    let at_seq: String = db
        .query_row(
            "SELECT document->>'$.lastSeq' FROM runs WHERE id=?",
            [&barrier.run_id],
            |row| row.get(0),
        )
        .map_err(io::Error::other)?;
    let seq = next_sequence(&at_seq)?;
    let recovery = json!({
        "operationId":operation.id,"tool":operation.tool(),"startedAt":barrier.created_at,"deadline":at,
        "status":"recovered","message":"对应操作已按核实证据解除阻塞，原运行终态与原始回执保持不变"
    });
    let mut event = recovery.clone();
    event["evidence"] = Value::String(evidence.into());
    event["decision"] = Value::String(decision.into());
    super::chat::recovery::event(
        db,
        &barrier.run_id,
        seq,
        "recovery/reconciled",
        at,
        Some(event),
    )?;
    db.execute(
        "UPDATE runs SET document=json_set(document,'$.recovery',json(?2),'$.lastSeq',?3) WHERE id=?1",
        params![barrier.run_id, serde_json::to_string(&recovery)?, seq.to_string()],
    ).map_err(io::Error::other)?;
    db.execute(
        "UPDATE resource_leases SET state='released', document=json_set(document,
            '$.state','released','$.endedAt',?2,'$.decision',?3,'$.evidence',?4)
         WHERE operation_id=?1 AND state IN ('unknown','held')",
        params![operation.id, at, decision, evidence],
    )
    .map_err(io::Error::other)?;
    db.execute(
        "UPDATE calls SET document=json_remove(document,'$.reservedResultBytes')
         WHERE id=?1 AND run_id=?2 AND document->>'$.operationId'=?3
         AND json_type(document,'$.reservedResultBytes') IS NOT NULL",
        params![operation.call_id, operation.run_id, operation.id],
    )
    .map_err(io::Error::other)?;
    let committed: String = db
        .query_row(
            "UPDATE execution_barriers SET state='reconciled',
         document=json_set(document,'$.status','reconciled','$.reconciledAt',?2,'$.decision',?3,'$.evidence',?4)
         WHERE id=?1 RETURNING document",
            params![barrier.id, at, decision, evidence],
            |row| row.get(0),
        )
        .optional()
        .map_err(io::Error::other)?
        .ok_or(io::ErrorKind::NotFound)?;
    Ok(RawValue::from_string(committed)?)
}

fn changed() -> io::Error {
    reject(409, "decision-conflict", "该屏障已有不同核实决定")
}

fn unavailable() -> io::Error {
    reject(
        503,
        "task-reconciliation-unavailable",
        "域任务核实暂不可用，资源保护保留",
    )
}

pub(super) fn begin_verification(
    db: &Connection,
    run: &str,
    id: &str,
    at: &str,
    deadline: &str,
) -> io::Result<Box<RawValue>> {
    let operation = verification_operation(db, run, id)?;
    let task = operation.sealable_task().ok_or_else(unavailable)?;
    if !task.id.is_empty() {
        return Err(verification_changed());
    }
    let recovery = json!({
        "operationId":id, "tool":operation.tool(), "startedAt":at, "deadline":deadline,
        "status":"verifying", "message":"正在核实未受理提交并封存原请求"
    });
    let document = db
        .query_row(
            "UPDATE operations SET document=json_set(document,'$.recovery',
            CASE WHEN json_type(document,'$.recovery')='object' THEN document->'$.recovery'
            ELSE json(?2) END) WHERE id=?1 RETURNING document",
            params![id, serde_json::to_string(&recovery)?],
            |row| row.get(0),
        )
        .map_err(io::Error::other)?;
    Ok(RawValue::from_string(document)?)
}

pub(super) fn bind_verified_task(
    db: &Connection,
    expected: &RawValue,
    reference: &Reference,
) -> io::Result<()> {
    let expected: Operation = serde_json::from_str(expected.get())?;
    let original = expected.sealable_task().ok_or_else(verification_changed)?;
    let current = verification_operation(db, &expected.run_id, &expected.id)?;
    let task = current.sealable_task().ok_or_else(verification_changed)?;
    if current.dispatch_id != expected.dispatch_id
        || current.arguments_json != expected.arguments_json
        || !original.id.is_empty()
        || !expected.matches_observation(reference)
        || (task != original && &task != reference)
    {
        return Err(verification_changed());
    }
    if &task != reference {
        db.execute(
            "UPDATE operations SET document=json_set(document,'$.task',json(?2)) WHERE id=?1",
            params![current.id, serde_json::to_string(reference)?],
        )
        .map_err(io::Error::other)?;
    }
    Ok(())
}

fn verification_operation(db: &Connection, run: &str, id: &str) -> io::Result<Operation> {
    let document: String = db.query_row(
        "SELECT o.document FROM operations o JOIN runs r ON r.id=o.run_id
         WHERE o.id=?1 AND o.run_id=?2 AND o.state='unknown' AND r.workflow_id=''
         AND r.state IN ('waiting-recovery','recovery-required','interrupted','failed','cancelled','succeeded')",
        params![id,run], |row| row.get(0),
    ).optional().map_err(io::Error::other)?.ok_or_else(verification_changed)?;
    let operation: Operation = serde_json::from_str(&document)?;
    if operation.id != id || operation.run_id != run || operation.status != "unknown" {
        return Err(verification_changed());
    }
    Ok(operation)
}

fn verification_changed() -> io::Error {
    reject(409, "verification-changed", "操作不再满足未受理核实条件")
}

#[cfg(test)]
pub(super) mod tests;
