use super::{invalid, store};
use crate::harness::{
    chat::rejection,
    model::{Problem, Profile},
    sessionstore::{AcceptedRequest, PendingChat},
    skill_loading,
    state::{
        ChatMessage, MessageAttachment,
        chat::{
            BUDGET_POLICY, Input, QueuedChat, RECOVERY_POLICY, RunLimits, Target, encode,
            validate_attachment_sizes,
        },
        number_cursor,
    },
};
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use serde_json::{json, value::RawValue};
use std::io;

mod answer;
mod cancellation;
mod completion;
pub(super) mod continuation;
pub(super) mod diagnosis;
pub(super) mod materials;
pub(super) mod protocol;
pub(super) mod recovery;
mod worker;
pub(super) use answer::answer;
pub(super) use cancellation::cancel;
pub(super) use cancellation::request_running;
pub(super) use completion::{check as check_completion, complete, rejected as completion_rejected};
pub(super) use completion::{save_final_memory, save_memory_checkpoint};
use continuation::continuation;
pub(super) use recovery::recover_at_start;
pub(super) use worker::{resume_waiter, settle};

pub(super) fn interrupt_models(db: &Connection, id: &str, at: &str) -> io::Result<()> {
    let changed = db.execute(
        "UPDATE model_requests SET state='interrupted',document=json_set(document,'$.status','interrupted',
          '$.endedAt',?2,'$.error',json_object('code','outcome-unknown','message','模型请求中断，结果未确认'))
          WHERE run_id=?1 AND state='running'",
        params![id, at],
    ).map_err(io::Error::other)?;
    if changed > 0 {
        db.execute(
            "UPDATE runs SET document=json_remove(document,'$.usage.actualTokens','$.usage.cachedTokens') WHERE id=?",
            [id],
        ).map_err(io::Error::other)?;
    }
    Ok(())
}

pub(super) fn task(db: &Connection, id: &str) -> io::Result<Option<Box<RawValue>>> {
    let raw: Option<String> = db
        .query_row(
            "SELECT CAST(document AS TEXT) FROM tasks WHERE id=?",
            [id],
            |row| row.get(0),
        )
        .optional()
        .map_err(io::Error::other)?;
    raw.map(RawValue::from_string)
        .transpose()
        .map_err(io::Error::other)
}

pub(super) fn queued(db: &Connection) -> io::Result<Vec<PendingChat>> {
    pending(db, None)
}

pub(super) fn due_waiters(db: &Connection, at: &str) -> io::Result<Vec<PendingChat>> {
    pending(db, Some(at))
}

fn pending(db: &Connection, due: Option<&str>) -> io::Result<Vec<PendingChat>> {
    let mut query = db.prepare(
        "SELECT r.id,r.session_id,r.document->'$.snapshot',
            CASE r.document->>'$.driverVersion' WHEN 'v1' THEN 1 ELSE 2 END FROM runs r
         JOIN sessions s ON s.id=r.session_id AND s.active_run_id=r.id
         JOIN tasks t ON t.id=r.task_id AND t.session_id=s.id
         WHERE ((?3 IS NULL AND r.state='queued') OR
                (?3 IS NOT NULL AND r.state IN ('waiting-model','waiting-storage')
                 AND r.document->>'$.wait.kind'=r.state
                 AND julianday(r.document->>'$.wait.nextAt')<=julianday(?3)))
           AND r.workflow_id='' AND s.active_workflow_id=''
           AND t.document->>'$.kind'='agent' AND r.document->>'$.status'=r.state
           AND ((r.document->>'$.driverVersion'='v2' AND r.document->>'$.budgetPolicy'=?1
                AND r.document->>'$.recoveryPolicy'=?2)
             OR (?3 IS NULL AND r.document->>'$.driverVersion' IN ('v1','v2')
                AND COALESCE(r.document->>'$.budgetPolicy','') IN ('','resource-budget/v1')
                AND COALESCE(r.document->>'$.recoveryPolicy','') IN ('','evidence-recovery/v1')))
           AND json_type(r.document,'$.model')='object'
           AND json_type(r.document,'$.snapshot')='object'
           AND COALESCE(r.document->>'$.policyFrozen',0)=0
           AND COALESCE(r.document->>'$.cancelRequestedAt','')=''
           AND COALESCE(r.document->>'$.supersededByRunId','')=''
           AND NOT EXISTS(SELECT 1 FROM context_exclusions WHERE kind='run' AND id=r.id)
           AND NOT EXISTS(SELECT 1 FROM execution_barriers WHERE run_id=r.id AND state IN ('dispatched','unknown'))
           AND NOT EXISTS(SELECT 1 FROM resource_leases WHERE run_id=r.id AND state IN ('held','unknown'))
           AND NOT EXISTS(SELECT 1 FROM operations WHERE run_id=r.id AND state IN ('dispatched','unknown','waiting-task'))
         ORDER BY r.rowid",
    ).map_err(io::Error::other)?;
    let rows = query
        .query_map(params![BUDGET_POLICY, RECOVERY_POLICY, due], |row| {
            Ok((
                row.get(0)?,
                row.get(1)?,
                row.get::<_, String>(2)?,
                row.get(3)?,
            ))
        })
        .map_err(io::Error::other)?;
    rows.map(|row| {
        let (id, session, bytes, driver_version) = row.map_err(io::Error::other)?;
        Ok(PendingChat {
            id,
            session,
            driver_version,
            snapshot: RawValue::from_string(bytes)?,
        })
    })
    .collect()
}

pub(super) fn has_resource_waiters(db: &Connection) -> io::Result<bool> {
    Ok(!super::tool_execution::eligible_waiters(db)?.is_empty())
}

pub(super) fn claim(db: &Connection, id: &str, snapshot: &str, at: &str) -> io::Result<bool> {
    let queued: Option<String> = db
        .query_row(
            "SELECT json_extract(r.document,'$.lastSeq') FROM runs r
         JOIN sessions s ON s.id=r.session_id JOIN tasks t ON t.id=r.task_id
         WHERE r.id=?1 AND r.state='queued' AND r.workflow_id='' AND s.active_workflow_id=''
           AND s.active_run_id=r.id AND t.session_id=s.id
           AND json_extract(t.document,'$.kind')='agent'
           AND json_extract(r.document,'$.status')='queued'
           AND json_extract(r.document,'$.driverVersion') IN ('v1','v2')
           AND json_extract(r.document,'$.snapshot.digest')=?2 AND ?2<>''
           AND COALESCE(json_extract(r.document,'$.policyFrozen'),0)=0
           AND COALESCE(json_extract(r.document,'$.cancelRequestedAt'),'')=''
           AND COALESCE(json_extract(r.document,'$.supersededByRunId'),'')=''
           AND NOT EXISTS(SELECT 1 FROM execution_barriers WHERE run_id=r.id AND state IN ('dispatched','unknown'))
           AND NOT EXISTS(SELECT 1 FROM resource_leases WHERE run_id=r.id AND state IN ('held','unknown'))
           AND NOT EXISTS(SELECT 1 FROM operations WHERE run_id=r.id AND state IN ('dispatched','unknown','waiting-task'))",
            params![id, snapshot],
            |row| row.get(0),
        )
        .optional()
        .map_err(io::Error::other)?;
    let Some(previous) = queued else {
        return Ok(false);
    };
    if previous.is_empty() {
        return Err(invalid("排队任务缺少事件序号"));
    }
    let sequence = next_sequence(number_cursor(&previous)?)?;
    let document =
        encode(&json!({"runId":id,"seq":sequence.to_string(),"type":"run/started","at":at}))?;
    db.execute(
        "INSERT INTO run_events(run_id,seq,document) VALUES(?,?,?)",
        params![id, sequence, document],
    )
    .map_err(io::Error::other)?;
    db.execute(
        "UPDATE runs SET state='running',document=json_set(document,
           '$.status','running','$.lastSeq',?1,
           '$.startedAt',COALESCE(NULLIF(json_extract(document,'$.startedAt'),''),?2))
         WHERE id=?3",
        params![sequence.to_string(), at, id],
    )
    .map_err(io::Error::other)?;
    materials::select(db, id, at)?;
    Ok(true)
}

pub(super) fn insert(db: &Connection, chat: &QueuedChat<'_>) -> io::Result<AcceptedRequest> {
    let mut session = store::read_session(db, chat.session_id)?
        .ok_or_else(|| rejection(404, "session-not-found", "Agent 会话不存在"))?;
    if !session.active_run_id.is_empty() || !session.active_workflow_id.is_empty() {
        return Err(rejection(
            409,
            "session-busy",
            "会话仍有任务排队或运行，请结束后再输入",
        ));
    }
    if chat.model.id != session.model_profile_id || chat.model.revision != session.model_revision {
        return Err(rejection(
            409,
            "model-changed",
            "会话模型已变化，请重新提交",
        ));
    }
    if super::history::queued_count(db)? >= chat.limits.queue_capacity {
        return Err(rejection(429, "queue-full", "任务队列已满，请稍后重试"));
    }

    let mut task_document = match chat.target {
        Target::Session(_) => create_task(db, chat)?,
        Target::Task(_) => existing_task(db, chat)?,
    };
    let plan = continuation(db, chat)?;
    let mut message = ChatMessage {
        id: chat.message_id.into(),
        session_id: chat.session_id.into(),
        task_id: chat.task_id.into(),
        run_id: chat.run_id.into(),
        role: "user".into(),
        content: chat.input.content.clone(),
        seq: next_sequence(session.persistence_sequence()?)?.to_string(),
        created_at: chat.at.into(),
        attachments: bind_attachments(db, chat)?,
        ..Default::default()
    };
    if !chat.input.replace_message_id.is_empty() {
        message.replaces_message_id = supersede(db, chat)?;
        task_document = task(db, chat.task_id)?.ok_or_else(|| invalid("聊天任务已丢失"))?;
    }

    let run_number: i64 = db
        .query_row(
            "SELECT COALESCE(MAX(run_number),0)+1 FROM runs WHERE task_id=?",
            [chat.task_id],
            |row| row.get(0),
        )
        .map_err(io::Error::other)?;
    let run = encode(&Run {
        recovery_policy: RECOVERY_POLICY,
        budget_policy: BUDGET_POLICY,
        plan,
        driver_version: "v2",
        snapshot: chat.snapshot,
        selection: chat.input,
        session_id: chat.session_id,
        run_number,
        request_id: &chat.input.request_id,
        input: &chat.input.content,
        model: chat.model,
        history_seq: &session.last_seq,
        initial_memory_revision: memory_revision(db, chat.task_id)?,
        phase: "queued",
        memory_status: "stale",
        id: chat.run_id,
        task_id: chat.task_id,
        status: "queued",
        created_at: chat.at,
        limits: chat.limits.into(),
        usage: Usage::default(),
        last_seq: "1",
    })?;
    db.execute(
        "INSERT INTO runs(id,task_id,state,created_at,document,session_id,request_id,canonical_input,run_number)
         VALUES(?,?,'queued',?,?,?,?,?,?)",
        params![chat.run_id, chat.task_id, chat.at, run, chat.session_id, chat.input.request_id, chat.canonical, run_number],
    ).map_err(io::Error::other)?;
    if matches!(chat.target, Target::Task(_))
        && let Some(budget) = skill_loading::body_budget(chat.snapshot)?
    {
        let history = super::skill_loading::history(db, chat.run_id)?;
        let used: i64 = skill_loading::effective(chat.snapshot, &history)?
            .iter()
            .map(|item| skill_loading::instruction_tokens(&item.result))
            .sum();
        if used > budget {
            return Err(io::Error::other(Problem::new(
                400,
                "skill-body-budget",
                format!(
                    "已加载技能正文估算需要 {used} token，超过本轮 {budget} token 预算；请切换容量更大的模型或新建任务"
                ),
            )));
        }
    }
    insert_message(db, &message)?;
    db.execute(
        "INSERT INTO run_events(run_id,seq,document) VALUES(?,1,?)",
        params![
            chat.run_id,
            encode(&json!({"runId":chat.run_id,"seq":"1","type":"run/queued","at":chat.at}))?
        ],
    )
    .map_err(io::Error::other)?;
    session.active_run_id = chat.run_id.into();
    session.last_seq = message.seq;
    session.last_activity_at = chat.at.into();
    store::save_session(db, &session)?;
    Ok(AcceptedRequest {
        run: RawValue::from_string(run)?,
        task: task_document,
        canonical: chat.canonical.into(),
    })
}

pub(super) fn insert_message(db: &Connection, message: &ChatMessage) -> io::Result<()> {
    db.execute(
        "INSERT INTO messages(id,session_id,task_id,run_id,seq,role,document) VALUES(?,?,?,?,?,?,?)",
        params![message.id, message.session_id, message.task_id, message.run_id, number_cursor(&message.seq)?, message.role, encode(message)?],
    ).map_err(io::Error::other)?;
    Ok(())
}

fn create_task(db: &Connection, chat: &QueuedChat<'_>) -> io::Result<Box<RawValue>> {
    let raw = encode(
        &json!({"sessionId":chat.session_id,"goal":chat.input.content,"id":chat.task_id,
        "requestId":chat.input.request_id,"kind":"agent","driverVersion":"v2","createdAt":chat.at,"steps":null}),
    )?;
    db.execute(
        "INSERT INTO tasks(id,request_id,input,document,session_id) VALUES(?,?,?,?,?)",
        params![
            chat.task_id,
            chat.input.request_id,
            chat.canonical,
            raw,
            chat.session_id
        ],
    )
    .map_err(io::Error::other)?;
    RawValue::from_string(raw).map_err(io::Error::other)
}

fn existing_task(db: &Connection, chat: &QueuedChat<'_>) -> io::Result<Box<RawValue>> {
    let record = task(db, chat.task_id)?
        .ok_or_else(|| rejection(404, "task-not-found", "Agent 任务不存在"))?;
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct ChatTask {
        kind: String,
        #[serde(default)]
        session_id: String,
    }
    let task: ChatTask = serde_json::from_str(record.get()).map_err(io::Error::other)?;
    if task.kind != "agent" || task.session_id != chat.session_id {
        return Err(rejection(400, "invalid-task", "该任务不支持会话续轮"));
    }
    Ok(record)
}

fn bind_attachments(db: &Connection, chat: &QueuedChat<'_>) -> io::Result<Vec<MessageAttachment>> {
    let mut attachments = Vec::new();
    let mut select = db
        .prepare(
            "SELECT id,name,mime_type,bytes,width,height FROM agent_attachments
         WHERE id=?1 AND (session_id IS NULL OR session_id='' OR session_id=?2)",
        )
        .map_err(io::Error::other)?;
    for attachment in &chat.input.attachments {
        let row = select
            .query_row(params![attachment.id, chat.session_id], |row| {
                Ok(MessageAttachment {
                    id: row.get(0)?,
                    name: row.get(1)?,
                    mime_type: row.get(2)?,
                    bytes: row.get(3)?,
                    width: row.get(4)?,
                    height: row.get(5)?,
                })
            })
            .optional()
            .map_err(io::Error::other)?
            .ok_or_else(|| {
                rejection(
                    400,
                    "attachment-invalid",
                    "附件不存在或已被使用，请重新添加",
                )
            })?;
        if row.bytes < 1 {
            return Err(invalid("附件字节数无效"));
        }
        attachments.push(row);
    }
    validate_attachment_sizes(attachments.iter().map(|row| row.bytes)).map_err(io::Error::other)?;
    for row in &attachments {
        db.execute(
            "UPDATE agent_attachments SET session_id=? WHERE id=?",
            params![chat.session_id, row.id],
        )
        .map_err(io::Error::other)?;
    }
    Ok(attachments)
}

fn memory_revision(db: &Connection, task_id: &str) -> io::Result<i64> {
    db.query_row(
        "SELECT COALESCE(MAX(revision),0) FROM working_memories WHERE task_id=?",
        [task_id],
        |row| row.get(0),
    )
    .map_err(io::Error::other)
}

fn supersede(db: &Connection, chat: &QueuedChat<'_>) -> io::Result<String> {
    let raw: String = db.query_row(
        "SELECT CAST(m.document AS TEXT) FROM messages m JOIN runs r ON r.id=m.run_id
         WHERE m.session_id=? AND m.role='user' AND COALESCE(json_extract(r.document,'$.supersededByRunId'),'')=''
         ORDER BY m.seq DESC LIMIT 1",
        [chat.session_id], |row| row.get(0),
    ).optional().map_err(io::Error::other)?
        .ok_or_else(|| rejection(400, "invalid-replacement", "没有可以编辑的用户消息"))?;
    let message: ChatMessage = serde_json::from_str(&raw).map_err(io::Error::other)?;
    if message.id != chat.input.replace_message_id || message.task_id != chat.task_id {
        return Err(rejection(
            409,
            "message-changed",
            "最后一条消息已变化，请重新读取后编辑",
        ));
    }
    let (old, status, workflow, initial_revision, run_number): (String, String, String, i64, i64) = db.query_row(
        "SELECT id,state,workflow_id,COALESCE(json_extract(document,'$.initialMemoryRevision'),0),run_number
         FROM runs WHERE task_id=? ORDER BY run_number DESC LIMIT 1",
        [chat.task_id], |row| Ok((row.get(0)?,row.get(1)?,row.get(2)?,row.get(3)?,row.get(4)?)),
    ).map_err(io::Error::other)?;
    if old != message.run_id {
        return Err(rejection(
            409,
            "message-changed",
            "最后一轮已变化，请重新读取后编辑",
        ));
    }
    if !matches!(
        status.as_str(),
        "succeeded" | "failed" | "cancelled" | "interrupted"
    ) || !workflow.is_empty()
    {
        return Err(rejection(
            409,
            "session-busy",
            "会话仍在运行，请结束后再编辑",
        ));
    }
    restore_memory(db, chat, initial_revision)?;
    db.execute(
        "UPDATE tasks SET document=json_set(document,'$.goal',?1) WHERE id=?2
         AND NOT EXISTS(SELECT 1 FROM runs WHERE task_id=?2 AND run_number<?3
             AND COALESCE(json_extract(document,'$.supersededByRunId'),'')='')",
        params![chat.input.content, chat.task_id, run_number],
    )
    .map_err(io::Error::other)?;
    db.execute(
        "UPDATE runs SET document=json_set(document,'$.supersededByRunId',?) WHERE id=?",
        params![chat.run_id, old],
    )
    .map_err(io::Error::other)?;
    Ok(if message.replaces_message_id.is_empty() {
        message.id
    } else {
        message.replaces_message_id
    })
}

fn restore_memory(db: &Connection, chat: &QueuedChat<'_>, initial: i64) -> io::Result<()> {
    let current = next_sequence(memory_revision(db, chat.task_id)?)?;
    let document = if initial > 0 {
        db.query_row(
            "SELECT json_remove(json_set(document,'$.revision',?3,'$.updatedAt',?4),'$.objective','$.memoryStatus')
             FROM working_memories WHERE task_id=?1 AND revision=?2",
            params![chat.task_id, initial, current, chat.at],
            |row| row.get(0),
        ).map_err(io::Error::other)?
    } else {
        encode(
            &json!({"taskId":chat.task_id,"revision":current,"updatedAt":chat.at,
            "coverage":{"runNumber":0,"eventSeq":"0"},"constraints":[],"facts":[],"todos":[],"openQuestions":[]}),
        )?
    };
    db.execute(
        "INSERT INTO working_memories(task_id,revision,document) VALUES(?,?,?)",
        params![chat.task_id, current, document],
    )
    .map_err(io::Error::other)?;
    db.execute(
        "INSERT INTO context_exclusions(kind,id) SELECT kind,? FROM context_exclusions WHERE kind='memory' AND id=?",
        params![format!("{}:{current}", chat.task_id), format!("{}:{initial}", chat.task_id)],
    ).map_err(io::Error::other)?;
    Ok(())
}

fn next_sequence(current: i64) -> io::Result<i64> {
    current
        .checked_add(1)
        .ok_or_else(|| invalid("记录序号已达到上限"))
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Run<'a> {
    recovery_policy: &'a str,
    budget_policy: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    plan: Option<Box<RawValue>>,
    driver_version: &'a str,
    snapshot: &'a RawValue,
    selection: &'a Input,
    session_id: &'a str,
    run_number: i64,
    request_id: &'a str,
    input: &'a str,
    model: &'a Profile,
    history_seq: &'a str,
    #[serde(skip_serializing_if = "is_zero")]
    initial_memory_revision: i64,
    phase: &'a str,
    memory_status: &'a str,
    id: &'a str,
    task_id: &'a str,
    status: &'a str,
    created_at: &'a str,
    limits: RunLimits,
    usage: Usage,
    last_seq: &'a str,
}

#[derive(Default, Serialize)]
#[serde(rename_all = "camelCase")]
struct Usage {
    calls: i64,
    result_bytes: i64,
}

fn is_zero(value: &i64) -> bool {
    *value == 0
}
