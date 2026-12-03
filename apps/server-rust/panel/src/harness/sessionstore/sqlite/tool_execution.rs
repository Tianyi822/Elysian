use super::{
    approvals, chat, chat_context, history, invalid, local_tool, model_requests, retirement,
    retirement_report, revocations, store,
    workflow_recovery::{operation as workflow, task_receipt::Receipt},
    workspace,
};
use crate::harness::{
    chat_context::catalog::{SEARCH_NAME, SearchArgs, Snapshot as SearchSnapshot},
    dispatch::{
        FrozenBuiltin, check_mcp_access, frozen_builtin, frozen_local_tool, frozen_mcp,
        frozen_script, frozen_skill, frozen_tool_search, frozen_workspace, runnable_chat_digest,
    },
    file_operations::{self, Arguments as FileArguments, FileRequest},
    reconciliation::database_reference,
    schema, skill_loading, skill_script,
    state::{
        batch::{BatchRejection, reject},
        batch_execution::Failure,
        chat::encode,
        chat_input,
        local_tool::LocalTool,
        model_request::ModelRun,
        random_id,
        tool_execution::{
            Attempt, Claim, DispatchKind, ExecutedTool, Operation, OperationAuthorization,
            ReadRetry, RuntimePreparation, ToolOutcome, ToolPreparation, ToolRequest, ToolStart,
            Wait,
        },
    },
    workspace::ApprovalPreview,
};
use elysian_go_compat::json::{Json, parse};
use rusqlite::{Connection, OptionalExtension, params};
use serde::Deserialize;
use serde_json::{Value, json, value::RawValue};
use std::{collections::HashSet, io};
use time::{Duration, OffsetDateTime, format_description::well_known::Rfc3339};

const TRUSTED_READ: &str = "trusted-read-only";

pub(super) fn start(
    db: &Connection,
    request: &ToolRequest,
    prepared: Option<&ToolPreparation>,
    at: &str,
) -> io::Result<ToolStart> {
    let run = running(db, &request.run_id, false)?;
    let snapshot = snapshot(db, &run.id)?;
    let workflow_run = !run.workflow_id.is_empty();
    let direct = workflow_run && run.driver == "operation";
    let (proposal, material, mixed_input, workflow_binding) = if direct {
        let direct = workflow::read(db, &run.id, "running")?.ok_or_else(changed)?;
        if !request.response_id.is_empty()
            || !request.call_id.is_empty()
            || request.index != 0
            || request.tool != direct.request.tool
            || object(&request.arguments)? != object(&direct.request.arguments)?
        {
            return Err(changed());
        }
        if let Some(identity) = website_request(&request.tool, &request.arguments)? {
            check_website_request(db, request, 0, &request.tool, &request.arguments, &identity)?;
        }
        (direct.request.arguments, false, false, direct.binding)
    } else {
        let binding = if workflow_run {
            workflow::model_binding(db, &run.id, "running", false)?.ok_or_else(changed)?
        } else {
            Default::default()
        };
        let (arguments, material, mixed_input) = committed_proposal(db, &run, &snapshot, request)?;
        (arguments, material, mixed_input, binding)
    };
    let arguments = object(&proposal)?;
    let index = i64::try_from(request.index).map_err(|_| changed())?;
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
    let mut workspace_revision = run.workspace_revision;
    if workflow_run {
        let (version, quarantined) = workspace::current(db, &run.task_id, false)?;
        if quarantined {
            return Err(reject(409, "context-quarantined", "历史工作区内容已隔离"));
        }
        workspace_revision = version.map_or(0, |version| version.revision);
    }
    let mut workspace_preview = None;
    let mut file_access = None;
    let script = frozen_script(&snapshot, &run.session_id, &request.tool);
    let prior: Option<(String, Operation)> = db.query_row(
        "SELECT state,CAST(document AS TEXT) FROM operations WHERE run_id=?1 AND model_request_id=?2 AND call_index=?3",
        params![run.id, request.response_id, index], |row| Ok((row.get(0)?, row.get::<_, String>(1)?)),
    ).optional().map_err(io::Error::other)?
        .map(|(status, raw)| serde_json::from_str(&raw).map(|operation| (status, operation)))
        .transpose()?;
    let operation_id = match &prior {
        Some((_, operation)) => operation.id.clone(),
        None => random_id()?,
    };
    let mut script_arguments = None;
    let mut rule_refs = Vec::new();
    let (capability, digest, claims, discovery, write_decision, kind, task) = if request.tool
        == SEARCH_NAME
    {
        if run.driver_version != "v2" {
            return Err(changed());
        }
        let document = frozen_tool_search(&snapshot, &run.session_id).map_err(|_| changed())?;
        let catalog: SearchSnapshot = serde_json::from_str(snapshot.get())?;
        let args = SearchArgs::parse(&proposal)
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
    } else if let Some((document, digest)) = frozen_skill(&snapshot, &run.session_id, &request.tool)
    {
        let tool = skill_loading::frozen(&snapshot, &document).ok_or_else(changed)?;
        schema::check(&tool.parameters, &proposal)
            .map_err(|_| reject(400, "invalid-arguments", "模型参数不符合固定工具描述符"))?;
        (
            document,
            digest,
            Vec::new(),
            None,
            None,
            DispatchKind::Skill,
            None,
        )
    } else if let Some(frozen) = &script {
        let args = frozen.tool.arguments(&proposal).map_err(|problem| {
            let std::borrow::Cow::Borrowed(message) = problem.message else {
                return changed();
            };
            reject(problem.status, problem.code, message)
        })?;
        let (current, quarantined) = workspace::current(db, &run.task_id, false)?;
        if quarantined {
            return Err(reject(
                409,
                "context-quarantined",
                "历史内容已隔离，不能用于模型或后续执行",
            ));
        }
        workspace_revision = current.as_ref().map_or(0, |version| version.revision);
        let decision = frozen.decision(&args)?.ok_or_else(changed)?;
        let (claims, refs) = frozen.claims(&args, &arguments, &run.task_id, &operation_id)?;
        rule_refs = refs;
        script_arguments = Some(args);
        (
            frozen.document.clone(),
            frozen.digest.clone(),
            claims,
            None,
            Some(decision),
            DispatchKind::Script,
            None,
        )
    } else if let Some(frozen) = frozen_workspace(&snapshot, &run.session_id, &request.tool) {
        let parsed = frozen.tool.arguments(&proposal).map_err(|error| {
            let error = crate::harness::workspace::Error::storage(error);
            reject(error.status, error.code, error.message)
        })?;
        let (current, quarantined) = workspace::current(db, &run.task_id, false)?;
        if quarantined {
            return Err(reject(
                409,
                "context-quarantined",
                "历史内容已隔离，不能用于模型或后续执行",
            ));
        }
        workspace_revision = current.as_ref().map_or(0, |version| version.revision);
        if frozen.decision == "human-approval" {
            workspace_preview = Some(ApprovalPreview {
                task_id: run.task_id.clone(),
                base: current,
                tool: frozen.tool,
                arguments: arguments.clone(),
            });
        }
        (
            frozen.document,
            frozen.digest,
            frozen.tool.claims(&run.task_id, &parsed),
            None,
            (!frozen.tool.read_only()).then_some(frozen.decision),
            DispatchKind::Workspace,
            None,
        )
    } else if let Some(frozen) = frozen_mcp(&snapshot, &run.session_id, &request.tool) {
        if frozen.tool.kind == crate::harness::mcp_tool::Kind::Prompt && !material {
            return Err(changed());
        }
        frozen
            .tool
            .check_arguments(&proposal)
            .map_err(|()| reject(400, "invalid-arguments", "模型参数不符合固定工具描述符"))?;
        let (claims, refs) = frozen.claims(&arguments, None)?;
        rule_refs = refs;
        let digest = frozen.digest().to_owned();
        (
            frozen.document,
            digest,
            claims,
            None,
            frozen.decision,
            DispatchKind::Mcp,
            None,
        )
    } else {
        let frozen =
            frozen_builtin(&snapshot, &run.session_id, &request.tool).map_err(|_| changed())?;
        let decision = frozen.write_decision();
        let file_decision = frozen.file_decision();
        if !frozen.can_dispatch() {
            return Err(reject(409, "tool-unavailable", "工具尚未接入此派发路径"));
        }
        schema::check(frozen.parameters(), &proposal)
            .map_err(|_| reject(400, "invalid-arguments", "模型参数不符合固定工具描述符"))?;
        if let Some(decision) = file_decision {
            let args: FileArguments = serde_json::from_str(&arguments)?;
            if !frozen.file_scope(&args) {
                return Err(reject(
                    403,
                    "resource-denied",
                    "文件目标不在本轮固定的目录授权范围内",
                ));
            }
            if frozen.file_on_demand() {
                file_access = Some((
                    FileRequest {
                        path: args.root,
                        writable: matches!(frozen.dispatch_kind(), DispatchKind::Write),
                    },
                    decision,
                ));
            }
        }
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
    let mcp_demand = kind == DispatchKind::Mcp && policy.authorization_mode == "on-demand";
    let demand = mcp_demand || script.as_ref().is_some_and(|script| script.on_demand());
    let legacy_access =
        (demand || file_access.is_some()) && policy.policy_version != "permission-modes/v2";
    let mut decision = if legacy_access {
        "human-approval"
    } else {
        file_access
            .as_ref()
            .map(|(_, decision)| *decision)
            .or(write_decision)
            .unwrap_or(TRUSTED_READ)
    };
    let claims_digest = crate::tools::digest(encode(&claims)?.as_bytes());
    let new_operation = prior.is_none();
    let mut operation = if let Some((status, prior)) = prior {
        if prior.model_call_id != request.call_id
            || prior.workflow != workflow_binding
            || workflow_run
                && (prior.source != if direct { "workflow" } else { "model" }
                    || (status != "completed" && prior.workspace_revision != workspace_revision))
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
        if !matches!(
            status.as_str(),
            "waiting-approval" | "waiting-resource" | "planned"
        ) || !prior.dispatch_id.is_empty()
        {
            return Err(reject(
                409,
                "outcome-unknown",
                "同一操作已经派发或结果未确认，禁止重复提交",
            ));
        }
        let claims_match = if kind == DispatchKind::Mcp {
            frozen_mcp(&snapshot, &run.session_id, &request.tool)
                .is_some_and(|tool| tool.matches_operation(&prior))
        } else {
            prior.claims_digest == claims_digest
                && prior.resource_claims == claims
                && prior.resource_rules == rule_refs
        };
        if demand && prior.runtime_reapproval() {
            decision = "human-approval";
        }
        if !claims_match
            || matches!(kind, DispatchKind::Workspace | DispatchKind::Script)
                && prior.workspace_revision != workspace_revision
            || (status == "planned" && (!demand || prior.execution.is_none()))
            || !prior.ended_at.is_empty()
            || prior.permission_mode != policy.permission_mode
            || prior.policy_version != policy.policy_version
            || prior.decision_source != decision
                && !(legacy_access && prior.decision_source == "session-authorization")
            || prior.task.is_some()
        {
            return Err(changed());
        }
        prior
    } else {
        if mcp_demand && prepared.is_none() {
            return Ok(ToolStart::PrepareMcp { capability });
        }
        if kind == DispatchKind::Mcp && !mcp_demand && prepared.is_none() {
            return Ok(ToolStart::PrepareFixedMcp(capability));
        }
        Operation {
            id: operation_id,
            run_id: run.id.clone(),
            task_id: run.task_id.clone(),
            model_request_id: request.response_id.clone(),
            call_index: request.index,
            model_call_id: request.call_id.clone(),
            arguments_json: arguments,
            snapshot_digest: digest,
            capability,
            workspace_revision,
            file_changes: Vec::new(),
            file_root: None,
            claims_digest,
            resource_claims: claims,
            resource_rules: rule_refs,
            policy: decision.into(),
            decision_source: decision.into(),
            source: if direct { "workflow" } else { "model" }.into(),
            workflow: workflow_binding,
            policy_version: policy.policy_version.clone(),
            permission_mode: policy.permission_mode.clone(),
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
            access: None,
            authorization: None,
            execution: None,
            preparation: None,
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
    if revocations::frozen_grant(db, &snapshot)? {
        return Err(reject(409, "capability-revoked", "执行授权已显式撤销"));
    }
    if kind == DispatchKind::Mcp && !mcp_demand {
        if new_operation {
            let Some(ToolPreparation::FixedMcp(prepared)) = prepared else {
                return Err(changed());
            };
            if prepared.capability.get() != operation.capability.get() {
                return Err(changed());
            }
            if let Some(spec) = &prepared.stdio {
                let frozen =
                    frozen_mcp(&snapshot, &run.session_id, &request.tool).ok_or_else(changed)?;
                let plan = frozen.fixed_plan(spec.clone()).ok_or_else(|| {
                    reject(409, "mcp-grant-denied", "MCP stdio 授权不在固定环境中")
                })?;
                let (claims, rules) =
                    frozen.fixed_claims(&operation.arguments_json, &operation.id, &plan)?;
                operation.claims_digest = crate::tools::digest(encode(&claims)?.as_bytes());
                operation.resource_claims = claims;
                operation.resource_rules = rules;
                operation.execution = Some(RawValue::from_string(encode(&plan)?)?);
            }
        }
        if revocations::execution(db, operation.execution.as_deref())? {
            return Err(reject(
                409,
                "capability-revoked",
                "MCP stdio 执行授权已撤销",
            ));
        }
    }
    if let Some((file, _)) = file_access {
        if operation.access.is_none() {
            let root = match prepared {
                None => return Ok(ToolStart::PrepareFile(file)),
                Some(ToolPreparation::File(root)) if root.matches(&file) => root.clone(),
                _ => return Err(changed()),
            };
            file_operations::freeze_access(&mut operation, root, legacy_access)?;
        }
        let access = operation
            .access
            .as_ref()
            .filter(|access| access.kind == "file")
            .ok_or_else(changed)?;
        if operation
            .file_root
            .as_ref()
            .is_none_or(|root| !root.matches(&file))
            || file_operations::access_digest(&operation, access).as_deref()
                != Ok(access.digest.as_str())
        {
            return Err(changed());
        }
        if operation.approval_id.is_empty() {
            let denied: bool = db.query_row(
                "SELECT EXISTS(SELECT 1 FROM approvals WHERE run_id=?1 AND state='denied'
                    AND document->>'$.access.scopeKey'=?2 AND document->>'$.accessDecision.decision'='denied')",
                params![run.id, access.scope_key],
                |row| row.get(0),
            ).map_err(io::Error::other)?;
            if denied {
                return denied_access(db, &run, operation, &request.tool, at);
            }
            if operation.authorization.is_none() {
                let remembered: Option<String> = if access.session_allowed {
                    db.query_row(
                        "SELECT id FROM session_authorizations
                         WHERE session_id=?1 AND scope_key=?2 AND state='active'
                           AND document->>'$.access.kind'='file'
                         ORDER BY rowid DESC LIMIT 1",
                        params![run.session_id, access.scope_key],
                        |row| row.get(0),
                    )
                    .optional()
                    .map_err(io::Error::other)?
                } else {
                    None
                };
                if let Some(id) = remembered {
                    decision = "session-authorization";
                    operation.decision_source = decision.into();
                    operation.policy = decision.into();
                    operation.authorization = Some(operation_authorization(
                        &operation, access, "session", id, at,
                    ));
                } else if decision != "human-approval" {
                    operation.authorization = Some(operation_authorization(
                        &operation,
                        access,
                        "once",
                        String::new(),
                        at,
                    ));
                }
            } else if legacy_access && operation.decision_source == "session-authorization" {
                decision = "session-authorization";
            }
        }
    }
    if new_operation && write_decision.is_some() && crate::tools::is_file_tool(&request.tool) {
        operation.file_changes = host_preview(db, &operation, &request.tool)?;
    }
    if let Some((frozen, args)) = script.as_ref().zip(script_arguments.as_ref()) {
        skill_script_ready(db, &run, &frozen.tool)?;
        let configured = !frozen.on_demand();
        if operation.execution.is_none() {
            match prepared {
                None => {
                    return Ok(ToolStart::PrepareScript {
                        capability: operation.capability,
                        arguments: proposal.clone(),
                        task: operation.task_id,
                        revision: operation.workspace_revision,
                        configured,
                    });
                }
                Some(ToolPreparation::Script(prepared))
                    if prepared.capability.get() == operation.capability.get()
                        && prepared.arguments == operation.arguments_json
                        && prepared.workspace_revision == operation.workspace_revision
                        && prepared.container.as_ref().is_none_or(|container| {
                            container.directories == args.directories()
                        }) =>
                {
                    if let Some(mut plan) = frozen.configured_plan(args)? {
                        if prepared.container.is_some() {
                            return Err(changed());
                        }
                        plan.script_digest.clone_from(&prepared.script_digest);
                        operation.execution = Some(RawValue::from_string(encode(&plan)?)?);
                    } else {
                        prepared.freeze(&mut operation, call_timeout(&run))?;
                    }
                }
                _ => return Err(changed()),
            }
        }
        if !frozen.authorized(&operation) {
            return Err(changed());
        }
        if revocations::execution(db, operation.execution.as_deref())? {
            return Err(reject(
                409,
                "capability-revoked",
                "执行配置或授权已显式撤销",
            ));
        }
    }
    if script.as_ref().is_some_and(|script| script.on_demand()) {
        let access = operation.access.as_ref().ok_or_else(changed)?;
        if operation.approval_id.is_empty() {
            let denied: bool = db.query_row(
                "SELECT EXISTS(SELECT 1 FROM approvals WHERE run_id=?1 AND state='denied'
                 AND document->>'$.access.scopeKey'=?2 AND document->>'$.accessDecision.decision'='denied')",
                params![run.id, access.scope_key],
                |row| row.get(0),
            ).map_err(io::Error::other)?;
            if denied {
                return denied_access(db, &run, operation, &request.tool, at);
            }
            if decision != "human-approval" {
                operation.authorization = Some(operation_authorization(
                    &operation,
                    access,
                    "once",
                    String::new(),
                    at,
                ));
            }
        }
    }
    if mcp_demand {
        if operation.access.is_none() {
            let Some(ToolPreparation::Mcp(prepared)) = prepared else {
                return Err(changed());
            };
            if prepared.capability.get() != operation.capability.get() {
                return Err(changed());
            }
            let frozen =
                frozen_mcp(&snapshot, &run.session_id, &request.tool).ok_or_else(changed)?;
            frozen.tool.freeze_access(
                &mut operation,
                prepared,
                legacy_access,
                call_timeout(&run),
            )?;
            if let Some(container) = &prepared.container {
                let (claims, refs) =
                    frozen.claims(&operation.arguments_json, Some((container, &operation.id)))?;
                operation.resource_claims = claims;
                operation.resource_rules = refs;
                operation.claims_digest =
                    crate::tools::digest(encode(&operation.resource_claims)?.as_bytes());
            }
        }
        if operation.approval_id.is_empty() {
            let access = operation.access.as_ref().ok_or_else(changed)?;
            let denied: bool = db
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM approvals
                 WHERE run_id=?1 AND state='denied' AND document->>'$.access.scopeKey'=?2
                   AND document->>'$.accessDecision.decision'='denied')",
                    params![run.id, access.scope_key],
                    |row| row.get(0),
                )
                .map_err(io::Error::other)?;
            if denied {
                return denied_access(db, &run, operation, &request.tool, at);
            }
            let remembered: Option<String> = if access.session_allowed {
                let container =
                    crate::harness::mcp_tool::ContainerAccess::from_operation(&operation)?;
                db.query_row(
                    "SELECT id FROM session_authorizations WHERE session_id=?1 AND scope_key=?2
                     AND state='active' AND document->>'$.access.kind'='mcp'
                     AND document->>'$.tool'=?3 AND document->>'$.status'='active'
                     AND COALESCE(document->>'$.revokedAt','')=''
                     AND (?4 IS NULL OR document->>'$.executionProfile.timeoutSeconds'>=?4)
                     AND (?5=0 OR document->>'$.access.runtime.requiresDownload'=1)
                     ORDER BY rowid LIMIT 1",
                    params![
                        run.session_id,
                        access.scope_key,
                        request.tool,
                        container
                            .as_ref()
                            .map(|container| container.environment.profile.timeout_seconds),
                        container.is_some_and(|container| container.environment.requires_download)
                    ],
                    |row| row.get(0),
                )
                .optional()
                .map_err(io::Error::other)?
            } else {
                None
            };
            if let Some(id) = remembered {
                decision = "session-authorization";
                operation.policy = decision.into();
                operation.decision_source = decision.into();
                operation.authorization = Some(operation_authorization(
                    &operation, access, "session", id, at,
                ));
            } else if decision != "human-approval" && !access.session_allowed {
                operation.authorization = Some(operation_authorization(
                    &operation,
                    access,
                    "once",
                    String::new(),
                    at,
                ));
            } else {
                decision = "human-approval";
                operation.decision_source = decision.into();
            }
        }
    }
    if !operation.approval_id.is_empty() && !approvals::check(db, &operation, at)? {
        return denied_access(db, &run, operation, &request.tool, at);
    }
    let writes =
        write_decision.is_some() || kind == DispatchKind::Mcp || operation.execution.is_some();
    if writes
        && !task_control(&operation)
        && let Some(conflict) = unknown_external(db)?
    {
        operation.status = "waiting-resource".into();
        operation.resource_wait = Some(wait_reason(conflict, at));
        interrupt_waiter(db, &run, &mut operation, at)?;
        return Ok(ToolStart::Interrupted);
    }
    if decision == "human-approval" {
        if operation.approval_id.is_empty() {
            if let Some(preview) = workspace_preview {
                match prepared {
                    None => return Ok(ToolStart::PrepareWorkspace(preview)),
                    Some(ToolPreparation::Workspace(result)) if result.preview == preview => {
                        operation.file_changes.clone_from(&result.changes);
                    }
                    _ => return Err(changed()),
                }
            }
            approvals::request(db, &run, &mut operation, at)?;
            return Ok(ToolStart::WaitingApproval);
        }
    } else if !operation.approval_id.is_empty() {
        return Err(changed());
    }
    if demand
        && operation.execution.is_some()
        && operation
            .preparation
            .as_ref()
            .is_none_or(|prep| prep.state != "ready")
    {
        if operation
            .preparation
            .as_ref()
            .is_some_and(|prep| prep.state == "pulling")
        {
            return Err(changed());
        }
        operation.status = "planned".into();
        let raw = encode(&operation)?;
        save_operation(db, &operation, &raw)?;
        return Ok(ToolStart::PrepareRuntime(RawValue::from_string(raw)?));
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
        workflow::sync(db, &run, "waiting-resource", at)?;
        return Ok(ToolStart::Waiting);
    }
    let reserved = budget(db, &run)?;
    workflow::reserve(db, &run)?;
    db.execute("UPDATE resource_leases SET state='held',document=json_set(document,'$.state','held') WHERE id=?1 AND state='waiting'",
        [&operation.id]).map_err(io::Error::other)?;
    operation.status = "dispatched".into();
    operation.resource_wait = None;
    operation.dispatch_id = random_id()?;
    operation.dispatched_at = at.into();
    if write_decision.is_some() {
        operation.task = task;
    }
    if !operation.approval_id.is_empty() {
        approvals::consume(db, &operation.approval_id)?;
    }
    let raw = encode(&operation)?;
    save_operation(db, &operation, &raw)?;
    if writes {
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
        model_call_id: request.call_id.clone(),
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
        let ExecutedTool::Completed(receipt) =
            settle(db, &run, &operation, &ToolOutcome::Result(result), at)?
        else {
            return Err(changed());
        };
        return Ok(ToolStart::Completed(receipt));
    }
    Ok(ToolStart::Dispatch {
        operation: RawValue::from_string(raw)?,
        kind,
    })
}

fn committed_proposal(
    db: &Connection,
    run: &ModelRun,
    snapshot: &RawValue,
    request: &ToolRequest,
) -> io::Result<(Box<RawValue>, bool, bool)> {
    let response = model_requests::read(db, &run.id, &request.response_id)?
        .filter(|record| record.status == "succeeded")
        .ok_or_else(changed)?;
    let material = response.purpose == "input-material";
    if material {
        chat::materials::verify(run, snapshot, &response)?;
    } else if response.purpose != "inference"
        || response.index < 0
        || response.index.checked_add(1) != Some(run.usage.model_requests)
    {
        return Err(changed());
    }
    if !material
        && run.snapshot.as_ref().is_some_and(|snapshot| {
            matches!(
                snapshot.tool_loading.as_str(),
                "on-demand/v1" | "on-demand/v2"
            )
        })
        && !response.tool_names.contains(&request.tool)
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
                check_website_request(
                    db,
                    request,
                    index,
                    &proposal.name,
                    &proposal.arguments,
                    &identity,
                )?;
            }
        }
    } else if let Some(identity) = website_request(&call.name, &call.arguments)? {
        check_website_request(
            db,
            request,
            request.index,
            &call.name,
            &call.arguments,
            &identity,
        )?;
    }
    let mixed_input = proposals.len() > 1 && proposals.iter().any(|c| c.name == chat_input::TOOL);
    Ok((call.arguments.clone(), material, mixed_input))
}

fn call_timeout(run: &ModelRun) -> u32 {
    let mut seconds = run.limits.call_timeout_seconds;
    if seconds <= 0 {
        seconds = 30;
    }
    if !run.continuous() && run.limits.run_timeout_seconds > 0 {
        seconds = seconds.min(
            run.limits
                .run_timeout_seconds
                .saturating_sub(run.active_milliseconds / 1000),
        );
    }
    seconds.clamp(1, 300) as u32
}

fn skill_script_ready(
    db: &Connection,
    run: &ModelRun,
    tool: &skill_script::Tool,
) -> io::Result<()> {
    if !tool.is_skill() {
        return Ok(());
    }
    if revocations::contains(db, "skill", &tool.reference.id, tool.reference.revision)? {
        return Err(reject(409, "capability-revoked", "技能修订已撤销"));
    }
    if !tool.loaded(&super::skill_loading::history(db, &run.id)?) {
        return Err(reject(
            400,
            "skill-not-loaded",
            "执行脚本前必须加载该修订的 SKILL.md",
        ));
    }
    Ok(())
}

fn operation_authorization(
    operation: &Operation,
    access: &crate::harness::state::tool_execution::Access,
    decision: &str,
    session_authorization_id: String,
    at: &str,
) -> OperationAuthorization {
    OperationAuthorization {
        id: operation.id.clone(),
        digest: access.digest.clone(),
        decision: decision.into(),
        session_authorization_id,
        created_at: at.into(),
    }
}

fn host_preview(
    db: &Connection,
    operation: &Operation,
    tool: &str,
) -> io::Result<Vec<crate::harness::state::tool_execution::FileChange>> {
    let args: FileArguments = serde_json::from_str(&operation.arguments_json)?;
    let mut known = None;
    if args.expected != "missing" {
        let mut query = db.prepare(
            "WITH receipts AS (
                 SELECT c.document FROM calls c JOIN operations o ON o.id=c.document->>'$.operationId'
                 WHERE c.run_id=?1 AND o.run_id=c.run_id AND c.state='succeeded'
                   AND c.document->>'$.tool'='file_read' AND o.document->>'$.capability.source'='builtin'
                 ORDER BY c.rowid DESC LIMIT 64
             )
             SELECT document->>'$.result.content' FROM receipts
             WHERE COALESCE(document->>'$.truncated',0)=0
               AND document->>'$.result.root'=?2 AND document->>'$.result.path'=?3
               AND document->>'$.result.version'=?4 AND json_type(document,'$.result.content')='text'",
        ).map_err(io::Error::other)?;
        let bodies = query
            .query_map(
                params![operation.run_id, args.root, args.path, args.expected],
                |row| row.get::<_, String>(0),
            )
            .map_err(io::Error::other)?;
        for body in bodies {
            let body = body.map_err(io::Error::other)?;
            if crate::tools::digest(body.as_bytes()) == args.expected {
                known = Some(body);
                break;
            }
        }
    }
    Ok(args.preview(tool, known.as_deref()))
}

fn denied_access(
    db: &Connection,
    run: &ModelRun,
    mut operation: Operation,
    tool: &str,
    at: &str,
) -> io::Result<ToolStart> {
    let result = json!({"denied":true});
    let bytes = i64::try_from(encode(&result)?.len()).map_err(io::Error::other)?;
    check_call_budget(run)?;
    check_result_budget(db, run, bytes)?;
    let failure = Failure::new(
        "access-denied",
        "用户拒绝此权限；请使用更小范围或其他办法，不得重复申请相同权限",
    )
    .not_dispatched();
    let call = encode(&json!({
        "id":operation.call_id,"runId":run.id,"operationId":operation.id,
        "modelRequestId":operation.model_request_id,"modelCallId":operation.model_call_id,
        "tool":tool,"argumentsJson":operation.arguments_json,"status":"failed",
        "startedAt":at,"endedAt":at,"stepIndex":run.usage.calls,
        "error":failure,"evidence":failure.evidence,"result":result
    }))?;
    operation.status = "completed".into();
    operation.ended_at = at.into();
    operation.error = Some(failure);
    save_operation(db, &operation, &encode(&operation)?)?;
    db.execute(
        "INSERT INTO calls(id,run_id,step_index,state,document) VALUES(?,?,?,'failed',?)",
        params![operation.call_id, run.id, run.usage.calls, call],
    )
    .map_err(io::Error::other)?;
    retirement::save_terminal_call(db, &operation.call_id, "failed", &call)?;
    let seq = append_event(
        db,
        run,
        "access/denied",
        at,
        &operation.call_id,
        run.usage.calls,
        json!({"operationId":operation.id}),
    )?;
    let next = i64::try_from(operation.call_index)
        .ok()
        .and_then(|index| index.checked_add(1))
        .ok_or_else(changed)?;
    let calls = run.usage.calls.checked_add(1).ok_or_else(changed)?;
    let total = run
        .usage
        .result_bytes
        .checked_add(bytes)
        .ok_or_else(changed)?;
    db.execute("UPDATE runs SET document=json_set(document,'$.lastSeq',?2,
        '$.usage.calls',?3,'$.usage.resultBytes',?4,'$.resume',json_object('responseId',?5,'callIndex',?6))
        WHERE id=?1", params![run.id, seq, calls, total, operation.model_request_id, next])
        .map_err(io::Error::other)?;
    completed_call(db, &operation).map(ToolStart::Completed)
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
    name: &str,
    arguments: &RawValue,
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
    if let Some((tool, original)) = previous {
        let original = RawValue::from_string(original)?;
        return if tool == name && object(&original)? == object(arguments)? {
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
        "SELECT CAST(o.document AS TEXT),r.session_id,r.document->'$.snapshot',r.workflow_id FROM resource_leases l
         JOIN operations o ON o.id=l.operation_id AND o.run_id=l.run_id
         JOIN runs r ON r.id=l.run_id JOIN sessions s ON s.id=r.session_id
         WHERE l.state='waiting' AND l.id=o.id AND o.state='waiting-resource' AND r.state='waiting-resource'
           AND ((r.workflow_id='' AND s.active_workflow_id='' AND s.active_run_id=r.id)
             OR (r.workflow_id<>'' AND s.active_workflow_id=r.workflow_id AND o.document->>'$.source' IN ('workflow','model')))
           AND COALESCE(r.document->>'$.cancelRequestedAt','')=''
           AND COALESCE(r.document->>'$.supersededByRunId','')=''
           AND COALESCE(r.document->>'$.policyFrozen',0)=0
           AND o.document->>'$.capability.source' IN ('builtin','mcp-tool','mcp-resource','mcp-prompt','workspace','script','bash','task_bash_command','task_bash_script')
           AND o.document->>'$.decisionSource' IN ('trusted-read-only','human-approval','full-authorized','assist-workspace','assist-isolated') ORDER BY l.sequence",
    ).map_err(io::Error::other)?;
    let documents = query
        .query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, Option<String>>(2)?,
                row.get::<_, String>(3)?,
            ))
        })
        .and_then(|rows| rows.collect::<rusqlite::Result<Vec<_>>>())
        .map_err(io::Error::other)?;
    let mut waiters = Vec::new();
    for (raw, session, snapshot, workflow_id) in documents {
        let Some(snapshot) = snapshot else { continue };
        let snapshot = RawValue::from_string(snapshot)?;
        let operation: Operation = serde_json::from_str(&raw)?;
        let capability: Value = serde_json::from_str(operation.capability.get())?;
        let Some(name) = capability["name"].as_str() else {
            continue;
        };
        if workflow_id.is_empty() {
            if runnable_chat_digest(&snapshot, &session).is_none() {
                continue;
            }
        } else if !match operation.source.as_str() {
            "workflow" => {
                workflow::read(db, &operation.run_id, "waiting-resource")?.is_some_and(|direct| {
                    direct.request.tool == name && direct.binding == operation.workflow
                })
            }
            "model" => workflow::model_binding(db, &operation.run_id, "waiting-resource", false)?
                .is_some_and(|binding| binding == operation.workflow),
            _ => false,
        } {
            continue;
        }
        if let Some(frozen) = frozen_workspace(&snapshot, &session, name) {
            if frozen.authorized(&operation) {
                waiters.push(operation);
            }
            continue;
        }
        if let Some(frozen) = frozen_script(&snapshot, &session, name) {
            if frozen.authorized(&operation) {
                waiters.push(operation);
            }
            continue;
        }
        if let Some(frozen) = frozen_mcp(&snapshot, &session, name) {
            if operation.snapshot_digest == frozen.digest()
                && object(&operation.capability)? == object(&frozen.document)?
                && operation.decision_source == frozen.decision.unwrap_or(TRUSTED_READ)
                && frozen.matches_operation(&operation)
            {
                waiters.push(operation);
            }
            continue;
        }
        if let Ok(frozen) = frozen_builtin(&snapshot, &session, name)
            && frozen.can_dispatch()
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
        let global = if (operation.decision_source == TRUSTED_READ && operation.execution.is_none())
            || task_control(&operation)
        {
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
        workflow::sync(db, &run, "queued", at)?;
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
    if !run.workflow_id.is_empty() {
        return workflow::mark_failed(db, run, seq, "interrupted", &failure, at);
    }
    let mut session = store::read_session(db, &run.session_id)?
        .filter(|session| session.active_run_id == run.id)
        .ok_or_else(changed)?;
    session.active_run_id.clear();
    session.last_activity_at = at.into();
    store::save_session(db, &session)?;
    retirement_report::save_terminal_result(db, &run.id)
}

pub(super) fn verify_runtime_preparation(
    db: &Connection,
    expected: &RawValue,
    at: &str,
) -> io::Result<()> {
    let (run, operation) = runtime_preparation(db, expected)?;
    let capability: Value = serde_json::from_str(operation.capability.get())?;
    let snapshot = snapshot(db, &run.id)?;
    let name = capability["name"].as_str().ok_or_else(changed)?;
    if let Some(frozen) =
        frozen_script(&snapshot, &run.session_id, name).filter(|script| script.on_demand())
    {
        skill_script_ready(db, &run, &frozen.tool)?;
        let (version, quarantined) = workspace::current(db, &run.task_id, false)?;
        if operation.task_id != run.task_id
            || quarantined
            || version.as_ref().map_or(0, |version| version.revision)
                != operation.workspace_revision
        {
            return Err(changed());
        }
        let approval = if operation.approval_id.is_empty() {
            None
        } else {
            if !approvals::check(db, &operation, at)? {
                return Err(changed());
            }
            Some(approvals::read(db, &operation.approval_id)?.1)
        };
        return if frozen.authorized(&operation) && frozen.approved(&operation, approval.as_ref()) {
            Ok(())
        } else {
            Err(changed())
        };
    }
    let frozen = frozen_mcp(&snapshot, &run.session_id, name).ok_or_else(changed)?;
    if !frozen.on_demand()
        || frozen.digest() != operation.snapshot_digest
        || object(&frozen.document)? != object(&operation.capability)?
        || !frozen.matches_operation(&operation)
        || revocations::contains(
            db,
            "mcp",
            &frozen.tool.reference.id,
            frozen.tool.reference.revision,
        )?
    {
        return Err(changed());
    }
    let approval = if operation.approval_id.is_empty() {
        if operation.decision_source == "human-approval" {
            return Err(changed());
        }
        None
    } else {
        if !approvals::check(db, &operation, at)? {
            return Err(changed());
        }
        Some(approvals::read(db, &operation.approval_id)?.1)
    };
    let authorization = operation.authorization.as_ref().ok_or_else(changed)?;
    let remembered: Option<String> = if authorization.session_authorization_id.is_empty() {
        None
    } else {
        db.query_row(
            "SELECT document FROM session_authorizations WHERE id=?1 AND session_id=?2 AND state='active'",
            params![authorization.session_authorization_id, run.session_id],
            |row| row.get(0),
        ).optional().map_err(io::Error::other)?
    };
    let remembered = remembered.map(RawValue::from_string).transpose()?;
    check_mcp_access(
        &run.session_id,
        remembered.as_deref(),
        &operation,
        &frozen,
        approval.as_ref(),
    )
    .map_err(|_| changed())
}

// Only progress may change while preparation holds the original invocation.
fn runtime_preparation(db: &Connection, expected: &RawValue) -> io::Result<(ModelRun, Operation)> {
    let requested: Operation = serde_json::from_str(expected.get())?;
    let raw: String = db.query_row(
        "SELECT o.document FROM operations o WHERE o.id=?1 AND o.run_id=?2 AND o.state='planned'
           AND json_remove(o.document,'$.preparation')=json_remove(?3,'$.preparation')
           AND NOT EXISTS(SELECT 1 FROM calls WHERE run_id=o.run_id AND document->>'$.operationId'=o.id)
           AND NOT EXISTS(SELECT 1 FROM execution_barriers WHERE operation_id=o.id)
           AND NOT EXISTS(SELECT 1 FROM resource_leases WHERE operation_id=o.id AND state IN ('held','unknown'))",
        params![requested.id, requested.run_id, expected.get()], |row| row.get(0),
    ).optional().map_err(io::Error::other)?.ok_or_else(changed)?;
    let operation: Operation = serde_json::from_str(&raw)?;
    if operation.status != "planned"
        || operation.execution.is_none()
        || !operation.dispatch_id.is_empty()
        || !operation.dispatched_at.is_empty()
        || !operation.ended_at.is_empty()
        || operation.authorization.is_none()
    {
        return Err(changed());
    }
    Ok((running(db, &operation.run_id, false)?, operation))
}

pub(super) fn report_runtime_preparation(
    db: &Connection,
    expected: &RawValue,
    progress: elysian_execution::engine::runtime::Progress,
    at: &str,
) -> io::Result<()> {
    verify_runtime_preparation(db, expected, at)?;
    let (run, mut operation) = runtime_preparation(db, expected)?;
    if !matches!(progress.state, "pulling" | "ready")
        || operation.preparation.as_ref().is_some_and(|current| {
            current.state == "ready" || (current.state == "unknown" && progress.state != "ready")
        })
    {
        return Err(changed());
    }
    if operation.preparation.as_ref().is_some_and(|current| {
        current.state == progress.state
            && current.current == progress.current
            && current.total == progress.total
    }) {
        return Ok(());
    }
    operation.preparation = Some(RuntimePreparation {
        state: progress.state.into(),
        current: progress.current,
        total: progress.total,
        error: String::new(),
    });
    save_operation(db, &operation, &encode(&operation)?)?;
    let seq = run.next_sequence()?;
    chat::recovery::event(
        db,
        &run.id,
        seq,
        &format!("runtime/{}", progress.state),
        at,
        Some(json!({"operationId":operation.id})),
    )?;
    let phase = if progress.state == "pulling" {
        "preparing-runtime"
    } else {
        "running"
    };
    db.execute(
        "UPDATE runs SET document=json_set(document,'$.lastSeq',?2,'$.phase',?3) WHERE id=?1",
        params![run.id, seq.to_string(), phase],
    )
    .map_err(io::Error::other)?;
    Ok(())
}

pub(super) fn runtime_preparation_failed(
    db: &Connection,
    expected: &RawValue,
    failure: elysian_execution::engine::runtime::Error,
    at: &str,
) -> io::Result<()> {
    use elysian_execution::engine::runtime::Error;
    let (run, operation) = runtime_preparation(db, expected)?;
    let unknown = failure == Error::PullUnknown
        || operation.preparation.as_ref().is_some_and(|p| {
            p.state == "unknown"
                || (p.state == "pulling" && matches!(failure, Error::Progress | Error::Cancelled))
        });
    renew_runtime(
        db,
        &run,
        operation,
        unknown,
        failure == Error::MissingImage,
        at,
    )
}

fn renew_runtime(
    db: &Connection,
    run: &ModelRun,
    mut operation: Operation,
    unknown: bool,
    needs_download: bool,
    at: &str,
) -> io::Result<()> {
    let (state, error, event) = if unknown {
        (
            "unknown",
            "运行环境准备结果未确认，请先核实镜像状态",
            "runtime/unknown",
        )
    } else {
        ("failed", "运行环境准备失败，请核对后重试", "runtime/failed")
    };
    let preparation = RuntimePreparation {
        state: state.into(),
        current: operation.preparation.as_ref().map_or(0, |p| p.current),
        total: operation.preparation.as_ref().map_or(0, |p| p.total),
        error: error.into(),
    };
    approvals::renew_runtime(
        db,
        run,
        &mut operation,
        preparation,
        needs_download,
        at,
        event,
    )
}

pub(super) fn recover_runtime_preparation(
    db: &Connection,
    run: &ModelRun,
    at: &str,
) -> io::Result<bool> {
    if !run.cancel_requested_at.is_empty()
        || run.policy_frozen
        || !run.superseded_by_run_id.is_empty()
    {
        return Ok(false);
    }
    let raw: Option<String> = db.query_row(
        "SELECT o.document FROM operations o JOIN runs r ON r.id=o.run_id
         WHERE o.run_id=?1 AND o.state='planned' AND r.state='running'
         AND COALESCE(r.document->>'$.endedAt','')=''
         AND o.document->>'$.preparation.state' IN ('pulling','unknown')
         AND o.document->>'$.access.kind' IN ('mcp','script')
         AND o.document->'$.execution' IS NOT NULL
         AND NOT EXISTS(SELECT 1 FROM calls WHERE run_id=o.run_id AND document->>'$.operationId'=o.id)
         AND NOT EXISTS(SELECT 1 FROM execution_barriers WHERE operation_id=o.id)
         ORDER BY o.rowid LIMIT 1", [&run.id], |row| row.get(0),
    ).optional().map_err(io::Error::other)?;
    let Some(raw) = raw else { return Ok(false) };
    let expected = RawValue::from_string(raw)?;
    let (_, operation) = runtime_preparation(db, &expected)?;
    renew_runtime(db, run, operation, true, false, at)?;
    Ok(true)
}

pub(super) fn record_read_failure(
    db: &Connection,
    expected: &RawValue,
    failure: &Failure,
    cancelled: bool,
    at: &str,
) -> io::Result<ReadRetry> {
    let mut operation: Operation = serde_json::from_str(expected.get())?;
    let run = running(db, &operation.run_id, true)?;
    let capability: Value = serde_json::from_str(operation.capability.get())?;
    let name = capability["name"].as_str().ok_or_else(changed)?;
    let catalog = snapshot(db, &run.id)?;
    let frozen = frozen_builtin(&catalog, &run.session_id, name).map_err(|_| changed())?;
    if !run.evidence_recovery() || !frozen.supports_read_retry() || operation.execution.is_some() {
        return Ok(ReadRetry::Disabled);
    }
    check_dispatched(db, &operation, expected)?;
    if !frozen.can_dispatch()
        || (frozen.file_decision().is_some() && !frozen.checks_file(&operation))
        || !operation_matches_claim(&frozen, &operation)?
    {
        return Err(changed());
    }
    let (step_index, _, attempts) = running_call(db, &operation)?;
    let number = attempts + 1;
    if !(1..=3).contains(&number) {
        return Err(changed());
    }
    let attempt = json!({"number":number,"error":failure});
    db.execute(
        "UPDATE calls SET document=json_insert(
            json_insert(document,'$.attempts',json_array()),'$.attempts[#]',json(?2)) WHERE id=?1",
        params![operation.call_id, encode(&attempt)?],
    )
    .map_err(io::Error::other)?;
    let sequence = append_event(
        db,
        &run,
        "recovery/tool-retry",
        at,
        &operation.call_id,
        step_index,
        json!({"attempt":number,"error":failure}),
    )?;
    let stop = if cancelled || !run.cancel_requested_at.is_empty() {
        Some(Failure::new("cancelled", "工具调用已取消"))
    } else if number == 3 {
        Some(failure.clone())
    } else if let Err(error) = check_call_budget(&run) {
        let Some(rejection) = error
            .get_ref()
            .and_then(|cause| cause.downcast_ref::<BatchRejection>())
        else {
            return Err(error);
        };
        Some(Failure::new(rejection.code, rejection.message))
    } else {
        None
    };
    if let Some(failure) = stop {
        db.execute(
            "UPDATE runs SET document=json_set(document,'$.lastSeq',?2) WHERE id=?1",
            params![run.id, sequence],
        )
        .map_err(io::Error::other)?;
        let run = running(db, &run.id, true)?;
        return settle(db, &run, &operation, &ToolOutcome::Failed(failure), at)
            .map(ReadRetry::Finished);
    }

    let deadline = OffsetDateTime::parse(at, &Rfc3339).map_err(io::Error::other)?
        + Duration::seconds(i64::from(call_timeout(&run)));
    let recovery = json!({"operationId":operation.id,"tool":name,"startedAt":at,
        "deadline":deadline.format(&Rfc3339).map_err(io::Error::other)?,"checks":number,
        "status":"correcting","message":"只读查询暂时失败，正在按原参数进行有界重试"});
    let calls = run.usage.calls.checked_add(1).ok_or_else(changed)?;
    db.execute(
        "UPDATE runs SET document=json_set(document,'$.lastSeq',?2,'$.usage.calls',?3,
            '$.recovery',json(?4)) WHERE id=?1",
        params![run.id, sequence, calls, encode(&recovery)?],
    )
    .map_err(io::Error::other)?;
    operation.dispatch_id = random_id()?;
    operation.dispatched_at = at.into();
    let raw = encode(&operation)?;
    save_operation(db, &operation, &raw)?;
    Ok(ReadRetry::Dispatch {
        operation: RawValue::from_string(raw)?,
        delay_seconds: if number == 1 { 1 } else { 3 },
    })
}

fn check_dispatched(db: &Connection, operation: &Operation, expected: &RawValue) -> io::Result<()> {
    let current: String = db
        .query_row(
            "SELECT CAST(document AS TEXT) FROM operations WHERE id=?1 AND run_id=?2 AND state='dispatched'",
            params![operation.id, operation.run_id],
            |row| row.get(0),
        )
        .optional()
        .map_err(io::Error::other)?
        .ok_or_else(changed)?;
    if current != expected.get() {
        return Err(changed());
    }
    Ok(())
}

pub(super) fn finish(
    db: &Connection,
    expected: &RawValue,
    outcome: &ToolOutcome,
    at: &str,
) -> io::Result<ExecutedTool> {
    let operation: Operation = serde_json::from_str(expected.get())?;
    let capability: Value = serde_json::from_str(operation.capability.get())?;
    let name = capability["name"].as_str().ok_or_else(changed)?;
    if history::run(db, &operation.run_id)?.is_none() {
        if let ToolOutcome::Accepted(receipt) = outcome
            && !matches!(
                name,
                "website_deployment_cancel" | "build_cancel" | crate::tools::docker::images::CANCEL
            )
        {
            let accepted = accepted_task(&operation, name, receipt)?;
            super::session_cleanup::enqueue(db, &accepted.task)?;
        }
        if matches!(
            outcome,
            ToolOutcome::Workspace { .. }
                | ToolOutcome::Script {
                    version: Some(_),
                    ..
                }
        ) {
            workspace::queue_orphan(db, &operation.task_id)?;
        }
        return Ok(ExecutedTool::WaitingTask);
    }
    let run = running(db, &operation.run_id, true)?;
    let catalog = snapshot(db, &run.id)?;
    check_dispatched(db, &operation, expected)?;
    if let Some((document, digest)) = frozen_skill(&catalog, &run.session_id, name) {
        if digest != operation.snapshot_digest
            || document.get() != operation.capability.get()
            || !operation.resource_claims.is_empty()
            || !matches!(outcome, ToolOutcome::Skill { .. } | ToolOutcome::Failed(_))
        {
            return Err(changed());
        }
        return settle(db, &run, &operation, outcome, at);
    }
    if let Some(frozen) = frozen_script(&catalog, &run.session_id, name) {
        if !frozen.authorized(&operation) || operation.task_id != run.task_id {
            return Err(changed());
        }
        let uncertain = match outcome {
            ToolOutcome::Script {
                version: Some(version),
                value: Some(_),
                uncertain: false,
                ..
            } if version.task_id == operation.task_id
                && version.base_revision == operation.workspace_revision =>
            {
                workspace::commit(db, version, false)?;
                false
            }
            ToolOutcome::Script {
                version: None,
                failure: Some(_),
                uncertain: true,
                ..
            } => true,
            ToolOutcome::Failed(failure)
                if failure.evidence.as_ref().is_some_and(|proof| {
                    proof.execution == "not-started" && proof.changes == "none"
                }) =>
            {
                false
            }
            _ => return Err(changed()),
        };
        settle_dispatch_barrier(
            db,
            &operation.id,
            if uncertain { "unknown" } else { "confirmed" },
        )?;
        return settle(db, &run, &operation, outcome, at);
    }
    if let Some(frozen) = frozen_workspace(&catalog, &run.session_id, name) {
        if !frozen.authorized(&operation) || operation.task_id != run.task_id {
            return Err(changed());
        }
        match outcome {
            ToolOutcome::Workspace { version, .. }
                if !frozen.tool.read_only()
                    && version.task_id == operation.task_id
                    && version.base_revision == operation.workspace_revision =>
            {
                workspace::commit(db, version, false)?;
            }
            ToolOutcome::Result(_) if frozen.tool.read_only() => {}
            ToolOutcome::Failed(failure)
                if failure.evidence.as_ref().is_some_and(|proof| {
                    proof.execution == "not-started" && proof.changes == "none"
                }) => {}
            _ => return Err(changed()),
        }
        if !frozen.tool.read_only() {
            settle_dispatch_barrier(db, &operation.id, "confirmed")?;
        }
        return settle(db, &run, &operation, outcome, at);
    }
    if let Some(frozen) = frozen_mcp(&catalog, &run.session_id, name) {
        let result_matches = match outcome {
            ToolOutcome::Result(_) => frozen.tool.kind == crate::harness::mcp_tool::Kind::Tool,
            ToolOutcome::McpMaterial(_) => frozen.tool.kind != crate::harness::mcp_tool::Kind::Tool,
            ToolOutcome::McpFailed { .. } => true,
            _ => false,
        };
        if frozen.digest() != operation.snapshot_digest
            || object(&frozen.document)? != object(&operation.capability)?
            || !frozen.matches_operation(&operation)
            || !result_matches
        {
            return Err(changed());
        }
        let status = if matches!(
            outcome,
            ToolOutcome::McpFailed {
                uncertain: true,
                ..
            }
        ) {
            "unknown"
        } else {
            "confirmed"
        };
        settle_dispatch_barrier(db, &operation.id, status)?;
        return settle(db, &run, &operation, outcome, at);
    }
    let frozen = frozen_builtin(&catalog, &run.session_id, name).map_err(|_| changed())?;
    let kind = frozen.dispatch_kind();
    if !frozen.can_dispatch()
        || (frozen.file_decision().is_some() && !frozen.checks_file(&operation))
        || !operation_matches_claim(&frozen, &operation)?
        || matches!(
            outcome,
            ToolOutcome::Skill { .. }
                | ToolOutcome::McpFailed { .. }
                | ToolOutcome::McpMaterial(_)
                | ToolOutcome::Workspace { .. }
                | ToolOutcome::Script { .. }
        )
    {
        return Err(changed());
    }
    if kind.writes() {
        if let ToolOutcome::Accepted(receipt) = outcome
            && kind == DispatchKind::Task
        {
            return accept(db, &run, &operation, name, receipt, at);
        }
        let confirmed = match outcome {
            ToolOutcome::Result(_) => kind == DispatchKind::Write,
            ToolOutcome::Failed(failure) => failure
                .evidence
                .as_ref()
                .is_some_and(|proof| proof.execution == "not-started" && proof.changes == "none"),
            ToolOutcome::Accepted(_)
            | ToolOutcome::Skill { .. }
            | ToolOutcome::McpMaterial(_)
            | ToolOutcome::Workspace { .. }
            | ToolOutcome::Script { .. }
            | ToolOutcome::McpFailed { .. } => false,
        };
        if !confirmed {
            return Err(changed());
        }
        settle_dispatch_barrier(db, &operation.id, "confirmed")?;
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
}

fn settle_dispatch_barrier(db: &Connection, operation: &str, status: &str) -> io::Result<()> {
    let updated = db
        .execute(
            "UPDATE execution_barriers SET state=?2,
        document=json_set(document,'$.status',?2) WHERE operation_id=?1 AND state='dispatched'",
            params![operation, status],
        )
        .map_err(io::Error::other)?;
    if updated != 1 {
        return Err(changed());
    }
    Ok(())
}

#[derive(Deserialize)]
struct Accepted {
    value: Box<RawValue>,
    task: crate::task_records::Reference,
}

fn accepted_task(operation: &Operation, name: &str, receipt: &RawValue) -> io::Result<Accepted> {
    let accepted: Accepted = serde_json::from_str(receipt.get()).map_err(|_| changed())?;
    let original = operation.task.as_ref().ok_or_else(changed)?;
    let identity: Value = serde_json::from_str(accepted.value.get())?;
    let expected = &accepted.task;
    let matches = match original.domain.as_str() {
        "website" => crate::websites::website_task_matches(original, expected),
        crate::container_apps::TOOL_DOMAIN => {
            crate::container_apps::build_matches(original, expected)
                && crate::tools::container_apps::task_intent(name, &operation.arguments_json)
                    .is_ok_and(|intent| intent == *original)
        }
        crate::docker::image_tasks::DOMAIN => {
            crate::docker::image_tasks::matches(original, expected)
                && crate::tools::docker::images::task_intent(name, &operation.arguments_json)
                    .is_ok_and(|intent| intent == *original)
        }
        crate::docker::container_operations::DOMAIN => {
            let capability: Value = serde_json::from_str(operation.capability.get())?;
            let version = capability["metadata"]["version"]
                .as_str()
                .unwrap_or_default();
            let digest = capability["catalogDigest"].as_str().unwrap_or_default();
            crate::tools::docker::lifecycle::frozen_async(name, version, digest)
                && original.id.is_empty()
                && crate::tools::docker::lifecycle::bind_task(
                    name,
                    version,
                    &operation.arguments_json,
                    original,
                )
                .as_ref()
                    == Some(expected)
        }
        _ => {
            let mut unbound = expected.clone();
            unbound.id.clear();
            original == &unbound
                && database_reference(&operation.arguments_json).as_ref() == Some(expected)
        }
    };
    let cancel = matches!(
        (original.domain.as_str(), name),
        (crate::container_apps::TOOL_DOMAIN, "build_cancel")
            | (
                crate::docker::image_tasks::DOMAIN,
                crate::tools::docker::images::CANCEL
            )
    );
    if !matches
        || identity["id"].as_str() != Some(expected.id.as_str())
        || (original.domain == crate::docker::container_operations::DOMAIN
            && (identity["target"].as_str() != Some(expected.target.as_str())
                || identity["digest"].as_str() != Some(expected.digest.as_str())))
        || if cancel {
            identity["cancelRequested"] != true
        } else {
            identity["requestId"].as_str() != Some(expected.request_id.as_str())
        }
    {
        return Err(changed());
    }
    Ok(accepted)
}

fn accept(
    db: &Connection,
    run: &ModelRun,
    operation: &Operation,
    name: &str,
    receipt: &RawValue,
    at: &str,
) -> io::Result<ExecutedTool> {
    let Accepted {
        task: expected,
        value,
    } = accepted_task(operation, name, receipt)?;
    db.execute(
        "UPDATE operations SET state='waiting-task',document=json_set(document,
        '$.status','waiting-task','$.task',json(?2),'$.pendingResult',json(?3)) WHERE id=?1",
        params![operation.id, encode(&expected)?, value.get()],
    )
    .map_err(io::Error::other)?;
    let step: i64 = db
        .query_row(
            "SELECT step_index FROM calls WHERE id=?1 AND run_id=?2 AND state='running'",
            params![operation.call_id, run.id],
            |row| row.get(0),
        )
        .map_err(io::Error::other)?;
    workflow::sync(db, run, "waiting-task", at)?;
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

fn running_call(db: &Connection, operation: &Operation) -> io::Result<(i64, String, i64)> {
    db.query_row(
        "SELECT step_index,CAST(document AS TEXT),COALESCE(json_array_length(document,'$.attempts'),0)
         FROM calls WHERE id=? AND run_id=? AND state='running' AND document->>'$.operationId'=?",
        params![operation.call_id, operation.run_id, operation.id],
        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
    )
    .optional()
    .map_err(io::Error::other)?
    .ok_or_else(changed)
}

fn settle(
    db: &Connection,
    run: &ModelRun,
    operation: &Operation,
    outcome: &ToolOutcome,
    at: &str,
) -> io::Result<ExecutedTool> {
    let (step_index, call, attempts) = running_call(db, operation)?;
    let uncertain = matches!(
        outcome,
        ToolOutcome::McpFailed {
            uncertain: true,
            ..
        } | ToolOutcome::Script {
            uncertain: true,
            ..
        }
    );
    let (result, failure) = match outcome {
        ToolOutcome::Result(value)
        | ToolOutcome::Skill { value, .. }
        | ToolOutcome::Workspace { value, .. }
        | ToolOutcome::McpMaterial(value)
            if value.get().len() > run.limits.result_bytes as usize =>
        {
            (
                None,
                Some(Failure::new("result-too-large", "操作结果超过单次容量限制")),
            )
        }
        ToolOutcome::Result(value)
        | ToolOutcome::Skill { value, .. }
        | ToolOutcome::Workspace { value, .. }
        | ToolOutcome::McpMaterial(value) => (Some(value), None),
        ToolOutcome::Failed(failure) => (None, Some(failure.clone())),
        ToolOutcome::McpFailed { value, failure, .. } => (
            value
                .as_ref()
                .filter(|value| value.get().len() <= run.limits.result_bytes as usize),
            Some(failure.clone()),
        ),
        ToolOutcome::Script { value, failure, .. } => {
            let bounded = value
                .as_ref()
                .filter(|value| value.get().len() <= run.limits.result_bytes as usize);
            let failure = failure.clone().or_else(|| {
                (value.is_some() && bounded.is_none())
                    .then(|| Failure::new("result-too-large", "操作结果超过单次容量限制"))
            });
            (bounded, failure)
        }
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
    let status = if uncertain {
        "interrupted"
    } else if failure.is_some() {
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
    let call = if attempts > 0 {
        let add_attempt = attempts < 3
            && failure
                .as_ref()
                .is_none_or(|failure| failure.code != "cancelled");
        let mut attempt = json!({"number":attempts + 1});
        if let Some(failure) = &failure {
            attempt["error"] = serde_json::to_value(failure)?;
        }
        let call = db.query_row(
            "SELECT CASE WHEN ?3 AND document->>'$.recovery.checks'=?4
                AND document->>'$.recovery.operationId'=?5 AND document->>'$.recovery.status'='correcting'
                THEN json_insert(?2,'$.attempts[#]',json(?6)) ELSE ?2 END FROM runs WHERE id=?1",
            params![run.id, call, add_attempt, attempts, operation.id, encode(&attempt)?],
            |row| row.get::<_, String>(0),
        ).map_err(io::Error::other)?;
        let (status, message) = if failure.is_none() {
            ("recovered", "只读查询重试成功，继续任务")
        } else {
            ("exhausted", "只读查询重试结束，已将具体原因交回模型")
        };
        db.execute(
            "UPDATE runs SET document=json_set(document,'$.recovery.status',?3,'$.recovery.message',?4)
             WHERE id=?1 AND document->>'$.recovery.operationId'=?2 AND document->>'$.recovery.status'='correcting'",
            params![run.id, operation.id, status, message],
        ).map_err(io::Error::other)?;
        call
    } else {
        call
    };
    let raw: String = db
        .query_row(
            "SELECT json_set(json_remove(
         CASE WHEN ?6 IS NOT NULL THEN json_set(
                CASE WHEN ?4 IS NULL THEN ?1 ELSE json_set(?1,'$.result',json(?4)) END,
                '$.error',json(?5),'$.evidence',json(?6))
              WHEN ?5 IS NOT NULL THEN json_set(
                CASE WHEN ?4 IS NULL THEN ?1 ELSE json_set(?1,'$.result',json(?4)) END,
                '$.error',json(?5))
              WHEN ?4 IS NOT NULL THEN json_set(?1,'$.result',json(?4)) ELSE ?1 END,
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
    let lease_state = if uncertain { "unknown" } else { "released" };
    let settled = db
        .execute(
            "UPDATE resource_leases SET state=?3,
        document=json_set(document,'$.state',?3,'$.endedAt',?2) WHERE id=?1 AND state='held'",
            params![operation.id, at, lease_state],
        )
        .map_err(io::Error::other)?;
    if settled != 1 {
        return Err(changed());
    }
    db.execute(
        "UPDATE operations SET state=?4,document=json_set(
        CASE WHEN ?3 IS NULL THEN document ELSE json_set(document,'$.error',json(?3)) END,
        '$.status',?4,'$.endedAt',?2) WHERE id=?1",
        params![
            operation.id,
            at,
            error,
            if uncertain { "unknown" } else { "completed" }
        ],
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
    if let Some(value) = result {
        let capability: Value = serde_json::from_str(operation.capability.get())?;
        let context = match outcome {
            ToolOutcome::Skill {
                context: Some((path, digest)),
                ..
            } => Some((skill_loading::SOURCE, path.as_str(), digest.clone())),
            ToolOutcome::McpMaterial(_) => {
                let tool = crate::harness::mcp_tool::Tool::frozen(&operation.capability)
                    .ok_or_else(changed)?;
                Some((
                    tool.kind.source(),
                    capability["originalName"].as_str().ok_or_else(changed)?,
                    crate::tools::digest(value.get().as_bytes()),
                ))
            }
            _ => None,
        };
        if let Some((source, path, digest)) = context {
            let id = random_id()?;
            db.execute(
            "INSERT INTO context_items(id,run_id,task_id,document) VALUES(?1,?2,?3,?4)",
            params![
                id,
                run.id,
                run.task_id,
                encode(&json!({
                    "id":id,"runId":run.id,"taskId":run.task_id,"source":source,
                    "ref":capability["ref"],"path":path,"digest":digest,"content":"","createdAt":at,
                    "eventSeq":sequence,"callId":operation.call_id,
                }))?
            ],
        )
            .map_err(io::Error::other)?;
        }
    }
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
    if !run.workflow_id.is_empty() {
        let saved = result.map_or("null", |value| value.get());
        super::workflow_recovery::settle_result_bytes(
            db,
            &run.workflow_id,
            run.limits.result_bytes,
            total - run.usage.result_bytes,
        )?;
        if operation.source == "workflow" || uncertain {
            let updated = running(db, &run.id, true)?;
            let capability: Value = serde_json::from_str(operation.capability.get())?;
            workflow::finish(
                db,
                &updated,
                Receipt {
                    call_id: &operation.call_id,
                    tool: capability["name"].as_str().ok_or_else(changed)?,
                    model_request: &operation.model_request_id,
                    step_index,
                    value: saved,
                    failure: failure.as_ref(),
                    unknown: uncertain,
                },
                at,
            )?;
        }
        if uncertain {
            return Ok(ExecutedTool::WaitingTask);
        }
        return completed_call(db, operation).map(ExecutedTool::Completed);
    }
    if uncertain {
        if run.cancel_requested_at.is_empty() {
            let updated = running(db, &run.id, true)?;
            chat::recovery::checkpoint(db, &updated, at)?;
        }
        return Ok(ExecutedTool::WaitingTask);
    }
    completed_call(db, operation).map(ExecutedTool::Completed)
}

fn running(db: &Connection, id: &str, settle: bool) -> io::Result<ModelRun> {
    let raw = history::run(db, id)?.ok_or_else(changed)?;
    let run: ModelRun = serde_json::from_str(raw.get())?;
    if run.id != id
        || run.status != "running"
        || run.session_id.is_empty()
        || run.policy_frozen
        || !run.superseded_by_run_id.is_empty()
        || (!settle && !run.cancel_requested_at.is_empty())
        || !matches!(run.driver_version.as_str(), "v1" | "v2")
        || run.usage.calls < 0
        || run.usage.result_bytes < 0
        || run.limits.result_bytes <= 0
        || (run.workflow_id.is_empty()
            && store::read_session(db, &run.session_id)?.is_none_or(|session| {
                session.active_run_id != id || !session.active_workflow_id.is_empty()
            }))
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
    authorization_mode: String,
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
