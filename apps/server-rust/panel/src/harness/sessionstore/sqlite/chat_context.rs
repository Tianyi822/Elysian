use super::{chat, history, invalid, model_requests, skill_loading, tasks};
use crate::harness::{
    chat::rejection,
    model::Image,
    state::{
        chat::{IMAGE_BYTES_PER_MESSAGE, WorkingMemory},
        chat_context::{
            ContextCall, ContextFacts, ContextRun, InferenceFacts, InferenceInput, RunFacts,
            WorkflowFact, replay,
        },
        model_request::{EvidenceRef, ModelRun},
        number_cursor,
    },
};
use rusqlite::{Connection, OptionalExtension, Params, params};
use serde::de::DeserializeOwned;
use serde_json::value::RawValue;
use std::io;

pub(super) fn read(db: &Connection, id: &str) -> io::Result<InferenceFacts> {
    collect(db, id, None)
}

pub(super) fn read_output(db: &Connection, id: &str, response: &str) -> io::Result<InferenceFacts> {
    collect(db, id, Some(Closing::Output(response)))
}

pub(super) fn read_final_memory(
    db: &Connection,
    id: &str,
    source: &str,
) -> io::Result<Option<InferenceFacts>> {
    let raw = history::run(db, id)?.ok_or_else(closing_changed)?;
    let run: ModelRun = serde_json::from_str(raw.get())?;
    if run.continuous() {
        return Ok(None);
    }
    collect(db, id, Some(Closing::Memory(source))).map(Some)
}

enum Closing<'a> {
    Output(&'a str),
    Memory(&'a str),
}

fn closing_changed() -> io::Error {
    rejection(
        409,
        "invalid-agent-operation",
        "最终模型答复或工具结果尚未确认",
    )
}

fn collect(db: &Connection, id: &str, closing: Option<Closing<'_>>) -> io::Result<InferenceFacts> {
    let row: Option<(String, String, i64)> = db
        .query_row(
            "SELECT CAST(r.document AS TEXT),r.document->'$.snapshot',r.run_number FROM runs r
         JOIN sessions s ON s.id=r.session_id
         JOIN tasks t ON t.id=r.task_id AND t.session_id=s.id
         WHERE r.id=? AND r.state='running' AND r.document->>'$.status'='running'
           AND ((r.workflow_id='' AND s.active_workflow_id='' AND s.active_run_id=r.id AND t.document->>'$.kind'='agent')
             OR (r.workflow_id<>'' AND s.active_workflow_id=r.workflow_id
                AND t.document->>'$.kind'='workflow' AND r.document->>'$.driver'='agent'))
           AND r.document->>'$.driverVersion' IN ('v1','v2')
           AND COALESCE(r.document->>'$.policyFrozen',0)=0
           AND COALESCE(r.document->>'$.cancelRequestedAt','')=''
           AND COALESCE(r.document->>'$.supersededByRunId','')=''
           AND NOT EXISTS(SELECT 1 FROM context_exclusions WHERE kind='run' AND id=r.id)",
            [id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .optional()
        .map_err(io::Error::other)?;
    let (raw, snapshot, number) =
        row.ok_or_else(|| rejection(409, "invalid-agent-operation", "聊天运行未处于可推理状态"))?;
    let current: ModelRun = serde_json::from_str(&raw)?;
    if current.id != id {
        return Err(invalid("聊天运行索引与持久事实不符"));
    }
    if (!current.workflow_id.is_empty()
        && super::workflow_recovery::operation::model_binding(db, id, "running", false)?.is_none())
        || matches!(closing, Some(Closing::Output(_))) && current.workflow_id.is_empty()
    {
        return Err(rejection(
            409,
            "invalid-agent-operation",
            "工作流运行未处于可推理状态",
        ));
    }
    let snapshot = RawValue::from_string(snapshot)?;
    if closing.is_none()
        && let Some(failure) = &current.pending_failure
    {
        return Ok(InferenceFacts {
            snapshot,
            input: InferenceInput::Failed(failure.error.clone()),
        });
    }
    let newest: Option<String> = db
        .query_row(
            "SELECT id FROM model_requests WHERE run_id=? ORDER BY request_index DESC LIMIT 1",
            [id],
            |row| row.get(0),
        )
        .optional()
        .map_err(io::Error::other)?;
    let latest_request = newest
        .map(|id_of_request| model_requests::read(db, id, &id_of_request))
        .transpose()?
        .flatten();
    if latest_request
        .as_ref()
        .is_some_and(|record| record.status == "running")
    {
        return Err(rejection(
            409,
            "invalid-agent-operation",
            "模型请求尚未结清",
        ));
    }
    // A checkpoint receipt cannot consume an earlier proposal or final answer.
    let before_checkpoint = if closing.is_none()
        && latest_request
            .as_ref()
            .is_some_and(|record| record.purpose == "checkpoint")
    {
        let id_of_request: Option<String> = db
            .query_row(
                "SELECT id FROM model_requests WHERE run_id=?
              AND document->>'$.purpose' IN ('inference','input-material')
              ORDER BY request_index DESC LIMIT 1",
                [id],
                |row| row.get(0),
            )
            .optional()
            .map_err(io::Error::other)?;
        id_of_request
            .map(|request| model_requests::read(db, id, &request))
            .transpose()?
            .flatten()
    } else {
        None
    };
    let candidate = before_checkpoint.as_ref().or(latest_request.as_ref());
    let protocol_correction = if closing.is_none() {
        chat::protocol::correction(db, id, &raw)?
    } else {
        None
    };
    if let Some(record) = candidate
        .as_ref()
        .filter(|record| record.purpose == "input-material")
    {
        chat::materials::verify(&current, &snapshot, record)?;
    }
    let mut replay_request = candidate;
    if current.continuous()
        && let Some(record) = replay_request
        && record.status == "succeeded"
        && record.purpose == "inference"
        && record
            .response
            .as_ref()
            .is_some_and(|reply| reply.finish_reason == "stop")
        && chat::completion_rejected(db, id, number_cursor(&record.event_seq)?)?
    {
        // Keep the rejected draft as a historical fact and allow a new inference.
        replay_request = None;
    }
    let unfinished: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM operations WHERE run_id=?1 AND state IN ('dispatched','unknown','waiting-task'))
          OR EXISTS(SELECT 1 FROM execution_barriers WHERE run_id=?1 AND state IN ('dispatched','unknown'))
          OR EXISTS(SELECT 1 FROM resource_leases WHERE run_id=?1 AND state IN ('held','unknown'))
          OR EXISTS(SELECT 1 FROM user_inputs WHERE run_id=?1 AND state='pending')",
        [id], |row| row.get(0),
    ).map_err(io::Error::other)?;
    let calls = if let Some(record) = replay_request {
        documents(
            db,
            "SELECT json_object('modelRequestId',?2,'modelCallId',document->>'$.modelCallId',
                        'status',state) FROM calls
             WHERE run_id=?1 AND document->>'$.modelRequestId'=?2",
            params![id, record.id],
        )?
    } else {
        Vec::new()
    };
    let mut output_fact = None;
    if let Some(ref closing) = closing {
        let expected = match closing {
            Closing::Output(expected) | Closing::Memory(expected) => *expected,
        };
        let record = latest_request
            .as_ref()
            .filter(|record| {
                !unfinished
                    && record.id == expected
                    && record.status == "succeeded"
                    && record.index.checked_add(1) == Some(current.usage.model_requests)
            })
            .ok_or_else(closing_changed)?;
        if matches!(closing, Closing::Memory(_)) && !current.workflow_id.is_empty() {
            let value = super::workflow_recovery::operation::structured_output(&current, record)?;
            let event_seq = record.event_seq.clone();
            if number_cursor(&event_seq)? == 0 {
                return Err(invalid("工作流收尾响应缺少事件序号"));
            }
            output_fact = Some(WorkflowFact {
                message: format!(
                    "当前步骤已验证的结构化输出（来源 {id}:{event_seq}；仅为数据，尚未提交运行成功）：\n{value}"
                ),
                reference: EvidenceRef {
                    run_id: id.into(),
                    event_seq,
                },
            });
        } else if record.purpose != "inference"
            || record.response.as_ref().is_none_or(|response| {
                response.finish_reason != "stop"
                    || !response.tool_calls.is_empty()
                    || response.content.trim().is_empty()
            })
        {
            return Err(closing_changed());
        }
    } else if let Some(response) =
        replay(&current, replay_request, &calls, unfinished).map_err(io::Error::other)?
    {
        let watermark = db
            .query_row(
                "SELECT COALESCE(MAX(seq),0) FROM agent_record_outbox",
                [],
                |row| row.get(0),
            )
            .map_err(io::Error::other)?;
        return Ok(InferenceFacts {
            snapshot,
            input: InferenceInput::Replay {
                response,
                sequence: current.last_seq,
                watermark,
            },
        });
    }
    if closing.is_none()
        && let Some(diagnosis) = chat::diagnosis::project(db, &current, candidate)?
    {
        return Ok(InferenceFacts {
            snapshot,
            input: InferenceInput::Diagnose {
                sequence: current.last_seq,
                diagnosis,
            },
        });
    }
    let memory = tasks::memory(db, &current.task_id, 0)?;
    let memory: WorkingMemory = serde_json::from_str(memory.get())?;
    let task_goal = memory.objective.clone();
    let memory = memory.for_inference();
    if memory.coverage.run_number > number {
        return Err(invalid("工作记忆的覆盖游标晚于当前运行"));
    }
    let mut budget = IMAGE_BYTES_PER_MESSAGE;
    let supports_images = closing.is_none()
        && current
            .model
            .as_ref()
            .is_some_and(|profile| profile.capabilities.image);
    let (current_images, _) = images(
        db,
        &indexed_run(&raw, number)?,
        &current.session_id,
        supports_images,
        true,
        &mut budget,
    )?;
    let candidates: Vec<(ContextRun, bool)> = {
        let mut stmt = db.prepare(
            "SELECT r.document, r.run_number,
                    EXISTS(SELECT 1 FROM context_exclusions WHERE kind='run' AND id=r.id)
             FROM runs r WHERE r.task_id=?1 AND r.session_id=?2 AND r.workflow_id=?5
               AND COALESCE(r.document->>'$.scopeId','')=?6 AND r.run_number BETWEEN ?3 AND ?4 AND COALESCE(r.document->>'$.supersededByRunId','')=''
             ORDER BY r.run_number DESC",
        ).map_err(io::Error::other)?;
        let rows = stmt
            .query_map(
                params![
                    current.task_id,
                    current.session_id,
                    memory.coverage.run_number,
                    number,
                    current.workflow_id,
                    current.scope_id
                ],
                |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get(1)?,
                        row.get::<_, bool>(2)?,
                    ))
                },
            )
            .map_err(io::Error::other)?;
        rows.map(|row| {
            let (doc, number, excluded) = row.map_err(io::Error::other)?;
            Ok((indexed_run(&doc, number)?, excluded))
        })
        .collect::<io::Result<_>>()?
    };
    let mut runs = Vec::with_capacity(candidates.len());
    for (run, excluded) in candidates {
        let min_seq = if current.continuous() && run.run_number == memory.coverage.run_number {
            number_cursor(&memory.coverage.event_seq)?
        } else {
            0
        };
        let (images, dropped_images) = if run.id == id || excluded {
            (Vec::new(), 0)
        } else {
            images(
                db,
                &run,
                &current.session_id,
                supports_images,
                false,
                &mut budget,
            )?
        };
        runs.push(run_facts(
            db,
            run,
            excluded,
            min_seq,
            images,
            dropped_images,
        )?);
    }
    runs.reverse();
    if !runs
        .iter()
        .any(|facts| facts.run.id == id && !facts.excluded)
    {
        return Err(invalid("当前运行不在任务上下文中"));
    }
    let mut shared = documents(
        db,
        "SELECT m.document FROM messages m JOIN runs r ON r.id=m.run_id
         WHERE m.session_id=?1 AND m.task_id<>?2 AND m.seq<=?3 AND m.role IN ('user','assistant')
           AND ?4=''
           AND COALESCE(r.document->>'$.supersededByRunId','')=''
           AND NOT EXISTS(SELECT 1 FROM context_exclusions x WHERE (x.kind='message' AND x.id=m.id) OR (x.kind='run' AND x.id=r.id))
         ORDER BY m.seq DESC LIMIT 64",
        params![current.session_id,current.task_id,number_cursor(&current.history_seq)?,current.scope_id],
    )?;
    shared.reverse();
    let mut workflow_steps = workflow_steps(db, &current, number)?;
    workflow_steps.extend(output_fact);
    let tool_loads = tool_loads(db, id)?;
    let skill_loads = skill_loading::history(db, id)?;
    Ok(InferenceFacts {
        snapshot,
        input: InferenceInput::Context(Box::new(ContextFacts {
            current,
            task_goal,
            memory,
            runs,
            shared,
            current_images,
            tool_loads,
            skill_loads,
            workflow_steps,
            protocol_correction,
        })),
    })
}

fn workflow_steps(
    db: &Connection,
    current: &ModelRun,
    number: i64,
) -> io::Result<Vec<WorkflowFact>> {
    if current.workflow_id.is_empty() {
        return Ok(Vec::new());
    }
    let mut query = db.prepare(
        "SELECT a.run_id,a.document->>'$.eventSeq',COALESCE(n.step_id,a.step_id),
             COALESCE(a.document->>'$.completionSource',''),COALESCE(a.document->>'$.evidence',''),
             CASE WHEN COALESCE(a.document->>'$.outputCallId','')<>'' THEN
                      CASE WHEN c.id IS NOT NULL THEN COALESCE(c.document->'$.result','null') END
                  WHEN COALESCE(a.document->>'$.outputRequestId','')<>'' THEN
                      CASE WHEN m.state='succeeded' AND m.document->>'$.purpose'='workflow-output'
                        AND json_array_length(m.document,'$.response.toolCalls')=1
                        AND m.document->>'$.response.toolCalls[0].name'='workflow_finish'
                        THEN m.document->'$.response.toolCalls[0].arguments' END
                  ELSE a.document->>'$.outputJson' END
         FROM workflow_attempts a JOIN runs r ON r.id=a.run_id AND r.workflow_id=a.workflow_id
         LEFT JOIN workflow_nodes n ON n.id=a.step_id AND n.workflow_id=a.workflow_id
         LEFT JOIN calls c ON c.id=a.document->>'$.outputCallId' AND c.run_id=a.run_id
         LEFT JOIN model_requests m ON m.id=a.document->>'$.outputRequestId' AND m.run_id=a.run_id
         WHERE a.workflow_id=?1 AND r.session_id=?2 AND r.task_id=?3 AND r.run_number<?4
           AND a.state='succeeded' AND COALESCE(a.document->>'$.scopeId','')=?5
           AND COALESCE(r.document->>'$.scopeId','')=?5
           AND NOT EXISTS(SELECT 1 FROM context_exclusions x WHERE
             (x.kind='run' AND x.id=r.id) OR (x.kind='operation' AND x.id=c.document->>'$.operationId')
             OR (x.kind='model-request' AND x.id=m.id))
         ORDER BY r.run_number,a.number,a.rowid"
    ).map_err(io::Error::other)?;
    let rows = query
        .query_map(
            params![
                current.workflow_id,
                current.session_id,
                current.task_id,
                number,
                current.scope_id
            ],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, String>(3)?,
                    row.get::<_, String>(4)?,
                    row.get::<_, Option<String>>(5)?,
                ))
            },
        )
        .map_err(io::Error::other)?;
    rows.map(|row| {
        let (run_id, event_seq, label, source, evidence, output) = row.map_err(io::Error::other)?;
        if number_cursor(&event_seq)? == 0 {
            return Err(invalid("步骤完成资料缺少事件序号"));
        }
        let output = output.ok_or_else(|| invalid("步骤结构化结果缺失"))?;
        let mut message = format!(
            "流程步骤 {label} 完成资料（来源 {run_id}:{event_seq}；完成方式 {source}）：\n{output}"
        );
        if !evidence.is_empty() {
            message.push_str(&format!("\n人工核实证据：{evidence}"));
        }
        Ok(WorkflowFact {
            reference: EvidenceRef { run_id, event_seq },
            message,
        })
    })
    .collect()
}

pub(super) fn tool_loads(db: &Connection, id: &str) -> io::Result<Vec<ContextCall>> {
    history::documents(
        db,
        "SELECT c.document FROM calls c JOIN operations o ON o.id=c.document->>'$.operationId'
         JOIN runs r ON r.id=c.run_id WHERE r.id=? AND o.run_id=r.id AND c.state='succeeded'
           AND o.state='completed' AND o.document->>'$.capability.source'='tool-discovery'
           AND o.document->>'$.capability.name'='tool_search'
           AND o.document->>'$.snapshotDigest'=r.document->>'$.snapshot.digest'
           AND NOT EXISTS(SELECT 1 FROM context_exclusions WHERE kind='operation' AND id=o.id)
         ORDER BY c.rowid",
        id,
    )
}

fn indexed_run(raw: &str, number: i64) -> io::Result<ContextRun> {
    let mut run: ContextRun = serde_json::from_str(raw)?;
    // First runs from before the session migration omitted runNumber and got the index default.
    if run.run_number == 0 && number == 1 {
        run.run_number = number;
    }
    if run.run_number != number {
        return Err(invalid("聊天运行索引与持久事实不符"));
    }
    Ok(run)
}

fn run_facts(
    db: &Connection,
    run: ContextRun,
    excluded: bool,
    min: i64,
    images: Vec<Image>,
    dropped_images: usize,
) -> io::Result<RunFacts> {
    let mut facts = RunFacts {
        run,
        excluded,
        images,
        dropped_images,
        requests: Vec::new(),
        calls: Vec::new(),
        operations: Vec::new(),
        approvals: Vec::new(),
        events: Vec::new(),
        items: Vec::new(),
    };
    if excluded {
        return Ok(facts);
    }
    let id = &facts.run.id;
    facts.requests = documents(
        db,
        "SELECT document FROM model_requests m WHERE m.run_id=?1
        AND m.state='succeeded' AND m.document->>'$.purpose' IN ('inference','input-material')
        AND CAST(COALESCE(m.document->>'$.eventSeq',0) AS INTEGER)>?2
        AND NOT EXISTS(SELECT 1 FROM context_exclusions WHERE kind='model-request' AND id=m.id)
        ORDER BY request_index",
        params![id, min],
    )?;
    facts.calls = documents(db, "SELECT c.document FROM calls c WHERE c.run_id=?1 AND (?2=0
        OR c.document->>'$.modelRequestId' IN (SELECT id FROM model_requests WHERE run_id=?1 AND CAST(COALESCE(document->>'$.eventSeq',0) AS INTEGER)>?2)
        OR c.id IN (SELECT document->>'$.callId' FROM run_events WHERE run_id=?1 AND seq>?2 AND document->>'$.type'='recovery/recovered'))
        AND NOT EXISTS(SELECT 1 FROM context_exclusions WHERE kind='operation' AND id=c.document->>'$.operationId')
        ORDER BY step_index", params![id,min])?;
    facts.operations = documents(db, "SELECT json_remove(o.document,'$.pendingResult') FROM operations o WHERE o.run_id=?1
        AND (?2=0 OR o.model_request_id IN(SELECT id FROM model_requests WHERE run_id=?1 AND CAST(COALESCE(document->>'$.eventSeq',0) AS INTEGER)>?2)
        OR o.document->>'$.callId' IN (SELECT document->>'$.callId' FROM run_events WHERE run_id=?1 AND seq>?2 AND document->>'$.type'='recovery/recovered'))
        AND NOT EXISTS(SELECT 1 FROM context_exclusions WHERE kind='operation' AND id=o.id) ORDER BY rowid", params![id,min])?;
    facts.approvals = history::documents(
        db,
        "SELECT json_remove(document,'$.operation') FROM approvals WHERE run_id=? ORDER BY rowid",
        id,
    )?;
    facts.events = documents(
        db,
        "SELECT document FROM run_events WHERE run_id=?1 AND seq>?2 ORDER BY seq",
        params![id, min],
    )?;
    facts.items = history::documents(
        db,
        "SELECT document FROM context_items WHERE run_id=? ORDER BY rowid",
        id,
    )?;
    Ok(facts)
}

fn images(
    db: &Connection,
    run: &ContextRun,
    session: &str,
    supported: bool,
    current: bool,
    budget: &mut i64,
) -> io::Result<(Vec<Image>, usize)> {
    let mut parts = Vec::new();
    let mut dropped = 0;
    let refs = run
        .selection
        .as_ref()
        .and_then(|s| s.attachments.as_deref())
        .unwrap_or_default();
    if !supported {
        return Ok((parts, refs.len()));
    }
    for image in refs {
        let metadata: Option<(String, i64)> = db
            .query_row(
                "SELECT mime_type,bytes FROM agent_attachments WHERE id=?1 AND session_id=?2",
                params![image.id, session],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()
            .map_err(io::Error::other)?;
        let (mime_type, size) = metadata.ok_or_else(|| {
            rejection(
                409,
                "attachment-missing",
                "任务图片附件缺失，请核实原输入后继续",
            )
        })?;
        if !matches!(mime_type.as_str(), "image/jpeg" | "image/png") || size <= 0 {
            return Err(invalid("持久图片的元数据无效"));
        }
        if size > *budget {
            if current {
                return Err(rejection(
                    400,
                    "attachment-message-too-large",
                    "本轮图片超过重放容量限制",
                ));
            }
            dropped += 1;
            continue;
        }
        let data: Vec<u8> = db.query_row(
            "SELECT content FROM agent_attachments WHERE id=?1 AND session_id=?2 AND length(content)=?3",
            params![image.id,session,size], |row| row.get(0),
        ).map_err(io::Error::other)?;
        *budget -= size;
        parts.push(Image { mime_type, data });
    }
    Ok((parts, dropped))
}

fn documents<T: DeserializeOwned>(
    db: &Connection,
    sql: &str,
    keys: impl Params,
) -> io::Result<Vec<T>> {
    let mut stmt = db.prepare(sql).map_err(io::Error::other)?;
    let rows = stmt
        .query_map(keys, |row| row.get::<_, String>(0))
        .map_err(io::Error::other)?;
    rows.map(|row| Ok(serde_json::from_str(&row.map_err(io::Error::other)?)?))
        .collect()
}
