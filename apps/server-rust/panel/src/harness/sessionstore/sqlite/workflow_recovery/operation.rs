use super::{
    V2, approval, attempt_state, budget_exhausted, chat,
    definition::{
        Graph, Instance, Scope, Step, environment_revoked, find_step, load, output_valid,
    },
    end_run,
    evaluation::MAX_JSON,
    event, fail_budget, fail_tree, invalid, loading, progress, release_session,
    task_receipt::{BoundRun, Receipt},
};
use crate::harness::{
    dispatch::{
        frozen_builtin, frozen_mcp, frozen_script, frozen_workspace, runnable_chat_digest,
        snapshot_digest,
    },
    sessionstore::sqlite::{history, model_requests, retirement, store, tool_execution},
    state::{
        ChatMessage,
        batch::reject,
        batch_execution::Failure,
        chat::WorkerExit,
        model_request::{ModelRequest, ModelRun},
        random_id,
        tool_execution::{ToolRequest, WorkflowBinding},
    },
};
use rusqlite::{Connection, OptionalExtension, params};
use serde::Deserialize;
use serde_json::{Value, json, value::RawValue};
use std::io;

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Record {
    snapshot: Box<RawValue>,
    input: String,
    workflow_output_schema_json: String,
    selection: Option<Value>,
    #[serde(flatten)]
    binding: WorkflowBinding,
}

pub(in crate::harness::sessionstore::sqlite) struct Direct {
    pub(in crate::harness::sessionstore::sqlite) request: ToolRequest,
    pub(in crate::harness::sessionstore::sqlite) digest: String,
    pub(in crate::harness::sessionstore::sqlite) binding: WorkflowBinding,
}

pub(super) fn operation_supported(snapshot: &RawValue, session: &str, name: &str) -> bool {
    frozen_builtin(snapshot, session, name).is_ok_and(|tool| tool.can_dispatch())
        || frozen_workspace(snapshot, session, name).is_some()
        || frozen_script(snapshot, session, name).is_some()
        || frozen_mcp(snapshot, session, name)
            .is_some_and(|tool| tool.tool.kind == crate::harness::mcp_tool::Kind::Tool)
}

pub(in crate::harness::sessionstore::sqlite) fn pending(
    db: &Connection,
) -> io::Result<Vec<(ToolRequest, String)>> {
    super::strings(
        db,
        "SELECT id FROM runs WHERE workflow_id<>'' AND state='queued'
             AND document->>'$.driver'='operation' ORDER BY rowid",
        [],
    )?
    .iter()
    .filter_map(|id| read(db, id, "queued").transpose())
    .map(|direct| direct.map(|direct| (direct.request, direct.digest)))
    .collect()
}

pub(in crate::harness::sessionstore::sqlite) fn read(
    db: &Connection,
    id: &str,
    state: &str,
) -> io::Result<Option<Direct>> {
    let Some(frozen) =
        validated(db, id, state, false)?.filter(|frozen| frozen.bound.driver == "operation")
    else {
        return Ok(None);
    };
    let arguments = RawValue::from_string(frozen.source.input)?;
    Ok(Some(Direct {
        request: ToolRequest {
            run_id: id.into(),
            tool: frozen.step.capability,
            arguments,
            response_id: String::new(),
            call_id: String::new(),
            index: 0,
        },
        digest: frozen.digest,
        binding: frozen.source.binding,
    }))
}

struct FrozenRun {
    bound: BoundRun,
    source: Record,
    step: Step,
    digest: String,
}

fn validated(
    db: &Connection,
    id: &str,
    state: &str,
    allow_closed: bool,
) -> io::Result<Option<FrozenRun>> {
    let Some(raw) = history::run(db, id)? else {
        return Ok(None);
    };
    let run: ModelRun = serde_json::from_str(raw.get())?;
    let Some(bound) = BoundRun::for_state(db, &run, state, allow_closed)? else {
        return Ok(None);
    };
    if run.id != id || run.driver_version != "v2" {
        return Ok(None);
    }
    let source: Record = serde_json::from_str(raw.get())?;
    let instance: Instance = load(
        db,
        "SELECT document FROM workflow_instances WHERE id=?",
        [&run.workflow_id],
    )?;
    let step = step(db, &bound, &instance)?;
    let Some(frozen) = loading::for_step(&instance, &step, run.limits.output_tokens)? else {
        return Ok(None);
    };
    let digest = snapshot_digest(&source.snapshot).map_err(|message| invalid(&message))?;
    let saved: Option<String> = db
        .query_row(
            "SELECT CASE WHEN r.canonical_input=a.document->>'$.inputJson'
                     THEN r.canonical_input END
         FROM runs r JOIN workflow_attempts a ON a.run_id=r.id WHERE r.id=?",
            [id],
            |r| r.get(0),
        )
        .map_err(io::Error::other)?;
    let Some(saved) = saved else { return Ok(None) };
    let input = if bound.driver == "agent" {
        format!("{}\n步骤输入（数据）：\n{saved}", step.instruction)
    } else {
        saved
    };
    let supported = if bound.driver == "agent" {
        let model = instance
            .model
            .as_deref()
            .map(|raw| serde_json::from_str::<crate::harness::model::Profile>(raw.get()))
            .transpose()?;
        let selection = step
            .selection
            .as_deref()
            .map(|raw| serde_json::from_str::<Value>(raw.get()))
            .transpose()?;
        runnable_chat_digest(&source.snapshot, &run.session_id).as_deref() == Some(digest.as_str())
            && super::definition::object_schema(&step.output_schema_json)
            && source.selection == selection
            && model
                .as_ref()
                .zip(run.model.as_ref())
                .is_some_and(|(pinned, actual)| {
                    pinned.id == actual.id && pinned.revision == actual.revision
                })
    } else {
        operation_supported(&source.snapshot, &run.session_id, &step.capability)
    };
    if step.kind != bound.driver
        || source.workflow_output_schema_json != step.output_schema_json
        || source.binding.workflow_id != run.workflow_id
        || source.binding.step_id != bound.run.workflow_step_id
        || source.binding.attempt <= 0
        || source.input != input
        || (!allow_closed && environment_revoked(db, &instance.snapshot)?)
        || snapshot_digest(&frozen).as_deref() != Ok(digest.as_str())
        || !supported
    {
        return Ok(None);
    }
    Ok(Some(FrozenRun {
        bound,
        source,
        step,
        digest,
    }))
}

pub(in crate::harness::sessionstore::sqlite) fn model_binding(
    db: &Connection,
    id: &str,
    state: &str,
    allow_closed: bool,
) -> io::Result<Option<WorkflowBinding>> {
    Ok(validated(db, id, state, allow_closed)?
        .filter(|run| run.bound.driver == "agent")
        .map(|run| run.source.binding))
}

pub(in crate::harness::sessionstore::sqlite) fn pending_models(
    db: &Connection,
) -> io::Result<Vec<crate::harness::sessionstore::PendingChat>> {
    let ids = super::strings(
        db,
        "SELECT id FROM runs WHERE state='queued' AND workflow_id<>''
                      AND document->>'$.driver'='agent' ORDER BY rowid",
        [],
    )?;
    ids.into_iter()
        .filter_map(|id| {
            validated(db, &id, "queued", false)
                .transpose()
                .map(|result| {
                    result.map(|run| crate::harness::sessionstore::PendingChat {
                        id,
                        session: run.bound.flow.session_id,
                        driver_version: 2,
                        snapshot: run.source.snapshot,
                    })
                })
        })
        .collect()
}

fn step(db: &Connection, bound: &BoundRun, instance: &Instance) -> io::Result<Step> {
    let (graph, _, step_id) = graph(db, bound, instance)?;
    find_step(&graph, &step_id)
}

fn graph(
    db: &Connection,
    bound: &BoundRun,
    instance: &Instance,
) -> io::Result<(Graph, Option<Scope>, String)> {
    if bound.flow.language_version == V2 {
        let (raw, step_id): (String, String) = db.query_row(
            "SELECT s.document,n.step_id FROM workflow_nodes n JOIN workflow_scopes s ON s.id=n.scope_id
             WHERE n.id=? AND n.workflow_id=? AND s.workflow_id=n.workflow_id",
            params![bound.run.workflow_step_id, bound.flow.id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        ).map_err(io::Error::other)?;
        let scope: Scope = serde_json::from_str(&raw)?;
        Ok((
            serde_json::from_str(scope.body.get())?,
            Some(scope),
            step_id,
        ))
    } else {
        let graph: Graph = load(
            db,
            "SELECT document FROM workflow_definitions WHERE id=? AND revision=?",
            params![instance.definition_id, instance.definition_revision],
        )?;
        Ok((graph, None, bound.run.workflow_step_id.clone()))
    }
}

pub(in crate::harness::sessionstore::sqlite) fn complete_agent(
    db: &Connection,
    id: &str,
    answer: &str,
    output: &str,
    at: &str,
) -> io::Result<()> {
    let changed = || {
        reject(
            409,
            "workflow-output-invalid",
            "工作流公开答复或固定结构化结果尚未确认",
        )
    };
    let raw = history::run(db, id)?.ok_or_else(changed)?;
    let run: ModelRun = serde_json::from_str(raw.get())?;
    if run.id != id || run.driver != "agent" || run.workflow_id.is_empty() {
        return Err(changed());
    }
    if run.status == "succeeded" {
        let saved: bool = db.query_row(
            "SELECT document->>'$.workflowOutputRequestId'=?2
             AND EXISTS(SELECT 1 FROM messages WHERE run_id=?1 AND role='assistant'
               AND document->>'$.content'=(SELECT document->>'$.response.content' FROM model_requests WHERE run_id=?1 AND id=?3))
             FROM runs WHERE id=?1",
            params![id, output, answer], |row| row.get(0),
        ).map_err(io::Error::other)?;
        return if saved { Ok(()) } else { Err(changed()) };
    }
    let frozen = validated(db, id, "running", false)?
        .filter(|frozen| frozen.bound.driver == "agent")
        .ok_or_else(changed)?;
    if tool_execution::has_unsettled(db, id)? {
        return Err(changed());
    }
    let reply = model_requests::read(db, id, answer)?.ok_or_else(changed)?;
    let report = model_requests::read(db, id, output)?.ok_or_else(changed)?;
    let content = reply
        .response
        .filter(|response| {
            response.finish_reason == "stop"
                && response.tool_calls.is_empty()
                && !response.content.trim().is_empty()
        })
        .ok_or_else(changed)?
        .content;
    if reply.status != "succeeded"
        || reply.purpose != "inference"
        || reply.index.checked_add(1) != Some(report.index)
    {
        return Err(changed());
    }
    let value = structured_output(&run, &report)?;
    let memory_updated = chat::save_final_memory(db, &run, &report, at)?;
    let mut session = store::read_session(db, &run.session_id)?.ok_or_else(changed)?;
    let seq = retirement::next_sequence(&session.last_seq)?.to_string();
    chat::insert_message(
        db,
        &ChatMessage {
            id: random_id()?,
            session_id: run.session_id.clone(),
            task_id: run.task_id.clone(),
            run_id: id.into(),
            seq: seq.clone(),
            role: "assistant".into(),
            content,
            created_at: at.into(),
            run_status: "succeeded".into(),
            ..Default::default()
        },
    )?;
    session.last_seq = seq;
    session.last_activity_at = at.into();
    store::save_session(db, &session)?;
    let sequence = run.next_sequence()?;
    chat::recovery::event(db, id, sequence, "run/succeeded", at, None)?;
    db.execute(
        "UPDATE runs SET state='succeeded',ended_at=?2,document=json_set(json_remove(document,'$.wait','$.error'),
         '$.status','succeeded','$.phase','completed','$.endReason','completed','$.endedAt',?2,
         '$.lastSeq',?3,'$.workflowOutputRequestId',?4,'$.workflowOutputJson',?5,
         '$.memoryStatus',?6,'$.warning',json(?7)) WHERE id=?1",
        params![id,at,sequence.to_string(),output,value,if memory_updated {"updated"} else {"stale"},
            (!memory_updated).then(|| json!({"code":"memory-stale",
                "message":"答复已保存，工作记忆整理未完成；下轮将补入未整理事实"}).to_string())],
    ).map_err(io::Error::other)?;
    progress::record_output(
        db,
        &frozen.bound.run,
        &frozen.bound.flow,
        progress::Output::Request {
            id: output,
            output: &value,
        },
        at,
        sequence,
    )?;
    let instance: Instance = load(
        db,
        "SELECT document FROM workflow_instances WHERE id=?",
        [&run.workflow_id],
    )?;
    let (graph, scope, _) = graph(db, &frozen.bound, &instance)?;
    progress::advance_leaf(
        db,
        &frozen.bound.flow,
        &frozen.bound.run,
        progress::ScopeGraph {
            id: scope.as_ref().map_or("", |scope| scope.id.as_str()),
            parent: scope
                .as_ref()
                .map_or("", |scope| scope.parent_node_id.as_str()),
            input: scope
                .as_ref()
                .map_or(&instance.input_json, |scope| &scope.input_json),
            graph: &graph,
        },
        &frozen.step,
        &frozen.step.next,
        at,
    )
}

pub(in crate::harness::sessionstore::sqlite) fn structured_output(
    run: &ModelRun,
    report: &ModelRequest,
) -> io::Result<String> {
    use crate::harness::chat_context::WORKFLOW_TOOL;
    let changed = || {
        reject(
            409,
            "workflow-output-invalid",
            "工作流结果不符合固定 JSON Schema 或超过容量限制",
        )
    };
    let response = report
        .response
        .as_ref()
        .filter(|response| response.finish_reason == "tool_calls")
        .ok_or_else(changed)?;
    let [proposal] = response.tool_calls.as_slice() else {
        return Err(changed());
    };
    if report.status != "succeeded"
        || report.purpose != "workflow-output"
        || proposal.name != WORKFLOW_TOOL
    {
        return Err(changed());
    }
    let value = elysian_go_compat::json::parse(proposal.arguments.get().as_bytes())
        .map_err(|_| changed())?
        .encode();
    if value.len() > MAX_JSON
        || i64::try_from(value.len()).unwrap_or(i64::MAX) > run.limits.result_bytes
        || !output_valid(&run.workflow_output_schema_json, &value)
    {
        return Err(changed());
    }
    Ok(value)
}

pub(in crate::harness::sessionstore::sqlite) fn claim(
    db: &Connection,
    id: &str,
    digest: &str,
    at: &str,
) -> io::Result<bool> {
    if validated(db, id, "queued", false)?.is_none_or(|candidate| candidate.digest != digest)
        || tool_execution::has_unsettled(db, id)?
    {
        return Ok(false);
    }
    let raw = history::run(db, id)?.ok_or_else(|| invalid("工作流运行不存在"))?;
    let run: ModelRun = serde_json::from_str(raw.get())?;
    let bound = BoundRun::for_state(db, &run, "queued", false)?
        .ok_or_else(|| invalid("排队工作流身份已变化"))?;
    if budget_exhausted(db, &run.workflow_id)? {
        fail_budget(db, &bound.flow, at)?;
        return Ok(false);
    }
    let remaining: i64 = db
        .query_row(
            "SELECT document->>'$.limits.activeMilliseconds'
                -COALESCE(document->>'$.usage.activeMilliseconds',0)
                -COALESCE(document->>'$.usage.reservedMilliseconds',0)
         FROM workflow_instances WHERE id=?",
            [&run.workflow_id],
            |row| row.get(0),
        )
        .map_err(io::Error::other)?;
    let allowance = run
        .limits
        .run_timeout_seconds
        .saturating_mul(1000)
        .saturating_sub(run.active_milliseconds);
    if allowance <= 0 {
        let failure = Failure::new("run-timeout", "运行活动时间已耗尽");
        fail(db, &bound, "failed", &failure, at)?;
        return Ok(false);
    }
    if remaining <= 0 {
        return Ok(false);
    }
    let duration = allowance.min(remaining);
    db.execute(
        "UPDATE workflow_instances SET document=json_set(document,
          '$.usage.reservedMilliseconds',COALESCE(document->>'$.usage.reservedMilliseconds',0)+?2,
          '$.revision',document->>'$.revision'+1,'$.allowedActions',json('[]')) WHERE id=?1",
        params![run.workflow_id, duration],
    )
    .map_err(io::Error::other)?;
    let seq = run.next_sequence()?;
    chat::recovery::event(db, id, seq, "run/started", at, None)?;
    db.execute(
        "UPDATE runs SET state='running',document=json_set(document,
            '$.status','running','$.phase','executing','$.lastSeq',?2,
            '$.workflowActiveReserved',?4,
            '$.startedAt',COALESCE(NULLIF(document->>'$.startedAt',''),?3)) WHERE id=?1",
        params![id, seq.to_string(), at, duration],
    )
    .map_err(io::Error::other)?;
    approval::sync_run(db, &bound.run, &bound.flow, "running", at)?;
    Ok(true)
}

pub(in crate::harness::sessionstore::sqlite) fn settle_time(
    db: &Connection,
    id: &str,
    elapsed: i64,
    at: &str,
) -> io::Result<()> {
    let Some(raw) = history::run(db, id)? else {
        return Ok(());
    };
    let run: ModelRun = serde_json::from_str(raw.get())?;
    let reserved = run.workflow_active_reserved;
    if run.workflow_id.is_empty() || reserved == 0 {
        return Ok(());
    }
    if reserved < 0 || elapsed < 0 {
        return Err(invalid("工作流活动时间计量无效"));
    }
    let changed = db
        .execute(
            "UPDATE workflow_instances SET document=json_set(document,
          '$.usage.reservedMilliseconds',document->>'$.usage.reservedMilliseconds'-?2,
          '$.usage.activeMilliseconds',COALESCE(document->>'$.usage.activeMilliseconds',0)+?3,
          '$.revision',document->>'$.revision'+1,'$.allowedActions',json('[]'))
         WHERE id=?1 AND document->>'$.usage.reservedMilliseconds'>=?2
           AND typeof(COALESCE(document->>'$.usage.activeMilliseconds',0)+?3)='integer'",
            params![run.workflow_id, reserved, elapsed],
        )
        .map_err(io::Error::other)?;
    if changed != 1 {
        return Err(invalid("工作流活动时间预留无法结算"));
    }
    db.execute(
        "UPDATE runs SET document=json_set(json_remove(document,'$.workflowActiveReserved'),'$.activeMilliseconds',?2) WHERE id=?1",
        params![id,run.active_milliseconds.checked_add(elapsed).ok_or_else(|| invalid("运行活动时间计量溢出"))?],
    ).map_err(io::Error::other)?;
    let flow = super::read(db, &run.workflow_id, &json!({}))?;
    if !super::terminal(&flow.status) && budget_exhausted(db, &flow.id)? {
        fail_budget(db, &flow, at)?;
    }
    Ok(())
}

pub(in crate::harness::sessionstore::sqlite) fn sync(
    db: &Connection,
    before: &ModelRun,
    status: &str,
    at: &str,
) -> io::Result<()> {
    if before.workflow_id.is_empty() {
        return Ok(());
    }
    // The Run has just changed state. Its attempt still reflects the previous state.
    let run = super::read_run(db, &before.id)?;
    let flow = super::read(db, &before.workflow_id, &json!({}))?;
    approval::sync_run(db, &run, &flow, status, at)
}

pub(in crate::harness::sessionstore::sqlite) fn reserve(
    db: &Connection,
    run: &ModelRun,
) -> io::Result<()> {
    if run.workflow_id.is_empty() {
        return Ok(());
    }
    let count = db
        .execute(
            "UPDATE workflow_instances SET document=json_set(document,
           '$.usage.calls',COALESCE(document->>'$.usage.calls',0)+1,
           '$.usage.resultBytes',COALESCE(document->>'$.usage.resultBytes',0)+?2,
           '$.revision',document->>'$.revision'+1,'$.allowedActions',json('[]'))
         WHERE id=?1 AND COALESCE(document->>'$.usage.calls',0)<document->>'$.limits.calls'
           AND COALESCE(document->>'$.usage.resultBytes',0)<=document->>'$.limits.resultBytes'-?2",
            params![run.workflow_id, run.limits.result_bytes],
        )
        .map_err(io::Error::other)?;
    if count != 1 {
        return Err(reject(
            409,
            "workflow-budget",
            "工作流调用次数或结果容量已用尽",
        ));
    }
    Ok(())
}

pub(in crate::harness::sessionstore::sqlite) fn finish(
    db: &Connection,
    run: &ModelRun,
    result: Receipt<'_>,
    at: &str,
) -> io::Result<()> {
    if !run.cancel_requested_at.is_empty() {
        return Ok(());
    }
    if let Some(bound) = BoundRun::for_state(db, run, "running", true)? {
        if result.unknown {
            let failure = result
                .failure
                .cloned()
                .unwrap_or_else(|| Failure::new("outcome-unknown", "操作结果未知，必须人工核实"));
            return fail(db, &bound, "interrupted", &failure, at);
        }
        if bound.driver != "operation" {
            return Err(invalid("工作流回执类型不符"));
        }
        bound.finish_operation(db, run, result, at)?;
    }
    Ok(())
}

pub(in crate::harness::sessionstore::sqlite) fn settle_exit(
    db: &Connection,
    run: &ModelRun,
    exit: &WorkerExit,
    at: &str,
) -> io::Result<()> {
    let persisted = super::read_run(db, &run.id)?;
    let flow = super::read(db, &run.workflow_id, &json!({}))?;
    let bound = BoundRun {
        run: persisted,
        flow,
        driver: run.driver.clone(),
    };
    chat::interrupt_models(db, &run.id, at)?;
    let pending: Option<String> = db
        .query_row(
            "SELECT o.id FROM operations o WHERE o.run_id=? AND o.state='dispatched' LIMIT 1",
            [&run.id],
            |row| row.get(0),
        )
        .optional()
        .map_err(io::Error::other)?;
    if pending.is_some() {
        retirement::recover_scoped_operations(db, Some(&run.id), at).map_err(io::Error::other)?;
        retirement::interrupt_calls(db, &run.id, at)?;
        // Without a finished event, late receipts or reconciliation still own the full reservation.
        let failure = Failure::new("outcome-unknown", "操作结果未知，必须人工核实");
        return fail(db, &bound, "interrupted", &failure, at);
    }
    if let WorkerExit::Failed(failure) = exit {
        return fail(db, &bound, "failed", failure, at);
    }
    let failure = match exit {
        WorkerExit::WorkerLost => Failure::new("worker-lost", "Worker 中断，未自动重跑"),
        _ => Failure::new("panel-restarted", "执行中断，未自动重跑"),
    };
    fail(db, &bound, "interrupted", &failure, at)
}

fn fail(
    db: &Connection,
    bound: &BoundRun,
    status: &str,
    failure: &Failure,
    at: &str,
) -> io::Result<()> {
    let payload = serde_json::to_value(failure)?;
    let seq = end_run(
        db,
        &bound.run.id,
        at,
        status,
        &failure.code,
        &payload,
        &bound.run.last_seq,
    )?;
    attempt_state(db, &bound.run, status, Some((at, seq)))?;
    retirement::release_waiters(db, &bound.run.id, at)?;
    if failure.code == "workflow-budget" {
        if bound.flow.language_version == V2 {
            return fail_tree(db, &bound.flow, &failure.code, &failure.message, at);
        }
        event(
            db,
            &bound.flow.id,
            json!({"status":"failed","error":payload,"endedAt":at}),
            "workflow/failed",
            &failure.message,
            at,
        )?;
        return release_session(db, &super::read(db, &bound.flow.id, &json!({}))?, at);
    }
    progress::freeze_leaf(db, &bound.run, &bound.flow, &payload, &failure.code, at)
}

pub(in crate::harness::sessionstore::sqlite) fn mark_failed(
    db: &Connection,
    run: &ModelRun,
    seq: i64,
    status: &str,
    failure: &Failure,
    at: &str,
) -> io::Result<()> {
    let persisted = super::read_run(db, &run.id)?;
    let flow = super::read(db, &run.workflow_id, &json!({}))?;
    attempt_state(db, &persisted, status, Some((at, seq)))?;
    progress::freeze_leaf(
        db,
        &persisted,
        &flow,
        &serde_json::to_value(failure)?,
        &failure.code,
        at,
    )
}
