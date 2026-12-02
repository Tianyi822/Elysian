use super::{
    approvals, chat_context, history, invalid, local_tool, model_requests, retirement,
    retirement_report, store,
};
use crate::harness::{
    chat_context::catalog::{SEARCH_NAME, SearchArgs, Snapshot as SearchSnapshot},
    dispatch::{
        FrozenBuiltin, frozen_builtin, frozen_local_tool, frozen_tool_search, runnable_chat_digest,
    },
    reconciliation::database_reference,
    schema,
    state::{
        batch::reject,
        batch_execution::Failure,
        chat::encode,
        chat_input,
        local_tool::LocalTool,
        model_request::ModelRun,
        random_id,
        tool_execution::{
            Attempt, Claim, DispatchKind, ExecutedTool, Operation, ToolOutcome, ToolRequest,
            ToolStart, Wait,
        },
    },
};
use elysian_go_compat::json::{Json, parse};
use rusqlite::{Connection, OptionalExtension, params};
use serde::Deserialize;
use serde_json::{Value, json, value::RawValue};
use std::{collections::HashSet, io};

const TRUSTED_READ: &str = "trusted-read-only";

pub(super) fn start(db: &Connection, request: &ToolRequest, at: &str) -> io::Result<ToolStart> {
    let run = running(db, &request.run_id, false)?;
    let response = model_requests::read(db, &run.id, &request.response_id)?
        .filter(|record| {
            record.status == "succeeded"
                && record.purpose == "inference"
                && record.index.checked_add(1) == Some(run.usage.model_requests)
        })
        .ok_or_else(changed)?;
    if run.snapshot.as_ref().is_some_and(|snapshot| {
        matches!(
            snapshot.tool_loading.as_str(),
            "on-demand/v1" | "on-demand/v2"
        )
    }) && !response.tool_names.contains(&request.tool)
    {
        return Err(reject(409, "tool-not-loaded", "本次模型请求未加载该工具"));
    }
    let proposals = &response.response.as_ref().ok_or_else(changed)?.tool_calls;
    let call = proposals
        .get(request.index)
        .filter(|call| call.id == request.call_id && call.name == request.tool)
        .ok_or_else(changed)?;
    let arguments = object(&call.arguments)?;
    if arguments != object(&request.arguments)? {
        return Err(changed());
    }
    if request.index == 0 {
        let mut seen = HashSet::new();
        for (index, proposal) in proposals.iter().enumerate() {
            if let Some(identity) = website_request(&proposal.name, &proposal.arguments)? {
                if !seen.insert(identity.to_owned()) {
                    return Err(reject(
                        409,
                        "request-id-conflict",
                        "同批操作重复使用了网站 requestId，本批未执行",
                    ));
                }
                check_website_request(db, request, index, proposal, &identity)?;
            }
        }
    } else if let Some(identity) = website_request(&call.name, &call.arguments)? {
        check_website_request(db, request, request.index, call, &identity)?;
    }
    let index = i64::try_from(request.index).map_err(|_| changed())?;
    let snapshot = snapshot(db, &run.id)?;
    let mixed_input = proposals.len() > 1 && proposals.iter().any(|c| c.name == chat_input::TOOL);
    let local = if mixed_input {
        Some(LocalTool::Input)
    } else {
        LocalTool::named(&request.tool)
    };
    if let Some(tool) = local {
        if run.driver_version != "v2"
            || (matches!(tool, LocalTool::History) && !run.continuous())
            || !frozen_local_tool(&snapshot, &run.session_id, tool)
        {
            return Err(reject(409, "tool-denied", "该运行不支持此内置工具"));
        }
        return local_tool::execute(db, &run, request, arguments, tool, at, mixed_input);
    }
    let (capability, digest, claims, discovery, write_decision, kind, task) =
        if request.tool == SEARCH_NAME {
            if run.driver_version != "v2" {
                return Err(changed());
            }
            let document = frozen_tool_search(&snapshot, &run.session_id).map_err(|_| changed())?;
            let catalog: SearchSnapshot = serde_json::from_str(snapshot.get())?;
            let args = SearchArgs::parse(&call.arguments)
                .map_err(|_| reject(400, "invalid-tool-search", "工具搜索参数无效"))?;
            (
                document,
                catalog.digest.clone(),
                Vec::new(),
                Some((catalog, args)),
                None,
                DispatchKind::Read,
                None,
            )
        } else {
            let frozen =
                frozen_builtin(&snapshot, &run.session_id, &request.tool).map_err(|_| changed())?;
            let decision = frozen.write_decision();
            if !frozen.direct_read() && decision.is_none() {
                return Err(reject(409, "tool-unavailable", "工具尚未接入此派发路径"));
            }
            schema::check(frozen.parameters(), &call.arguments)
                .map_err(|_| reject(400, "invalid-arguments", "模型参数不符合固定工具描述符"))?;
            let claims = frozen.claims(&serde_json::from_str(&arguments)?);
            let task = frozen
                .task_intent(&arguments)
                .map_err(|message| reject(400, "invalid-arguments", message))?;
            (
                frozen.document.clone(),
                frozen.digest().into(),
                claims,
                None,
                decision,
                frozen.dispatch_kind(),
                task,
            )
        };
    let policy: SnapshotPolicy = serde_json::from_str(snapshot.get())?;
    let claims_digest = crate::tools::digest(encode(&claims)?.as_bytes());
    let prior: Option<(String, String)> = db.query_row(
        "SELECT state,CAST(document AS TEXT) FROM operations WHERE run_id=?1 AND model_request_id=?2 AND call_index=?3",
        params![run.id, request.response_id, index], |row| Ok((row.get(0)?, row.get(1)?)),
    ).optional().map_err(io::Error::other)?;
    let mut operation = if let Some((status, raw)) = prior {
        let prior: Operation = serde_json::from_str(&raw)?;
        if prior.model_call_id != call.id
            || prior.arguments_json != arguments
            || prior.snapshot_digest != digest
            || object(&prior.capability)? != object(&capability)?
            || status != prior.status
        {
            return Err(changed());
        }
        if status == "completed" {
            return completed_call(db, &prior).map(ToolStart::Completed);
        }
        if !matches!(status.as_str(), "waiting-approval" | "waiting-resource")
            || !prior.dispatch_id.is_empty()
        {
            return Err(reject(
                409,
                "outcome-unknown",
                "同一操作已经派发或结果未确认，禁止重复提交",
            ));
        }
        if prior.claims_digest != claims_digest
            || prior.resource_claims != claims
            || !prior.ended_at.is_empty()
            || prior.permission_mode != policy.permission_mode
            || prior.policy_version != policy.policy_version
            || prior.decision_source != write_decision.unwrap_or(TRUSTED_READ)
            || prior.task.is_some()
        {
            return Err(changed());
        }
        prior
    } else {
        Operation {
            id: random_id()?,
            run_id: run.id.clone(),
            task_id: run.task_id.clone(),
            model_request_id: request.response_id.clone(),
            call_index: request.index,
            model_call_id: call.id.clone(),
            arguments_json: arguments,
            snapshot_digest: digest,
            capability,
            workspace_revision: run.workspace_revision,
            claims_digest,
            resource_claims: claims,
            policy: write_decision.unwrap_or(TRUSTED_READ).into(),
            decision_source: write_decision.unwrap_or(TRUSTED_READ).into(),
            source: "model".into(),
            policy_version: policy.policy_version,
            permission_mode: policy.permission_mode,
            status: "waiting-resource".into(),
            approval_id: String::new(),
            task: None,
            call_id: random_id()?,
            dispatch_id: String::new(),
            created_at: at.into(),
            dispatched_at: String::new(),
            resource_wait: None,
            ended_at: String::new(),
            error: None,
        }
    };
    let next_index = run
        .resume
        .as_ref()
        .filter(|cursor| cursor.response_id == request.response_id)
        .map_or(0, |cursor| cursor.call_index);
    if next_index != request.index || has_unsettled(db, &run.id)? {
        return Err(reject(
            409,
            "outcome-unknown",
            "原调用尚未结清或模型游标已变化",
        ));
    }
    if write_decision.is_some()
        && !task_control(&operation)
        && let Some(conflict) = unknown_external(db)?
    {
        operation.status = "waiting-resource".into();
        operation.resource_wait = Some(wait_reason(conflict, at));
        interrupt_waiter(db, &run, &mut operation, at)?;
        return Ok(ToolStart::Interrupted);
    }
    if write_decision == Some("human-approval") {
        if operation.approval_id.is_empty() {
            approvals::request(db, &run, &mut operation, at)?;
            return Ok(ToolStart::WaitingApproval);
        }
        approvals::check(db, &operation, at)?;
    } else if !operation.approval_id.is_empty() {
        return Err(changed());
    }
    let existing: Option<(String, String)> = db
        .query_row(
            "SELECT state,CAST(document AS TEXT) FROM resource_leases WHERE id=? AND operation_id=? AND run_id=?",
            params![operation.id, operation.id, operation.run_id],
            |row| Ok((row.get(0)?,row.get(1)?)),
        )
        .optional()
        .map_err(io::Error::other)?;
    match existing {
        None => {
            let lease = encode(
                &json!({"id":operation.id,"operationId":operation.id,"runId":run.id,
                "scopeId":operation.id,"state":"waiting","claims":operation.resource_claims,"createdAt":at}),
            )?;
            db.execute("INSERT INTO resource_leases(id,run_id,operation_id,state,document) VALUES(?,?,?,'waiting',?)",
                params![operation.id, run.id, operation.id, lease]).map_err(io::Error::other)?;
        }
        Some((status, raw)) if status == "waiting" => {
            let lease: LeaseClaims = serde_json::from_str(&raw)?;
            if lease.claims.as_deref() != Some(operation.resource_claims.as_slice()) {
                return Err(changed());
            }
        }
        _ => return Err(changed()),
    }
    if !operation.resource_claims.is_empty()
        && let Some(conflict) = first_conflict(db, &operation)?
    {
        let unknown = conflict.unknown;
        operation.status = "waiting-resource".into();
        operation.resource_wait = Some(wait_reason(conflict, at));
        if unknown {
            interrupt_waiter(db, &run, &mut operation, at)?;
            return Ok(ToolStart::Interrupted);
        }
        save_operation(db, &operation, &encode(&operation)?)?;
        let sequence = append_event(
            db,
            &run,
            "resource/waiting",
            at,
            &operation.call_id,
            index,
            json!({"operationId":operation.id}),
        )?;
        db.execute("UPDATE runs SET state='waiting-resource',document=json_set(document,'$.status','waiting-resource',
            '$.phase','waiting-resource','$.lastSeq',?2,'$.resume',json_object('responseId',?3,'callIndex',?4)) WHERE id=?1",
            params![run.id, sequence, request.response_id, index]).map_err(io::Error::other)?;
        return Ok(ToolStart::Waiting);
    }
    let reserved = budget(db, &run)?;
    db.execute("UPDATE resource_leases SET state='held',document=json_set(document,'$.state','held') WHERE id=?1 AND state='waiting'",
        [&operation.id]).map_err(io::Error::other)?;
    operation.status = "dispatched".into();
    operation.resource_wait = None;
    operation.dispatch_id = random_id()?;
    operation.dispatched_at = at.into();
    if write_decision.is_some() {
        operation.task = task;
        if !operation.approval_id.is_empty() {
            approvals::consume(db, &operation.approval_id)?;
        }
    }
    let raw = encode(&operation)?;
    save_operation(db, &operation, &raw)?;
    if write_decision.is_some() {
        let id = random_id()?;
        db.execute(
            "INSERT INTO execution_barriers(id,operation_id,run_id,state,document)
            VALUES(?1,?2,?3,'dispatched',?4)",
            params![
                id,
                operation.id,
                run.id,
                encode(&json!({"id":id,"operationId":operation.id,"runId":run.id,
                "status":"dispatched","createdAt":at}))?
            ],
        )
        .map_err(io::Error::other)?;
    }
    let record = Attempt {
        id: operation.call_id.clone(),
        run_id: run.id.clone(),
        operation_id: operation.id.clone(),
        model_request_id: request.response_id.clone(),
        model_call_id: call.id.clone(),
        tool: request.tool.clone(),
        arguments_json: operation.arguments_json.clone(),
        status: "running".into(),
        started_at: at.into(),
        step_index: run.usage.calls,
        args: None,
        truncated: false,
        reserved_result_bytes: reserved,
    };
    db.execute(
        "INSERT INTO calls(id,run_id,step_index,state,document) VALUES(?,?,?,'running',?)",
        params![record.id, run.id, record.step_index, encode(&record)?],
    )
    .map_err(io::Error::other)?;
    let sequence = append_event(
        db,
        &run,
        "call/started",
        at,
        &record.id,
        record.step_index,
        json!({"operationId":operation.id,"dispatchId":operation.dispatch_id}),
    )?;
    let calls = run.usage.calls.checked_add(1).ok_or_else(changed)?;
    db.execute(
        "UPDATE runs SET document=json_set(document,'$.lastSeq',?2,'$.usage.calls',?3) WHERE id=?1",
        params![run.id, sequence, calls],
    )
    .map_err(io::Error::other)?;
    if let Some((catalog, args)) = discovery {
        // Discovery only projects committed local records and the fixed catalog.
        // A single transaction commits both events, the receipt, and its resume cursor.
        let result = catalog.search(args, &chat_context::tool_loads(db, &run.id)?)?;
        let run = running(db, &run.id, true)?;
        return settle(db, &run, &operation, &ToolOutcome::Result(result), at)
            .map(ToolStart::Completed);
    }
    Ok(ToolStart::Dispatch {
        operation: RawValue::from_string(raw)?,
        kind,
    })
}

fn website_request(tool: &str, arguments: &RawValue) -> io::Result<Option<String>> {
    let path = match tool {
        "website_deployment_submit" => "/deployment/requestId",
        "website_rollback" => "/requestId",
        _ => return Ok(None),
    };
    let arguments: Value = serde_json::from_str(arguments.get())?;
    Ok(arguments
        .pointer(path)
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty())
        .map(str::to_owned))
}

fn check_website_request(
    db: &Connection,
    request: &ToolRequest,
    index: usize,
    proposal: &crate::harness::model::ToolCall,
    identity: &str,
) -> io::Result<()> {
    let previous = db.query_row(
        "SELECT document->>'$.capability.name',document->>'$.argumentsJson' FROM operations
         WHERE NOT (run_id=?1 AND model_request_id=?2 AND call_index=?3)
           AND document->>'$.capability.metadata.taskDomain'='website'
           AND CASE document->>'$.capability.name'
               WHEN 'website_deployment_submit' THEN json_extract(document->>'$.argumentsJson','$.deployment.requestId')
               WHEN 'website_rollback' THEN json_extract(document->>'$.argumentsJson','$.requestId')
           END=?4 LIMIT 1",
        params![request.run_id, request.response_id, i64::try_from(index).map_err(|_| changed())?, identity],
        |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)),
    ).optional().map_err(io::Error::other)?;
    if let Some((tool, arguments)) = previous {
        let original = RawValue::from_string(arguments)?;
        return if tool == proposal.name && object(&original)? == object(&proposal.arguments)? {
            Err(reject(
                409,
                "request-id-reused",
                "该网站 requestId 已有关联的持久操作，请沿用原操作核实",
            ))
        } else {
            Err(reject(
                409,
                "request-id-conflict",
                "该网站 requestId 已绑定其他操作参数或目标",
            ))
        };
    }
    Ok(())
}

pub(super) fn eligible_waiters(db: &Connection) -> io::Result<Vec<Operation>> {
    let mut query = db.prepare(
        "SELECT CAST(o.document AS TEXT),r.session_id,r.document->'$.snapshot' FROM resource_leases l
         JOIN operations o ON o.id=l.operation_id AND o.run_id=l.run_id
         JOIN runs r ON r.id=l.run_id JOIN sessions s ON s.id=r.session_id AND s.active_run_id=r.id
         WHERE l.state='waiting' AND l.id=o.id AND o.state='waiting-resource' AND r.state='waiting-resource'
           AND r.workflow_id='' AND s.active_workflow_id=''
           AND COALESCE(r.document->>'$.cancelRequestedAt','')=''
           AND COALESCE(r.document->>'$.supersededByRunId','')=''
           AND COALESCE(r.document->>'$.policyFrozen',0)=0
           AND o.document->>'$.capability.source'='builtin'
           AND o.document->>'$.decisionSource' IN ('trusted-read-only','human-approval','full-authorized') ORDER BY l.sequence",
    ).map_err(io::Error::other)?;
    let documents = query
        .query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, Option<String>>(2)?,
            ))
        })
        .and_then(|rows| rows.collect::<rusqlite::Result<Vec<_>>>())
        .map_err(io::Error::other)?;
    let mut waiters = Vec::new();
    for (raw, session, snapshot) in documents {
        let Some(snapshot) = snapshot else { continue };
        let snapshot = RawValue::from_string(snapshot)?;
        if runnable_chat_digest(&snapshot, &session).is_none() {
            continue;
        }
        let operation: Operation = serde_json::from_str(&raw)?;
        let capability: Value = serde_json::from_str(operation.capability.get())?;
        let Some(name) = capability["name"].as_str() else {
            continue;
        };
        let Ok(frozen) = frozen_builtin(&snapshot, &session, name) else {
            continue;
        };
        if (frozen.direct_read() || frozen.write_decision().is_some())
            && operation_matches_claim(&frozen, &operation)?
        {
            waiters.push(operation);
        }
    }
    Ok(waiters)
}

pub(super) fn promote(db: &Connection, at: &str) -> io::Result<usize> {
    let mut promoted = 0;
    let mut queued = i64::try_from(history::queued_count(db)?).map_err(|_| changed())?;
    for mut operation in eligible_waiters(db)? {
        let raw = history::run(db, &operation.run_id)?.ok_or_else(changed)?;
        let run: ModelRun = serde_json::from_str(raw.get())?;
        if run.status != "waiting-resource"
            || run.resume.as_ref().is_none_or(|cursor| {
                cursor.response_id != operation.model_request_id
                    || cursor.call_index != operation.call_index
            })
            || !operation.dispatch_id.is_empty()
        {
            return Err(changed());
        }
        let global = if operation.decision_source == TRUSTED_READ || task_control(&operation) {
            None
        } else {
            unknown_external(db)?
        };
        if let Some(conflict) = global.or(first_conflict(db, &operation)?) {
            if conflict.unknown {
                operation.resource_wait = Some(wait_reason(conflict, at));
                interrupt_waiter(db, &run, &mut operation, at)?;
            }
            continue;
        }
        if queued >= run.limits.queue_capacity {
            continue;
        }
        let index = i64::try_from(operation.call_index).map_err(|_| changed())?;
        let sequence = append_event(
            db,
            &run,
            "resource/ready",
            at,
            &operation.call_id,
            index,
            json!({"operationId":operation.id}),
        )?;
        db.execute(
            "UPDATE runs SET state='queued',document=json_set(document,'$.status','queued',
             '$.phase','queued','$.lastSeq',?2) WHERE id=?1",
            params![run.id, sequence],
        )
        .map_err(io::Error::other)?;
        promoted += 1;
        queued += 1;
    }
    Ok(promoted)
}

fn interrupt_waiter(
    db: &Connection,
    run: &ModelRun,
    operation: &mut Operation,
    at: &str,
) -> io::Result<()> {
    let failure = Failure::new(
        "resource-outcome-unknown",
        "此前操作结果待核实，本工具未派发，请核实后手动继续",
    );
    operation.ended_at = at.into();
    operation.error = Some(failure.clone());
    save_operation(db, operation, &encode(operation)?)?;
    retirement::release_waiters(db, &run.id, at)?;
    if !operation.approval_id.is_empty() {
        db.execute(
            "UPDATE approvals SET state='revoked',document=json_set(document,'$.status','revoked')
            WHERE id=?1 AND state IN ('pending','approved')",
            [&operation.approval_id],
        )
        .map_err(io::Error::other)?;
    }
    let seq = run.next_sequence()?;
    let event = encode(
        &json!({"runId":run.id,"seq":seq.to_string(),"type":"run/interrupted","at":at,"data":failure}),
    )?;
    db.execute(
        "INSERT INTO run_events(run_id,seq,document) VALUES(?,?,?)",
        params![run.id, seq, event],
    )
    .map_err(io::Error::other)?;
    db.execute(
        "UPDATE runs SET state='interrupted',ended_at=?2,document=json_set(document,
        '$.status','interrupted','$.memoryStatus','stale','$.error',json(?3),'$.endedAt',?2,
        '$.endReason','resource-outcome-unknown','$.lastSeq',?4) WHERE id=?1",
        params![run.id, at, encode(&failure)?, seq.to_string()],
    )
    .map_err(io::Error::other)?;
    let mut session = store::read_session(db, &run.session_id)?
        .filter(|session| session.active_run_id == run.id)
        .ok_or_else(changed)?;
    session.active_run_id.clear();
    session.last_activity_at = at.into();
    store::save_session(db, &session)?;
    retirement_report::save_terminal_result(db, &run.id)
}

pub(super) fn finish(
    db: &Connection,
    expected: &RawValue,
    outcome: &ToolOutcome,
    at: &str,
) -> io::Result<ExecutedTool> {
    let operation: Operation = serde_json::from_str(expected.get())?;
    let run = running(db, &operation.run_id, true)?;
    let capability: Value = serde_json::from_str(operation.capability.get())?;
    let name = capability["name"].as_str().ok_or_else(changed)?;
    let catalog = snapshot(db, &run.id)?;
    let frozen = frozen_builtin(&catalog, &run.session_id, name).map_err(|_| changed())?;
    let kind = frozen.dispatch_kind();
    if (!frozen.direct_read() && frozen.write_decision().is_none())
        || !operation_matches_claim(&frozen, &operation)?
    {
        return Err(changed());
    }
    let current: String = db.query_row(
        "SELECT CAST(document AS TEXT) FROM operations WHERE id=? AND run_id=? AND state='dispatched'",
        params![operation.id, run.id], |row| row.get(0),
    ).optional().map_err(io::Error::other)?.ok_or_else(changed)?;
    if current != expected.get() {
        return Err(changed());
    }
    if kind.writes() {
        if let ToolOutcome::Accepted(receipt) = outcome
            && kind == DispatchKind::Task
        {
            return accept(db, &run, &operation, receipt, at);
        }
        let confirmed = match outcome {
            ToolOutcome::Result(_) => kind == DispatchKind::Write,
            ToolOutcome::Failed(failure) => failure
                .evidence
                .as_ref()
                .is_some_and(|proof| proof.execution == "not-started" && proof.changes == "none"),
            ToolOutcome::Accepted(_) => false,
        };
        if !confirmed || db.execute("UPDATE execution_barriers SET state='confirmed',
            document=json_set(document,'$.status','confirmed') WHERE operation_id=?1 AND state='dispatched'",
            [&operation.id]).map_err(io::Error::other)? != 1
        {
            return Err(changed());
        }
    }
    let projected = match (name, outcome) {
        ("docker_containers_list" | "docker_images_list", ToolOutcome::Result(value)) => Some(
            ToolOutcome::Result(project_list(value, run.limits.result_bytes as usize)?),
        ),
        _ => None,
    };
    settle(
        db,
        &run,
        &operation,
        projected.as_ref().unwrap_or(outcome),
        at,
    )
    .map(ExecutedTool::Completed)
}

fn accept(
    db: &Connection,
    run: &ModelRun,
    operation: &Operation,
    receipt: &RawValue,
    at: &str,
) -> io::Result<ExecutedTool> {
    #[derive(Deserialize)]
    struct Accepted {
        value: Box<RawValue>,
        task: crate::task_records::Reference,
    }
    let accepted: Accepted = serde_json::from_str(receipt.get()).map_err(|_| changed())?;
    let original = operation.task.as_ref().ok_or_else(changed)?;
    let identity: Value = serde_json::from_str(accepted.value.get())?;
    let expected = accepted.task;
    let matches = if original.domain == "website" {
        crate::websites::website_task_matches(original, &expected)
    } else {
        let mut unbound = expected.clone();
        unbound.id.clear();
        original == &unbound
            && database_reference(&operation.arguments_json).as_ref() == Some(&expected)
    };
    if !matches
        || identity["id"].as_str() != Some(expected.id.as_str())
        || identity["requestId"].as_str() != Some(expected.request_id.as_str())
    {
        return Err(changed());
    }
    db.execute(
        "UPDATE operations SET state='waiting-task',document=json_set(document,
        '$.status','waiting-task','$.task',json(?2),'$.pendingResult',json(?3)) WHERE id=?1",
        params![operation.id, encode(&expected)?, accepted.value.get()],
    )
    .map_err(io::Error::other)?;
    let step: i64 = db
        .query_row(
            "SELECT step_index FROM calls WHERE id=?1 AND run_id=?2 AND state='running'",
            params![operation.call_id, run.id],
            |row| row.get(0),
        )
        .map_err(io::Error::other)?;
    let sequence = append_event(
        db,
        run,
        "operation/task-accepted",
        at,
        &operation.call_id,
        step,
        json!({"operationId":operation.id,"task":expected}),
    )?;
    if run.cancel_requested_at.is_empty() {
        db.execute(
            "UPDATE runs SET state='waiting-task',document=json_set(document,
            '$.status','waiting-task','$.phase','waiting-task','$.lastSeq',?2,
            '$.resume',json_object('responseId',?3,'callIndex',?4)) WHERE id=?1",
            params![
                run.id,
                sequence,
                operation.model_request_id,
                i64::try_from(operation.call_index).map_err(io::Error::other)?
            ],
        )
        .map_err(io::Error::other)?;
    } else {
        db.execute(
            "UPDATE runs SET document=json_set(document,'$.lastSeq',?2) WHERE id=?1",
            params![run.id, sequence],
        )
        .map_err(io::Error::other)?;
    }
    Ok(ExecutedTool::WaitingTask)
}

fn operation_matches_claim(frozen: &FrozenBuiltin, operation: &Operation) -> io::Result<bool> {
    Ok(operation.snapshot_digest == frozen.digest()
        && object(&operation.capability)? == object(&frozen.document)?
        && operation.resource_claims
            == frozen.claims(&serde_json::from_str(&operation.arguments_json)?)
        && operation.claims_digest
            == crate::tools::digest(encode(&operation.resource_claims)?.as_bytes()))
}

// Go projects list results on complete item boundaries before publishing the receipt.
fn project_list(value: &RawValue, limit: usize) -> io::Result<Box<RawValue>> {
    let rows: Vec<&RawValue> = serde_json::from_str(value.get())?;
    let mut projected = String::from("[");
    for row in rows.into_iter().take(200) {
        let separator = usize::from(projected.len() > 1);
        if projected.len() + separator + row.get().len() + 1 > limit {
            break;
        }
        if separator != 0 {
            projected.push(',');
        }
        projected.push_str(row.get());
    }
    projected.push(']');
    Ok(RawValue::from_string(projected)?)
}

fn settle(
    db: &Connection,
    run: &ModelRun,
    operation: &Operation,
    outcome: &ToolOutcome,
    at: &str,
) -> io::Result<Box<RawValue>> {
    let (step_index, call): (i64, String) = db.query_row(
        "SELECT step_index,CAST(document AS TEXT) FROM calls WHERE id=? AND run_id=? AND state='running'
         AND document->>'$.operationId'=?",
        params![operation.call_id, run.id, operation.id], |row| Ok((row.get(0)?, row.get(1)?)),
    ).optional().map_err(io::Error::other)?.ok_or_else(changed)?;
    let (result, failure) = match outcome {
        ToolOutcome::Result(value) if value.get().len() > run.limits.result_bytes as usize => (
            None,
            Some(Failure::new("result-too-large", "操作结果超过单次容量限制")),
        ),
        ToolOutcome::Result(value) => (Some(value), None),
        ToolOutcome::Failed(failure) => (None, Some(failure.clone())),
        ToolOutcome::Accepted(_) => return Err(changed()),
    };
    let result_bytes =
        i64::try_from(result.map_or(0, |value| value.get().len())).map_err(|_| changed())?;
    let total = run
        .usage
        .result_bytes
        .checked_add(result_bytes)
        .ok_or_else(changed)?;
    let (result, failure, total) = if !run.continuous() && total > run.limits.run_result_bytes {
        (
            None,
            Some(Failure::new("result-budget", "运行结果总量达到上限")),
            run.usage.result_bytes,
        )
    } else {
        (result, failure, total)
    };
    let status = if failure.is_some() {
        "failed"
    } else {
        "succeeded"
    };
    let error = failure.as_ref().map(encode).transpose()?;
    let evidence = failure
        .as_ref()
        .and_then(|failure| failure.evidence.as_ref())
        .map(encode)
        .transpose()?;
    let raw: String = db
        .query_row(
            "SELECT json_set(json_remove(
         CASE WHEN ?4 IS NOT NULL THEN json_set(?1,'$.result',json(?4))
              WHEN ?6 IS NOT NULL THEN json_set(?1,'$.error',json(?5),'$.evidence',json(?6))
              WHEN ?5 IS NOT NULL THEN json_set(?1,'$.error',json(?5)) ELSE ?1 END,
         '$.reservedResultBytes'),'$.status',?2,'$.endedAt',?3)",
            params![
                call,
                status,
                at,
                result.map(|value| value.get()),
                error,
                evidence
            ],
            |row| row.get(0),
        )
        .map_err(io::Error::other)?;
    let settled = db.execute("UPDATE resource_leases SET state='released',
        document=json_set(document,'$.state','released','$.endedAt',?2) WHERE id=?1 AND state='held'",
        params![operation.id, at]).map_err(io::Error::other)?;
    if settled != 1 {
        return Err(changed());
    }
    db.execute(
        "UPDATE operations SET state='completed',document=json_set(
        CASE WHEN ?3 IS NULL THEN document ELSE json_set(document,'$.error',json(?3)) END,
        '$.status','completed','$.endedAt',?2) WHERE id=?1",
        params![operation.id, at, error],
    )
    .map_err(io::Error::other)?;
    retirement::save_terminal_call(db, &operation.call_id, status, &raw)?;
    let sequence = append_event(
        db,
        run,
        "call/finished",
        at,
        &operation.call_id,
        step_index,
        json!({"operationId":operation.id,"status":status,"error":failure}),
    )?;
    let next = i64::try_from(operation.call_index)
        .ok()
        .and_then(|i| i.checked_add(1))
        .ok_or_else(changed)?;
    db.execute(
        "UPDATE runs SET document=json_set(document,'$.lastSeq',?2,'$.usage.resultBytes',?3,
        '$.resume',json_object('responseId',?4,'callIndex',?5)) WHERE id=?1",
        params![run.id, sequence, total, operation.model_request_id, next],
    )
    .map_err(io::Error::other)?;
    completed_call(db, operation)
}

fn running(db: &Connection, id: &str, settle: bool) -> io::Result<ModelRun> {
    let raw = history::run(db, id)?.ok_or_else(changed)?;
    let run: ModelRun = serde_json::from_str(raw.get())?;
    if run.id != id
        || run.status != "running"
        || run.session_id.is_empty()
        || !run.workflow_id.is_empty()
        || run.policy_frozen
        || !run.superseded_by_run_id.is_empty()
        || (!settle && !run.cancel_requested_at.is_empty())
        || !matches!(run.driver_version.as_str(), "v1" | "v2")
        || run.usage.calls < 0
        || run.usage.result_bytes < 0
        || run.limits.result_bytes <= 0
        || store::read_session(db, &run.session_id)?.is_none_or(|session| {
            session.active_run_id != id || !session.active_workflow_id.is_empty()
        })
    {
        return Err(changed());
    }
    Ok(run)
}

fn snapshot(db: &Connection, id: &str) -> io::Result<Box<RawValue>> {
    let raw: String = db
        .query_row(
            "SELECT document->'$.snapshot' FROM runs WHERE id=? AND state='running'",
            [id],
            |row| row.get(0),
        )
        .optional()
        .map_err(io::Error::other)?
        .ok_or_else(changed)?;
    Ok(RawValue::from_string(raw)?)
}

fn object(raw: &RawValue) -> io::Result<String> {
    let value = parse(raw.get().as_bytes()).map_err(io::Error::other)?;
    if !matches!(value, Json::Object(_)) {
        return Err(invalid("工具参数必须为 JSON 对象"));
    }
    Ok(value.encode())
}

fn budget(db: &Connection, run: &ModelRun) -> io::Result<i64> {
    check_call_budget(run)?;
    check_result_budget(db, run, run.limits.result_bytes)
}

pub(super) fn check_call_budget(run: &ModelRun) -> io::Result<()> {
    if !run.continuous()
        && !(run.resource_budget() && run.limits.max_steps == 0)
        && run.usage.calls >= run.limits.max_steps
    {
        return Err(reject(409, "call-budget", "工具调用次数已达到上限"));
    }
    if run.resource_budget() && run.usage.tokens >= run.limits.token_budget {
        return Err(reject(409, "token-budget", "本轮 token 额度已用完"));
    }
    Ok(())
}

pub(super) fn check_result_budget(db: &Connection, run: &ModelRun, bytes: i64) -> io::Result<i64> {
    if !run.resource_budget() {
        return Ok(0);
    }
    let reserved: i64 = db
        .query_row(
            "SELECT COALESCE(SUM(document->>'$.reservedResultBytes'),0) FROM calls WHERE run_id=?",
            [&run.id],
            |row| row.get(0),
        )
        .map_err(io::Error::other)?;
    if run
        .usage
        .result_bytes
        .saturating_add(reserved)
        .saturating_add(bytes)
        > run.limits.run_result_bytes
    {
        return Err(reject(
            409,
            "result-budget",
            "本轮剩余结果容量不足以接受下一次工具回执",
        ));
    }
    Ok(bytes)
}

pub(super) fn has_unsettled(db: &Connection, id: &str) -> io::Result<bool> {
    db.query_row("SELECT EXISTS(SELECT 1 FROM operations WHERE run_id=?1 AND state IN ('dispatched','unknown','waiting-task'))
        OR EXISTS(SELECT 1 FROM resource_leases WHERE run_id=?1 AND state IN ('held','unknown'))
        OR EXISTS(SELECT 1 FROM execution_barriers WHERE run_id=?1 AND state IN ('dispatched','unknown'))",
        [id], |row| row.get(0)).map_err(io::Error::other)
}

struct Conflict {
    run_id: String,
    operation_id: String,
    resource: String,
    unknown: bool,
}

#[derive(Deserialize)]
struct LeaseClaims {
    claims: Option<Vec<Claim>>,
}

#[derive(Deserialize)]
#[serde(default, rename_all = "camelCase")]
#[derive(Default)]
struct SnapshotPolicy {
    policy_version: String,
    permission_mode: String,
}

fn first_conflict(db: &Connection, operation: &Operation) -> io::Result<Option<Conflict>> {
    let mut stmt = db.prepare("SELECT run_id,operation_id,state,CAST(document AS TEXT) FROM resource_leases WHERE id<>?1 AND
        (state IN ('held','unknown') OR (state='waiting' AND sequence<(SELECT sequence FROM resource_leases WHERE id=?1)))
        ORDER BY state='unknown' DESC, sequence")
        .map_err(io::Error::other)?;
    let rows = stmt
        .query_map([&operation.id], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, String>(3)?,
            ))
        })
        .map_err(io::Error::other)?;
    for row in rows {
        let (run_id, operation_id, state, raw) = row.map_err(io::Error::other)?;
        let lease: LeaseClaims = serde_json::from_str(&raw)?;
        for claim in lease.claims.unwrap_or_default() {
            if operation
                .resource_claims
                .iter()
                .any(|requested| requested.conflicts(&claim))
            {
                return Ok(Some(Conflict {
                    run_id,
                    operation_id,
                    resource: format!("{}:{}", claim.kind, claim.authority),
                    unknown: state == "unknown",
                }));
            }
        }
    }
    Ok(None)
}

fn unknown_external(db: &Connection) -> io::Result<Option<Conflict>> {
    db.query_row("SELECT run_id,operation_id FROM (
        SELECT run_id,operation_id,0 AS group_order,rowid AS sequence FROM execution_barriers WHERE state='unknown'
        UNION ALL SELECT run_id,operation_id,1,sequence FROM resource_leases WHERE state='unknown')
        ORDER BY group_order,sequence LIMIT 1", [], |row| Ok(Conflict {
            run_id: row.get(0)?, operation_id: row.get(1)?, resource: "external:*".into(), unknown: true,
        })).optional().map_err(io::Error::other)
}

fn task_control(operation: &Operation) -> bool {
    matches!(operation.resource_claims.as_slice(), [claim] if claim.kind == "task-control")
}

fn wait_reason(conflict: Conflict, at: &str) -> Wait {
    Wait {
        resource: conflict.resource,
        run_id: conflict.run_id,
        operation_id: conflict.operation_id,
        since: at.into(),
        elapsed_seconds: 0,
        unknown: conflict.unknown,
        message: if conflict.unknown {
            "此前操作结果待核实，禁止自动重投"
        } else {
            "等待其他操作释放资源"
        }
        .into(),
    }
}

pub(super) fn save_operation(db: &Connection, operation: &Operation, raw: &str) -> io::Result<()> {
    let index = i64::try_from(operation.call_index).map_err(|_| changed())?;
    db.execute("INSERT INTO operations(id,run_id,model_request_id,call_index,state,document) VALUES(?,?,?,?,?,?)
        ON CONFLICT(id) DO UPDATE SET state=excluded.state,document=excluded.document",
        params![operation.id, operation.run_id, operation.model_request_id, index, operation.status, raw])
        .map_err(io::Error::other)?;
    Ok(())
}

fn completed_call(db: &Connection, operation: &Operation) -> io::Result<Box<RawValue>> {
    let raw = db
        .query_row(
            "SELECT CAST(document AS TEXT) FROM calls WHERE id=?1 AND run_id=?2
        AND state IN ('succeeded','failed') AND document->>'$.status'=state
        AND document->>'$.operationId'=?3",
            params![operation.call_id, operation.run_id, operation.id],
            |row| row.get::<_, String>(0),
        )
        .optional()
        .map_err(io::Error::other)?
        .ok_or_else(changed)?;
    Ok(RawValue::from_string(raw)?)
}

pub(super) fn append_event(
    db: &Connection,
    run: &ModelRun,
    kind: &str,
    at: &str,
    id: &str,
    index: i64,
    data: Value,
) -> io::Result<String> {
    let seq = run.next_sequence()?;
    let raw = encode(
        &json!({"runId":run.id,"seq":seq.to_string(),"type":kind,"at":at,"callId":id,"stepIndex":index,"data":data}),
    )?;
    db.execute(
        "INSERT INTO run_events(run_id,seq,document) VALUES(?,?,?)",
        params![run.id, seq, raw],
    )
    .map_err(io::Error::other)?;
    Ok(seq.to_string())
}

fn changed() -> io::Error {
    reject(409, "operation-changed", "操作与固定运行或模型回执不符")
}
