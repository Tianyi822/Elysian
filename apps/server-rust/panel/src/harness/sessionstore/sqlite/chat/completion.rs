use super::{
    ChatMessage, RECOVERY_POLICY, encode, insert_message, next_sequence, rejection, store,
};
use crate::harness::state::{model_request::ModelRun, number_cursor, random_id, report::Plan};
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
        || !run.continuous()
        || run.recovery_policy != RECOVERY_POLICY
        || !run.workflow_id.is_empty()
        || !run.superseded_by_run_id.is_empty()
        || run.policy_frozen
        || !run.cancel_requested_at.is_empty()
    {
        return Err(unavailable());
    }
    let answer = super::super::model_requests::read(db, id, response_id)?
        .filter(|record| record.status == "succeeded" && record.purpose == "inference")
        .filter(|record| record.index.checked_add(1) == Some(run.usage.model_requests))
        .and_then(|record| record.response)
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
    if unfinished {
        return Err(rejection(409, "goal-incomplete", "计划仍有未完成事项"));
    }
    let message = ChatMessage {
        id: random_id()?,
        session_id: session.id.clone(),
        task_id,
        run_id: id.into(),
        seq: next_sequence(session.persistence_sequence()?)?.to_string(),
        role: "assistant".into(),
        content: answer.content,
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
        "UPDATE runs SET state='succeeded',ended_at=?1,document=json_remove(json_set(document,
         '$.status','succeeded','$.phase','completed','$.memoryStatus','stale',
         '$.endedAt',?1,'$.endReason','completed','$.lastSeq',?2),'$.wait')
         WHERE id=?3",
        params![at, event_seq.to_string(), id],
    )
    .map_err(io::Error::other)?;
    session.active_run_id.clear();
    session.last_activity_at = at.into();
    session.last_seq = message.seq;
    store::save_session(db, &session)
}
