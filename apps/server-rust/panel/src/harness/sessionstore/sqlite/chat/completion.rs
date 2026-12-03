use super::{
    ChatMessage, RECOVERY_POLICY, encode, insert_message, next_sequence, rejection, store,
};
use crate::harness::state::{
    chat::{MemoryCursor, WorkingMemory},
    model_request::{ModelRequest, ModelRun},
    number_cursor, random_id,
    report::Plan,
};
use rusqlite::{Connection, OptionalExtension, params};
use serde_json::json;
use std::io;

pub(in crate::harness::sessionstore::sqlite) fn check(
    db: &Connection,
    id: &str,
    response_id: &str,
    at: &str,
) -> io::Result<bool> {
    let unavailable = || rejection(409, "invalid-agent-operation", "最终答复尚未确认");
    let raw = super::super::history::run(db, id)?.ok_or_else(unavailable)?;
    let run: ModelRun = serde_json::from_str(raw.get())?;
    if !run.continuous() {
        return Ok(true);
    }
    let committed = super::super::model_requests::read(db, id, response_id)?
        .filter(|record| {
            record.status == "succeeded"
                && record.purpose == "inference"
                && record.index.checked_add(1) == Some(run.usage.model_requests)
                && record.response.as_ref().is_some_and(|response| {
                    response.finish_reason == "stop"
                        && response.tool_calls.is_empty()
                        && !response.content.trim().is_empty()
                })
        })
        .ok_or_else(unavailable)?;
    let (plan, checks, pending): (Option<String>, i64, bool) = db
        .query_row(
            &format!(
                "SELECT r.document->>'$.plan',COALESCE(r.document->>'$.completionChecks',0),
            {PENDING} FROM runs r WHERE r.id=? AND r.state='running'"
            ),
            [id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .optional()
        .map_err(io::Error::other)?
        .ok_or_else(unavailable)?;
    if pending {
        return Err(outcome_unknown());
    }
    let plan: Option<Plan> = plan.map(|raw| serde_json::from_str(&raw)).transpose()?;
    let remaining = plan.as_ref().map_or_else(Vec::new, Plan::remaining);
    if remaining.is_empty() {
        return Ok(true);
    }
    if rejected(db, id, number_cursor(&committed.event_seq)?)? {
        return Ok(false);
    }
    if checks >= 3 {
        return Err(rejection(
            409,
            "goal-incomplete",
            "模型多次请求结束，但计划仍有未完成事项",
        ));
    }
    let sequence = run.next_sequence()?;
    let event = encode(
        &json!({"runId":id,"seq":sequence.to_string(),"type":"recovery/completion-check",
        "at":at,"data":{"remaining":remaining}}),
    )?;
    db.execute(
        "INSERT INTO run_events(run_id,seq,document) VALUES(?,?,?)",
        params![id, sequence, event],
    )
    .map_err(io::Error::other)?;
    db.execute(
        "UPDATE runs SET document=json_set(document,'$.completionChecks',?2,'$.lastSeq',?3) WHERE id=?1",
        params![id, checks + 1, sequence.to_string()],
    ).map_err(io::Error::other)?;
    Ok(false)
}

pub(in crate::harness::sessionstore::sqlite) fn rejected(
    db: &Connection,
    id: &str,
    event_sequence: i64,
) -> io::Result<bool> {
    db.query_row(
        "SELECT EXISTS(SELECT 1 FROM run_events WHERE run_id=?1 AND seq>?2
            AND document->>'$.type'='recovery/completion-check')",
        params![id, event_sequence],
        |row| row.get(0),
    )
    .map_err(io::Error::other)
}

const PENDING: &str = "
    EXISTS(SELECT 1 FROM execution_barriers WHERE run_id=r.id AND state IN ('dispatched','unknown')) OR
    EXISTS(SELECT 1 FROM resource_leases WHERE run_id=r.id AND state IN ('held','unknown')) OR
    EXISTS(SELECT 1 FROM operations WHERE run_id=r.id AND state IN ('dispatched','unknown','waiting-task')) OR
    EXISTS(SELECT 1 FROM calls WHERE run_id=r.id AND state='running') OR
    EXISTS(SELECT 1 FROM model_requests WHERE run_id=r.id AND state='running') OR
    EXISTS(SELECT 1 FROM user_inputs WHERE run_id=r.id AND state='pending')";

fn outcome_unknown() -> io::Error {
    rejection(
        409,
        "outcome-unknown",
        "结束核对发现尚未结清的操作，须先核实实际结果，不能重复执行",
    )
}

pub(in crate::harness::sessionstore::sqlite) fn complete(
    db: &Connection,
    id: &str,
    response_id: &str,
    at: &str,
) -> io::Result<()> {
    let unavailable = || rejection(409, "invalid-agent-operation", "最终答复尚未确认");
    let raw = super::super::history::run(db, id)?.ok_or_else(unavailable)?;
    let run: ModelRun = serde_json::from_str(raw.get()).map_err(io::Error::other)?;
    let mut session = store::read_session(db, &run.session_id)?.ok_or_else(unavailable)?;
    if run.id != id
        || !matches!(run.driver_version.as_str(), "v1" | "v2")
        || run.continuous() && run.recovery_policy != RECOVERY_POLICY
        || !run.workflow_id.is_empty()
        || !run.superseded_by_run_id.is_empty()
        || run.policy_frozen
        || !run.cancel_requested_at.is_empty()
    {
        return Err(unavailable());
    }
    let record = super::super::model_requests::read(db, id, response_id)?
        .filter(|record| record.status == "succeeded" && record.purpose == "inference")
        .ok_or_else(unavailable)?;
    let answer = record
        .response
        .as_ref()
        .filter(|response| {
            response.finish_reason == "stop"
                && response.tool_calls.is_empty()
                && !response.content.trim().is_empty()
        })
        .ok_or_else(unavailable)?;
    if run.status == "succeeded" {
        // A caller can retry after losing a commit receipt.
        let prior: Option<String> = db.query_row(
            "SELECT json_extract(document,'$.content') FROM messages WHERE run_id=? AND role='assistant'",
            [id], |row| row.get(0),
        ).optional().map_err(io::Error::other)?;
        return if prior.as_deref() == Some(answer.content.as_str()) {
            Ok(())
        } else {
            Err(unavailable())
        };
    }
    if run.status != "running"
        || session.active_run_id != id
        || !session.active_workflow_id.is_empty()
    {
        return Err(unavailable());
    }
    let (task_id, unfinished, pending): (String, bool, bool) = db.query_row(
        &format!("SELECT r.task_id,
          EXISTS(SELECT 1 FROM json_each(r.document,'$.plan.steps') WHERE COALESCE(value->>'status','')<>'completed'),
          {PENDING} FROM runs r WHERE r.id=? AND r.state='running' AND r.session_id=? AND r.workflow_id=''"),
        params![id, run.session_id],
        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
    ).optional().map_err(io::Error::other)?.ok_or_else(unavailable)?;
    if pending {
        return Err(outcome_unknown());
    }
    if unfinished && run.continuous() {
        return Err(rejection(409, "goal-incomplete", "计划仍有未完成事项"));
    }
    if task_id != run.task_id
        || run.continuous() && record.index.checked_add(1) != Some(run.usage.model_requests)
    {
        return Err(unavailable());
    }
    let memory_updated = !run.continuous() && save_final_memory(db, &run, &record, at)?;
    let warning = (!run.continuous() && !memory_updated).then(|| {
        json!({"code":"memory-stale",
        "message":"答复已保存，工作记忆整理未完成；下轮将补入未整理事实"})
        .to_string()
    });
    let message = ChatMessage {
        id: random_id()?,
        session_id: session.id.clone(),
        task_id,
        run_id: id.into(),
        seq: next_sequence(session.persistence_sequence()?)?.to_string(),
        role: "assistant".into(),
        content: answer.content.clone(),
        created_at: at.into(),
        run_status: "succeeded".into(),
        ..Default::default()
    };
    insert_message(db, &message)?;
    let event_seq = run.next_sequence()?;
    db.execute(
        "INSERT INTO run_events(run_id,seq,document) VALUES(?,?,?)",
        params![
            id,
            event_seq,
            encode(
                &json!({"runId":id,"seq":event_seq.to_string(),"type":"run/succeeded","at":at})
            )?
        ],
    )
    .map_err(io::Error::other)?;
    db.execute(
        "UPDATE runs SET state='succeeded',ended_at=?1,document=json_patch(json_remove(json_set(document,
         '$.status','succeeded','$.phase','completed','$.memoryStatus',?4,
         '$.endedAt',?1,'$.endReason','completed','$.lastSeq',?2),'$.wait'),
         json_object('warning',json(?5)))
         WHERE id=?3",
        params![at, event_seq.to_string(), id, if memory_updated { "updated" } else { "stale" }, warning],
    )
    .map_err(io::Error::other)?;
    session.active_run_id.clear();
    session.last_activity_at = at.into();
    session.last_seq = message.seq;
    store::save_session(db, &session)
}

pub(in crate::harness::sessionstore::sqlite) fn save_final_memory(
    db: &Connection,
    run: &ModelRun,
    source: &ModelRequest,
    at: &str,
) -> io::Result<bool> {
    use super::super::{invalid, model_requests, tasks};
    let index = source
        .index
        .checked_add(1)
        .ok_or_else(|| invalid("模型请求序号超出范围"))?;
    if index == run.usage.model_requests {
        return Ok(false);
    }
    let candidate: Option<(i64, String)> = db
        .query_row(
            "SELECT r.run_number,m.id FROM runs r JOIN model_requests m ON m.run_id=r.id
         WHERE r.id=?1 AND m.request_index=?2 AND m.document->>'$.purpose'='final-memory'
           AND m.state IN ('succeeded','failed','cancelled')",
            params![run.id, index],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()
        .map_err(io::Error::other)?;
    let (number, id) = candidate.ok_or_else(|| invalid("工作记忆回执与最终答复不相邻"))?;
    let record = model_requests::read(db, &run.id, &id)?
        .filter(|_| index.checked_add(1) == Some(run.usage.model_requests))
        .ok_or_else(|| invalid("工作记忆回执序号已变化"))?;
    if number_cursor(&source.event_seq)? == 0
        || !record
            .context_refs
            .iter()
            .flatten()
            .any(|reference| reference.run_id == run.id && reference.event_seq == source.event_seq)
    {
        return Err(invalid("工作记忆缺少最终答复的证据引用"));
    }
    let current = tasks::memory(db, &run.task_id, 0)?;
    let memory: WorkingMemory = serde_json::from_str(current.get())?;
    let revision = memory
        .revision
        .checked_add(1)
        .ok_or_else(|| invalid("工作记忆修订已超出范围"))?;
    let coverage = MemoryCursor {
        run_number: number,
        event_seq: source.event_seq.clone(),
    };
    let Some(document) =
        memory
            .for_inference()
            .consolidate(&record, coverage, run.limits.memory_bytes, at)
    else {
        return Ok(false);
    };
    db.execute(
        "INSERT INTO working_memories(task_id,revision,document) VALUES(?1,?2,?3)",
        params![run.task_id, revision, document],
    )
    .map_err(io::Error::other)?;
    Ok(true)
}

pub(in crate::harness::sessionstore::sqlite) fn save_memory_checkpoint(
    db: &Connection,
    record: &ModelRequest,
    coverage: MemoryCursor,
) -> io::Result<bool> {
    use super::super::{invalid, tasks};
    let id = &record.run_id;
    let active: Option<(String, i64, String)> = db
        .query_row(
            "SELECT r.task_id, r.run_number, CAST(r.document AS TEXT)
         FROM runs r JOIN sessions s ON s.id=r.session_id AND s.active_run_id=r.id
         JOIN model_requests m ON m.run_id=r.id AND m.id=?2 AND m.request_index=?4
         WHERE r.id=?1 AND r.state='running' AND r.workflow_id='' AND s.active_workflow_id=''
           AND r.document->>'$.lastSeq'=?3 AND m.document->>'$.eventSeq'=?3
           AND m.state='succeeded' AND m.document->>'$.purpose'='checkpoint'
           AND COALESCE(r.document->>'$.cancelRequestedAt','')=''
           AND COALESCE(r.document->>'$.supersededByRunId','')=''
           AND COALESCE(r.document->>'$.policyFrozen',0)=0",
            params![id, record.id, record.event_seq, record.index],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .optional()
        .map_err(io::Error::other)?;
    let (task, number, raw) =
        active.ok_or_else(|| invalid("工作记忆检查点缺少已确认的模型回执"))?;
    let run: ModelRun = serde_json::from_str(&raw)?;
    if !run.continuous()
        || record.index.checked_add(1) != Some(run.usage.model_requests)
        || super::recovery::has_unsettled(db, id)?
    {
        return Err(invalid("工作记忆检查点的运行事实已变化"));
    }
    let sequence = number_cursor(&coverage.event_seq)?;
    let covered_run: Option<String> = db
        .query_row(
            "SELECT id FROM runs WHERE task_id=?1 AND session_id=?2 AND run_number=?3",
            params![task, run.session_id, coverage.run_number],
            |row| row.get(0),
        )
        .optional()
        .map_err(io::Error::other)?;
    if coverage.run_number > number
        || sequence == 0
        || !record.context_refs.iter().flatten().any(|reference| {
            covered_run.as_ref() == Some(&reference.run_id)
                && reference.event_seq == coverage.event_seq
        })
    {
        return Err(invalid("工作记忆检查点缺少覆盖位置的证据引用"));
    }
    let current = tasks::memory(db, &task, 0)?;
    let memory = serde_json::from_str::<WorkingMemory>(current.get())?.for_inference();
    let previous = (
        memory.coverage.run_number,
        number_cursor(&memory.coverage.event_seq)?,
    );
    if memory.revision != record.memory_revision || (coverage.run_number, sequence) <= previous {
        return Ok(false);
    }
    let revision = memory
        .revision
        .checked_add(1)
        .ok_or_else(|| invalid("工作记忆修订已超出范围"))?;
    let data = json!({"revision":revision,"coverage":coverage});
    let Some(document) =
        memory.consolidate(record, coverage, run.limits.memory_bytes, &record.ended_at)
    else {
        return Ok(false);
    };
    db.execute(
        "INSERT INTO working_memories(task_id,revision,document) VALUES(?1,?2,?3)",
        params![task, revision, document],
    )
    .map_err(io::Error::other)?;
    let seq = run.next_sequence()?;
    super::recovery::event(db, id, seq, "memory/updated", &record.ended_at, Some(data))?;
    db.execute(
        "UPDATE runs SET document=json_set(
         CASE WHEN document->>'$.wait.kind'='waiting-model' AND document->>'$.wait.requestId'=?3
              THEN json_remove(document,'$.wait') ELSE document END,
         '$.memoryStatus','updated','$.lastSeq',?2)
         WHERE id=?1",
        params![id, seq.to_string(), record.logical_id],
    )
    .map_err(io::Error::other)?;
    Ok(true)
}
