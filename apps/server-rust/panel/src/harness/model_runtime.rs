use super::{
    batch::pool::{DispatchGate, DispatchPermit},
    chat_context::{self, Next},
    dispatch::{DispatchAuthorizer, frozen_skill, frozen_workspace},
    model::{
        CompletionClient, Problem, Progress, Request, ResolvedProfile, Response, Store,
        correction_fingerprint, recovery_method,
    },
    schema,
    sessionstore::{
        CommitReceipt, ReadInterrupted, ReadView, ReplicaError, SessionStore, Transaction,
        UpdateError, WorkflowPromotion, WorkflowWork,
    },
    skill_loading, skill_script,
    state::{
        batch::{BatchLimits, BatchRejection},
        batch_execution::{ExecutionEvidence, Failure},
        chat::{MemoryCursor, WorkerExit},
        chat_input,
        chat_timeline::Draft,
        model_request::{
            BlockedMethod, ContextBreakdown, EvidenceRef, ModelCorrection, ModelFailure,
            ModelRequest, ModelRun, response_bytes,
        },
        number_cursor, random_id, stamp,
        tool_execution::{
            DispatchKind, ExecutedTool, FixedMcpAccess, McpAccess, Operation, ReadRetry,
            ToolOutcome, ToolPreparation, ToolRequest, ToolStart,
        },
    },
};
use crate::tools::{Catalogs, events::ToolError};
use elysian_agent_worker::protocol::{ModelResponse, ToolCall};
use serde_json::{json, value::RawValue};
use std::{
    collections::HashMap,
    fmt, io,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::time::{Instant, timeout_at};
use tokio_util::sync::CancellationToken;

mod script;

#[derive(Clone, Copy, Default)]
pub enum Purpose {
    #[default]
    Inference,
    Checkpoint,
    FinalMemory,
    WorkflowOutput,
    FailureSummary,
}

impl Purpose {
    fn name(self) -> &'static str {
        match self {
            Self::Inference => "inference",
            Self::Checkpoint => "checkpoint",
            Self::FinalMemory => "final-memory",
            Self::WorkflowOutput => "workflow-output",
            Self::FailureSummary => "failure-summary",
        }
    }
}

#[derive(Default)]
pub struct Invocation {
    pub purpose: Purpose,
    pub request: Request,
    pub estimated_tokens: i64,
    pub estimated_breakdown: Option<ContextBreakdown>,
    pub context_refs: Option<Vec<EvidenceRef>>,
    pub context_item_ids: Vec<String>,
    pub memory_revision: i64,
    pub tool_search_correction: bool,
    pub expected_sequence: Option<String>,
}

#[derive(Debug)]
pub enum Error {
    Model(Problem),
    WaitingModel(Problem),
    RecordedFailure(Failure),
    Storage(UpdateError),
    Replica(ReplicaError),
    Admission(BatchRejection),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Model(problem) | Self::WaitingModel(problem) => problem.fmt(f),
            Self::RecordedFailure(failure) => f.write_str(&failure.message),
            Self::Storage(problem) => problem.fmt(f),
            Self::Replica(problem) => problem.fmt(f),
            Self::Admission(problem) => problem.fmt(f),
        }
    }
}

impl std::error::Error for Error {}

pub struct CommittedModel {
    record: ModelRequest,
    checkpoint: Option<CheckpointSettlement>,
    correction: ModelCorrection,
    continuous: bool,
}

struct CheckpointSettlement {
    inference_sequence: String,
    updated: bool,
}

impl CommittedModel {
    fn failure(&self, problem: Problem) -> Error {
        if problem.retryable && self.continuous {
            Error::WaitingModel(problem)
        } else {
            Error::Model(problem)
        }
    }

    pub fn record(&self) -> &ModelRequest {
        &self.record
    }

    /// Housekeeping responses stay with Harness. Only inference reaches the Worker.
    pub fn worker_response(&self) -> Option<ModelResponse> {
        let response = self
            .record
            .response
            .as_ref()
            .filter(|_| self.record.purpose == "inference")?;
        Some(ModelResponse {
            id: self.record.id.clone(),
            start_index: 0,
            final_result: response.tool_calls.is_empty(),
            tool_calls: response
                .tool_calls
                .iter()
                .map(|call| ToolCall {
                    id: call.id.clone(),
                    name: call.name.clone(),
                    args: Some(call.arguments.clone()),
                })
                .collect(),
        })
    }
}

#[derive(Clone)]
pub struct ModelRuntime {
    store: Arc<dyn SessionStore>,
    profiles: Store,
    client: CompletionClient,
    admit: DispatchGate,
    dispatch: DispatchAuthorizer,
    drafts: Drafts,
    skills: Option<Arc<crate::skills::Store>>,
    mcp: Option<Arc<crate::mcp::Store>>,
    mcp_engine: Option<elysian_execution::engine::Engine>,
    execution_config: Option<Arc<crate::execution_config::Store>>,
}

#[derive(Clone, Default)]
pub(crate) struct Drafts(Arc<Mutex<HashMap<String, ActiveDraft>>>);

type ActiveDraft = (String, Arc<Mutex<Draft>>);

impl Drafts {
    pub(crate) fn snapshot(&self, run: &str) -> Option<(String, Draft)> {
        let (request, draft) = self.0.lock().expect("model drafts lock").get(run)?.clone();
        let snapshot = draft.lock().expect("model draft lock").clone();
        Some((request, snapshot))
    }

    fn track(&self, record: &ModelRequest) -> DraftGuard {
        let draft = Arc::new(Mutex::new(Draft::default()));
        if record.purpose == "inference" {
            self.0
                .lock()
                .expect("model drafts lock")
                .insert(record.run_id.clone(), (record.id.clone(), draft.clone()));
        }
        DraftGuard {
            drafts: self.clone(),
            run: record.run_id.clone(),
            draft,
        }
    }
}

struct DraftGuard {
    drafts: Drafts,
    run: String,
    draft: Arc<Mutex<Draft>>,
}

impl Drop for DraftGuard {
    fn drop(&mut self) {
        let mut drafts = self.drafts.0.lock().expect("model drafts lock");
        if drafts
            .get(&self.run)
            .is_some_and(|(_, draft)| Arc::ptr_eq(draft, &self.draft))
        {
            drafts.remove(&self.run);
        }
    }
}

struct Intent {
    record: ModelRequest,
    profile: ResolvedProfile,
    timeout: Duration,
    response_limit: i64,
    validate_tool_schema: bool,
    blocked_methods: Vec<BlockedMethod>,
}

impl ModelRuntime {
    /// The server owns the store's process lock and has yet to start Worker slots.
    pub(crate) fn recover_at_start(
        store: &dyn SessionStore,
        maintenance_fence: bool,
    ) -> Result<CommitReceipt, UpdateError> {
        store.update(&CancellationToken::new(), &mut |tx| {
            tx.recover_at_start(&stamp()?, maintenance_fence)
        })
    }

    pub fn new(
        store: Arc<dyn SessionStore>,
        profiles: Store,
        client: CompletionClient,
        admit: DispatchGate,
    ) -> Self {
        let dispatch = DispatchAuthorizer::new(store.clone(), admit.clone());
        Self {
            store,
            profiles,
            client,
            admit,
            dispatch,
            drafts: Drafts::default(),
            skills: None,
            mcp: None,
            mcp_engine: None,
            execution_config: None,
        }
    }

    pub(crate) fn with_extensions(
        mut self,
        skills: Option<Arc<crate::skills::Store>>,
        mcp: Option<Arc<crate::mcp::Store>>,
        mcp_engine: Option<elysian_execution::engine::Engine>,
        execution_config: Option<Arc<crate::execution_config::Store>>,
    ) -> Self {
        self.skills = skills;
        self.mcp = mcp;
        self.mcp_engine = mcp_engine;
        self.dispatch.set_execution_config(execution_config.clone());
        self.execution_config = execution_config;
        self
    }

    pub(crate) fn with_configured_file_roots(mut self) -> Self {
        self.dispatch.capture_configured_roots();
        self
    }

    pub fn dispatch_authorizer(&self) -> &DispatchAuthorizer {
        &self.dispatch
    }

    /// Builds the next provider request from the claimed Run, or resumes a durable response.
    pub async fn next_chat_model(
        &self,
        run: &str,
        mut progress: Progress<'_>,
        cancel: &CancellationToken,
    ) -> Result<ModelResponse, Error> {
        let retry_delays = [1, 3];
        let mut retries = 0;
        loop {
            match self.chat_model_invocation(run, cancel).await? {
                Next::Replay(response, watermark, sequence) => {
                    return self
                        .replay_chat_model(run, response, watermark, sequence, cancel)
                        .await;
                }
                Next::Failed(failure) => return Err(Error::RecordedFailure(failure)),
                Next::Infer(invocation) => {
                    let retry = (retries < retry_delays.len()).then_some(retries as i64 + 1);
                    let (model, problem) = self
                        .invoke_model(run, *invocation, progress.reborrow(), cancel, None, retry)
                        .await?;
                    match model.correction {
                        ModelCorrection::Protocol => continue,
                        ModelCorrection::RetryTransient => {
                            let retry_after = problem
                                .as_ref()
                                .map_or(0, |problem| problem.retry_after_seconds.min(30));
                            let delay = Duration::from_secs(retry_delays[retries] + retry_after);
                            tokio::select! {
                                biased;
                                () = cancel.cancelled() => return Err(Error::Model(cancelled())),
                                () = tokio::time::sleep(delay) => {}
                            }
                            retries += 1;
                            continue;
                        }
                        ModelCorrection::None => {}
                    }
                    if let Some(problem) = problem {
                        return Err(model.failure(problem));
                    }
                    return model
                        .worker_response()
                        .ok_or_else(|| Error::Model(unavailable("推理响应未确认")));
                }
                Next::Compact(_) | Next::Diagnose(..) => {
                    unreachable!("context preparation is handled before Worker inference")
                }
            }
        }
    }

    async fn chat_model_invocation(
        &self,
        run: &str,
        cancel: &CancellationToken,
    ) -> Result<Next, Error> {
        let mut proactive = true;
        let mut fallback = None;
        loop {
            if cancel.is_cancelled() {
                return Err(Error::Model(cancelled()));
            }
            if let Some(fault) = self.store.replica_error() {
                return Err(Error::Replica(fault));
            }
            let store = self.store.clone();
            let id = run.to_owned();
            let next = blocking(move || {
                let facts = store.inference_facts(&id).map_err(classify_not_committed)?;
                chat_context::next(facts, proactive).map_err(Error::Model)
            })
            .await;
            let checkpoint = match (next, fallback.take()) {
                (Ok(Next::Diagnose(sequence, diagnosis)), _) => {
                    let store = self.store.clone();
                    let id = run.to_owned();
                    let token = cancel.clone();
                    blocking(move || {
                        transaction(&*store, &token, |tx| {
                            current(tx, &id, true)?;
                            tx.save_tool_diagnosis(&id, &sequence, &stamp()?, diagnosis.as_ref())
                        })?;
                        Ok(())
                    })
                    .await?;
                    continue;
                }
                (Ok(Next::Compact(checkpoint)), None) => checkpoint,
                (Ok(Next::Compact(_)), Some(original)) => return Ok(Next::Infer(original)),
                (Err(Error::Model(problem)), Some(original))
                    if problem.code == "context-capacity" =>
                {
                    return Ok(Next::Infer(original));
                }
                (result, _) => return result,
            };
            let chat_context::Checkpoint {
                invocation,
                coverage,
                fallback: original,
            } = *checkpoint;
            let (settled, problem) = self
                .invoke_model(
                    run,
                    invocation,
                    Progress::default(),
                    cancel,
                    Some(coverage),
                    None,
                )
                .await?;
            if let Some(problem) = problem
                && (original.is_none()
                    || matches!(
                        problem.code,
                        "model-cancelled"
                            | "invalid-agent-operation"
                            | "context-changed"
                            | "storage-unavailable"
                            | "record-storage-unavailable"
                            | "maintenance-active"
                    ))
            {
                if matches!(
                    problem.code,
                    "storage-unavailable" | "record-storage-unavailable"
                ) {
                    return Err(Error::Replica(
                        self.store
                            .replica_error()
                            .unwrap_or(ReplicaError::WriteUnavailable),
                    ));
                }
                return Err(settled.failure(problem));
            }
            let CheckpointSettlement {
                inference_sequence,
                updated,
            } = settled.checkpoint.ok_or_else(|| {
                Error::Model(Problem::new(
                    409,
                    "context-changed",
                    "工作记忆整理期间运行事实已变化",
                ))
            })?;
            let original = original.map(|mut invocation| {
                invocation.expected_sequence = Some(inference_sequence);
                Box::new(invocation)
            });
            if !updated {
                return Ok(Next::Infer(original.ok_or_else(|| {
                    Error::Model(Problem::new(
                        400,
                        "memory-invalid",
                        "模型未提交有效的工作记忆函数结果",
                    ))
                })?));
            }
            // A committed checkpoint advances coverage. One proactive attempt per inference;
            // required checkpoints may continue advancing until the request fits.
            proactive = false;
            fallback = original;
        }
    }

    async fn replay_chat_model(
        &self,
        run: &str,
        response: ModelResponse,
        watermark: i64,
        sequence: String,
        cancel: &CancellationToken,
    ) -> Result<ModelResponse, Error> {
        self.store
            .await_replicated(watermark, cancel)
            .await
            .map_err(Error::Replica)?;
        let store = self.store.clone();
        let id = run.to_owned();
        blocking(move || {
            let run = current(&*store, &id, true).map_err(classify_not_committed)?;
            if run.last_seq != sequence {
                return Err(Error::Model(Problem::new(
                    409,
                    "context-changed",
                    "推理恢复前运行事实已变化",
                )));
            }
            Ok(())
        })
        .await?;
        if cancel.is_cancelled() {
            return Err(Error::Model(cancelled()));
        }
        Ok(response)
    }

    pub async fn promote_tool_waiters(&self, cancel: &CancellationToken) -> Result<usize, Error> {
        let permit = (self.admit)().await.map_err(Error::Admission)?;
        let store = self.store.clone();
        let token = cancel.clone();
        let (count, _) = blocking(move || {
            let _permit = permit;
            transaction(&*store, &token, |tx| {
                if store.write_faulted() {
                    return Err(domain(unavailable("任务存储不可用，资源恢复已暂停")));
                }
                tx.promote_tool_waiters(&stamp()?)
            })
        })
        .await?;
        Ok(count)
    }

    /// Handles a Worker tool frame using only the committed model request as authority.
    pub async fn execute_tool(
        &self,
        catalogs: &Catalogs,
        request: ToolRequest,
        cancel: &CancellationToken,
    ) -> Result<ExecutedTool, Error> {
        let mut prepared = None;
        let (start, receipt) = loop {
            let admission = (self.admit)().await.map_err(Error::Admission)?;
            if let Some(fault) = self.store.replica_error() {
                return Err(Error::Replica(fault));
            }
            let store = self.store.clone();
            let token = cancel.clone();
            let request = request.clone();
            let had_preparation = prepared.is_some();
            let (start, receipt) = blocking(move || {
                let result = transaction(&*store, &token, |tx| {
                    if store.write_faulted() {
                        return Err(domain(unavailable("任务存储不可用，工具派发已暂停")));
                    }
                    tx.start_tool(&request, prepared.as_ref(), &stamp()?)
                });
                drop(admission);
                result
            })
            .await?;
            match start {
                ToolStart::PrepareMcp { capability } => {
                    if had_preparation {
                        return Err(classify_not_committed(io::Error::other("MCP 工具快照无效")));
                    }
                    prepared = Some(ToolPreparation::Mcp(
                        self.prepare_mcp_access(capability, cancel).await?,
                    ));
                }
                ToolStart::PrepareFixedMcp(capability) => {
                    if had_preparation {
                        return Err(classify_not_committed(io::Error::other("MCP 工具快照无效")));
                    }
                    prepared = Some(self.prepare_fixed_mcp(capability).await?);
                }
                ToolStart::PrepareScript {
                    capability,
                    arguments,
                    task,
                    revision,
                    configured,
                } => {
                    if had_preparation {
                        return Err(classify_not_committed(io::Error::other("技能脚本快照无效")));
                    }
                    prepared = Some(ToolPreparation::Script(
                        self.prepare_script_access(
                            capability, arguments, task, revision, configured, cancel,
                        )
                        .await?,
                    ));
                }
                ToolStart::PrepareWorkspace(preview) => {
                    if had_preparation {
                        return Err(classify_not_committed(io::Error::other(
                            "工作区审批预览已变化",
                        )));
                    }
                    let store = self.store.clone();
                    let token = cancel.clone();
                    let result = blocking(move || {
                        preview
                            .prepare(store.workspace_files(), &token)
                            .map_err(super::workspace::Error::storage)
                            .map_err(|error| {
                                Error::Model(Problem::new(error.status, error.code, error.message))
                            })
                    })
                    .await?;
                    prepared = Some(ToolPreparation::Workspace(result));
                }
                ToolStart::PrepareFile(request) => {
                    if had_preparation {
                        return Err(classify_not_committed(io::Error::other(
                            "文件目录授权已变化",
                        )));
                    }
                    let config = self.execution_config.clone().ok_or_else(|| {
                        Error::Model(Problem::new(
                            503,
                            "files-unavailable",
                            "文件目录校验服务不可用",
                        ))
                    })?;
                    let identity = blocking(move || {
                        config
                            .validate_agent_directory(&request.path)
                            .map_err(|error| {
                                Error::Model(Problem::new(error.status, error.code, error.message))
                            })?;
                        let grant =
                            crate::files::RootGrant::inspect(request.path, request.writable)
                                .map_err(|message| {
                                    Error::Model(Problem::new(400, "invalid-access", message))
                                })?;
                        Ok(super::file_operations::FileIdentity::from_grant(&grant))
                    })
                    .await?;
                    prepared = Some(ToolPreparation::File(identity));
                }
                ToolStart::PrepareRuntime(operation) => {
                    if !self
                        .prepare_container_runtime(operation, receipt, cancel)
                        .await?
                    {
                        return Ok(ExecutedTool::WaitingApproval);
                    }
                    prepared = None;
                }
                _ => break (start, receipt),
            }
        };
        let (mut operation, kind) = match start {
            ToolStart::PrepareMcp { .. }
            | ToolStart::PrepareFixedMcp(_)
            | ToolStart::PrepareScript { .. }
            | ToolStart::PrepareWorkspace(_)
            | ToolStart::PrepareFile(_)
            | ToolStart::PrepareRuntime(_) => {
                unreachable!("tool preparation handled above")
            }
            ToolStart::Dispatch { operation, kind } => (operation, kind),
            ToolStart::Completed(saved) => {
                self.store
                    .await_replicated(receipt.watermark, cancel)
                    .await
                    .map_err(Error::Replica)?;
                return Ok(ExecutedTool::Completed(saved));
            }
            ToolStart::Waiting => {
                self.store
                    .await_replicated(receipt.watermark, cancel)
                    .await
                    .map_err(Error::Replica)?;
                return Ok(ExecutedTool::Waiting);
            }
            ToolStart::WaitingApproval => {
                self.store
                    .await_replicated(receipt.watermark, cancel)
                    .await
                    .map_err(Error::Replica)?;
                return Ok(ExecutedTool::WaitingApproval);
            }
            ToolStart::WaitingInput => {
                self.store
                    .await_replicated(receipt.watermark, cancel)
                    .await
                    .map_err(Error::Replica)?;
                return Ok(ExecutedTool::WaitingInput);
            }
            ToolStart::Interrupted => {
                self.store
                    .await_replicated(receipt.watermark, cancel)
                    .await
                    .map_err(Error::Replica)?;
                return Err(Error::Admission(BatchRejection {
                    status: 409,
                    code: "resource-outcome-unknown",
                    message: "此前操作结果待核实，本工具未派发，请核实后手动继续",
                }));
            }
        };
        let mut workspace_permit = None;
        let mut script_ticket = None;
        let outcome = if kind == DispatchKind::Skill {
            match self.call_skill(operation.clone(), receipt, cancel).await? {
                Ok(read) => ToolOutcome::Skill {
                    value: read.value,
                    context: read.context,
                },
                Err(failure) => ToolOutcome::Failed(failure),
            }
        } else if kind == DispatchKind::Script {
            let (outcome, ticket) = self.call_script(operation.clone(), receipt, cancel).await?;
            script_ticket = ticket;
            outcome
        } else if kind == DispatchKind::Workspace {
            let (outcome, permit) = self
                .call_workspace(operation.clone(), receipt, cancel)
                .await?;
            workspace_permit = Some(permit);
            outcome
        } else if kind == DispatchKind::Mcp {
            let record: Operation = serde_json::from_str(operation.get())
                .map_err(|error| classify_not_committed(error.into()))?;
            let tool = super::mcp_tool::Tool::frozen(&record.capability)
                .ok_or_else(|| classify_not_committed(io::Error::other("MCP 工具快照无效")))?;
            let material = tool.kind != super::mcp_tool::Kind::Tool;
            let writable = !tool.read_only || record.execution.is_some();
            match self
                .call_mcp(tool, operation.clone(), receipt, cancel)
                .await
            {
                Ok(result) => {
                    let value = RawValue::from_string(
                        super::state::chat::encode(&result.value)
                            .map_err(classify_not_committed)?,
                    )
                    .map_err(|error| classify_not_committed(error.into()))?;
                    if result.business_error {
                        let mut failure = Failure::new("mcp-tool-error", "MCP 工具返回业务错误");
                        failure.evidence = Some(Box::new(ExecutionEvidence {
                            execution: "finished".into(),
                            changes: if writable { "unknown" } else { "none" }.into(),
                            recovery: if writable { "verify" } else { "correct" }.into(),
                            stage: "mcp-response".into(),
                            suggestion: "工具错误响应不能证明没有变更；请只读核实外部服务实际状态"
                                .into(),
                        }));
                        ToolOutcome::McpFailed {
                            value: Some(value),
                            failure,
                            uncertain: writable,
                        }
                    } else if material {
                        ToolOutcome::McpMaterial(value)
                    } else {
                        ToolOutcome::Result(value)
                    }
                }
                Err(error) => ToolOutcome::McpFailed {
                    value: None,
                    uncertain: matches!(error, crate::mcp::CallError::StopUnconfirmed)
                        || writable && matches!(error, crate::mcp::CallError::Unknown),
                    failure: match error {
                        crate::mcp::CallError::Before(error) => {
                            Failure::new(error.code, error.message).not_dispatched()
                        }
                        crate::mcp::CallError::Rejected(error) => {
                            Failure::new(error.code, error.message)
                        }
                        crate::mcp::CallError::StopUnconfirmed => {
                            let mut failure =
                                Failure::new("mcp-close-unconfirmed", "MCP 容器停止结果未确认");
                            failure.evidence = Some(Box::new(ExecutionEvidence {
                                execution: "unknown".into(),
                                changes: "unknown".into(),
                                recovery: "verify".into(),
                                stage: "cleanup".into(),
                                suggestion: "核实执行容器和外部操作的实际状态".into(),
                            }));
                            failure
                        }
                        crate::mcp::CallError::Unknown => {
                            let mut failure = Failure::new("mcp-transport", "MCP 未返回完整结果");
                            if writable {
                                failure.evidence = Some(Box::new(ExecutionEvidence {
                                    execution: "unknown".into(),
                                    changes: "unknown".into(),
                                    recovery: "verify".into(),
                                    stage: "dispatch".into(),
                                    suggestion: "核实外部服务实际状态，禁止重复提交".into(),
                                }));
                            }
                            failure
                        }
                    },
                },
            }
        } else {
            let mut dispatch_receipt = receipt;
            let result = loop {
                let result = self
                    .call_tool(
                        catalogs,
                        operation.clone(),
                        dispatch_receipt,
                        cancel,
                        kind.writes(),
                    )
                    .await;
                let Err(ToolError::TemporaryRead { code, message }) = &result else {
                    break result;
                };
                if kind != DispatchKind::Read {
                    break result;
                }
                let (retry, receipt) = self
                    .record_read_failure(operation.clone(), Failure::new(code, message), cancel)
                    .await?;
                match retry {
                    ReadRetry::Disabled => break result,
                    ReadRetry::Finished(saved) => {
                        self.store
                            .await_replicated(receipt.watermark, cancel)
                            .await
                            .map_err(Error::Replica)?;
                        return Ok(saved);
                    }
                    ReadRetry::Dispatch {
                        operation: next,
                        delay_seconds,
                    } => {
                        operation = next;
                        dispatch_receipt = receipt;
                        tokio::select! {
                            biased;
                            _ = cancel.cancelled() => break Err("工具调用已取消".into()),
                            _ = tokio::time::sleep(Duration::from_secs(delay_seconds)) => {}
                        }
                    }
                }
            };
            match result {
                Ok(value) if kind == DispatchKind::Task => ToolOutcome::Accepted(value),
                Ok(value) => ToolOutcome::Result(value),
                Err(error)
                    if kind.writes()
                        && !matches!(
                            error,
                            ToolError::Business {
                                not_dispatched: true,
                                ..
                            }
                        ) =>
                {
                    let run = serde_json::from_str::<super::state::tool_execution::Operation>(
                        operation.get(),
                    )
                    .map_err(|error| classify_not_committed(error.into()))?;
                    self.settle_chat_worker(run.run_id, WorkerExit::Checkpoint)
                        .await?;
                    return Ok(ExecutedTool::WaitingTask);
                }
                Err(_) if cancel.is_cancelled() && !kind.writes() => {
                    ToolOutcome::Failed(Failure::new("cancelled", "工具调用已取消"))
                }
                Err(ToolError::Business {
                    code,
                    message,
                    not_dispatched,
                }) => {
                    let failure = Failure::new(code, &message);
                    ToolOutcome::Failed(if not_dispatched {
                        failure.not_dispatched()
                    } else {
                        failure
                    })
                }
                Err(ToolError::TemporaryRead { code, message }) => {
                    ToolOutcome::Failed(Failure::new(code, &message))
                }
                Err(ToolError::Internal(_)) => ToolOutcome::Failed(Failure::new(
                    "tool-failed",
                    "工具执行失败，请检查对应域状态",
                )),
            }
        };
        let store = self.store.clone();
        let (saved, receipt) = blocking(move || {
            let _permit = workspace_permit;
            let _ticket = script_ticket;
            transaction(&*store, &CancellationToken::new(), |tx| {
                if store.write_faulted() {
                    return Err(domain(unavailable("任务存储不可用，无法确认工具结果")));
                }
                tx.finish_tool(&operation, &outcome, &stamp()?)
            })
        })
        .await?;
        self.store
            .await_replicated(receipt.watermark, cancel)
            .await
            .map_err(Error::Replica)?;
        Ok(saved)
    }

    async fn prepare_fixed_mcp(&self, capability: Box<RawValue>) -> Result<ToolPreparation, Error> {
        let store = self.mcp.clone().ok_or_else(|| {
            Error::Model(Problem::new(
                503,
                "mcp-unavailable",
                "MCP 配置或连接组件不可用",
            ))
        })?;
        let facts = self.store.clone();
        let executor = self.mcp_engine.is_some();
        blocking(move || {
            let tool = super::mcp_tool::Tool::frozen(&capability)
                .ok_or_else(|| classify_not_committed(io::Error::other("MCP 工具快照无效")))?;
            let problem = |error: crate::mcp::Error| {
                Error::Model(Problem::new(error.status, error.code, error.message))
            };
            if facts
                .mcp_revoked(&tool.reference.id, tool.reference.revision)
                .map_err(classify_not_committed)?
            {
                return Err(Error::Model(Problem::new(
                    409,
                    "capability-revoked",
                    "MCP 服务修订已撤销",
                )));
            }
            store.exact_tool(&tool).map_err(problem)?;
            let server = store
                .get(&tool.reference.id, tool.revision())
                .map_err(problem)?;
            let spec = server.fixed_stdio();
            if server.transport == "stdio" && (!executor || spec.is_none()) {
                return Err(Error::Model(Problem::new(
                    409,
                    "execution-unavailable",
                    "stdio 执行器或固定授权不可用",
                )));
            }
            Ok(ToolPreparation::FixedMcp(FixedMcpAccess {
                capability,
                stdio: spec,
            }))
        })
        .await
    }

    async fn prepare_mcp_access(
        &self,
        capability: Box<RawValue>,
        cancel: &CancellationToken,
    ) -> Result<McpAccess, Error> {
        let store = self.mcp.clone().ok_or_else(|| {
            Error::Model(Problem::new(
                503,
                "mcp-unavailable",
                "MCP 配置或连接组件不可用",
            ))
        })?;
        let facts = self.store.clone();
        let config = self.execution_config.clone();
        let (capability, server, command) = blocking(move || {
            let tool = super::mcp_tool::Tool::frozen(&capability)
                .ok_or_else(|| classify_not_committed(io::Error::other("MCP 工具快照无效")))?;
            let problem = |error: crate::mcp::Error| {
                Error::Model(Problem::new(error.status, error.code, error.message))
            };
            let server = store
                .get(&tool.reference.id, tool.revision())
                .map_err(problem)?;
            if facts
                .mcp_revoked(&tool.reference.id, tool.reference.revision)
                .map_err(classify_not_committed)?
            {
                return Err(Error::Model(Problem::new(
                    409,
                    "capability-revoked",
                    "MCP 服务修订已撤销",
                )));
            }
            store.exact_tool(&tool).map_err(problem)?;
            let command = if server.transport == "stdio" {
                Some(
                    store
                        .probe_command(&tool.reference.id, tool.revision(), config.as_deref())
                        .map_err(problem)?,
                )
            } else {
                None
            };
            Ok((capability, server, command))
        })
        .await?;
        let container = if let Some(command) = command {
            let engine = self.mcp_engine.as_ref().ok_or_else(|| {
                Error::Model(Problem::new(
                    503,
                    "execution-unavailable",
                    "MCP 容器运行时授权不可用",
                ))
            })?;
            let environment = tokio::select! {
                biased;
                () = cancel.cancelled() => return Err(Error::Model(cancelled())),
                result = tokio::time::timeout(Duration::from_secs(30), async {
                    engine.validate_directories(&command.directories).await.map_err(|_| {
                        Error::Model(Problem::new(400, "execution_invalid_directory", "授权目录无效"))
                    })?;
                    engine.resolve_mcp_runtime(&command.image).await.map_err(|_| {
                        Error::Model(Problem::new(409, "execution-runtime-image", "无法核实 MCP 镜像摘要和架构"))
                    })
                }) => result.map_err(|_| Error::Model(Problem::new(
                    503, "execution-unavailable", "核实 MCP 容器运行环境超时",
                )))??,
            };
            let mut access = super::mcp_tool::ContainerAccess {
                environment,
                directories: command.directories,
                network: command.network,
            };
            access.environment.profile.command = command.command;
            Some(access)
        } else {
            None
        };
        Ok(McpAccess {
            capability,
            server_name: server.name,
            container,
        })
    }

    async fn prepare_container_runtime(
        &self,
        operation: Box<RawValue>,
        receipt: CommitReceipt,
        cancel: &CancellationToken,
    ) -> Result<bool, Error> {
        use crate::mcp::Error as McpError;
        let unavailable = McpError::new(503, "execution-unavailable", "无法核实容器镜像准备权限");
        let problem = || {
            Error::Model(Problem::new(
                unavailable.status,
                unavailable.code,
                unavailable.message,
            ))
        };
        let record: Operation = serde_json::from_str(operation.get())
            .map_err(|error| classify_not_committed(error.into()))?;
        let script_tool = skill_script::Tool::frozen(&record.capability);
        let (container, script, mcp) = if let Some(tool) = script_tool {
            let arguments = RawValue::from_string(record.arguments_json.clone())
                .map_err(|error| classify_not_committed(error.into()))?;
            let arguments = tool.arguments(&arguments).map_err(Error::Model)?;
            let (container, digest) =
                skill_script::plan(&record, &arguments).map_err(classify_not_committed)?;
            (
                container,
                Some(Arc::new((tool, arguments.path, digest))),
                None,
            )
        } else {
            let container = super::mcp_tool::ContainerAccess::from_operation(&record)
                .map_err(classify_not_committed)?
                .ok_or_else(problem)?;
            let tool = super::mcp_tool::Tool::frozen(&record.capability).ok_or_else(problem)?;
            (
                container,
                None,
                Some((tool.reference.id.clone(), tool.revision())),
            )
        };
        let engine = self.mcp_engine.as_ref().ok_or_else(problem)?;
        let (task, workspace_revision) = (record.task_id.clone(), record.workspace_revision);
        self.store
            .await_replicated(receipt.watermark, cancel)
            .await
            .map_err(Error::Replica)?;
        let _permission = (self.admit)().await.map_err(Error::Admission)?;
        let verify_only = record.preparation.is_some_and(|p| p.state == "unknown");
        let result = crate::mcp::prepare_container(
            engine,
            &container.environment,
            verify_only,
            cancel,
            &|| {
                let (facts, operation, cancel) =
                    (self.store.clone(), operation.clone(), cancel.clone());
                let (servers, skills, config, container) = (
                    self.mcp.clone(),
                    self.skills.clone(),
                    self.execution_config.clone(),
                    container.clone(),
                );
                let (script, mcp) = (script.clone(), mcp.clone());
                let task = task.clone();
                async move {
                    tokio::task::spawn_blocking(move || {
                        if cancel.is_cancelled()
                            || facts.write_faulted()
                            || facts.replica_error().is_some()
                        {
                            return Err(unavailable);
                        }
                        facts
                            .verify_runtime_preparation(
                                &operation,
                                &stamp().map_err(|_| unavailable)?,
                            )
                            .map_err(|_| unavailable)?;
                        if let Some((id, revision)) = mcp {
                            let command = servers.ok_or(unavailable)?.probe_command(
                                &id,
                                revision,
                                config.as_deref(),
                            )?;
                            if !container.matches_command(&command) {
                                return Err(unavailable);
                            }
                        } else if let Some(script) = script {
                            let (tool, path, digest) = &*script;
                            if tool.is_skill() {
                                let packages = skills.ok_or(unavailable)?;
                                if tool.package(&packages, path).map_err(|_| unavailable)?.1
                                    != *digest
                                {
                                    return Err(unavailable);
                                }
                            } else if !path.is_empty() {
                                let base =
                                    script::current_workspace(&*facts, &task, workspace_revision)
                                        .map_err(|_| unavailable)?;
                                if script::workspace_script_digest(
                                    &*facts,
                                    &task,
                                    base.as_ref(),
                                    path,
                                    &cancel,
                                )
                                .map_err(|_| unavailable)?
                                    != *digest
                                {
                                    return Err(unavailable);
                                }
                            }
                            for directory in &container.directories {
                                config
                                    .as_ref()
                                    .ok_or(unavailable)?
                                    .validate_agent_directory(&directory.path)
                                    .map_err(|_| unavailable)?;
                            }
                        }
                        Ok(())
                    })
                    .await
                    .map_err(|_| unavailable)?
                }
            },
            &|progress| {
                let (facts, operation, cancel) =
                    (self.store.clone(), operation.clone(), cancel.clone());
                async move {
                    let write_store = facts.clone();
                    let write_cancel = cancel.clone();
                    let (_, receipt) = blocking(move || {
                        transaction(&*write_store, &write_cancel, |tx| {
                            tx.report_runtime_preparation(&operation, progress, &stamp()?)
                        })
                    })
                    .await
                    .map_err(|_| unavailable)?;
                    facts
                        .await_replicated(receipt.watermark, &cancel)
                        .await
                        .map_err(|_| unavailable)
                }
            },
        )
        .await;
        match result {
            Ok(()) => return Ok(true),
            Err(_) if cancel.is_cancelled() => return Err(Error::Model(cancelled())),
            Err(failure) => {
                let store = self.store.clone();
                let token = cancel.clone();
                let (_, receipt) = blocking(move || {
                    if store.write_faulted() {
                        return Err(Error::Replica(ReplicaError::WriteUnavailable));
                    }
                    transaction(&*store, &token, |tx| {
                        tx.runtime_preparation_failed(&operation, failure, &stamp()?)
                    })
                })
                .await?;
                self.store
                    .await_replicated(receipt.watermark, cancel)
                    .await
                    .map_err(Error::Replica)?;
            }
        }
        Ok(false)
    }

    async fn call_workspace(
        &self,
        raw: Box<RawValue>,
        receipt: CommitReceipt,
        cancel: &CancellationToken,
    ) -> Result<(ToolOutcome, DispatchPermit), Error> {
        self.store
            .await_replicated(receipt.watermark, cancel)
            .await
            .map_err(Error::Replica)?;
        let permit = (self.admit)().await.map_err(Error::Admission)?;
        let store = self.store.clone();
        let dispatch = self.dispatch.clone();
        let cancel = cancel.clone();
        blocking(move || {
            let invoke = || -> io::Result<ToolOutcome> {
                use elysian_go_compat::json::parse;
                let denied = || io::Error::other("工作区调用授权已变化");
                let operation: Operation = serde_json::from_str(raw.get())?;
                let name: serde_json::Value = serde_json::from_str(operation.capability.get())?;
                let Some(facts) = store.dispatch_records(&operation.id)? else {
                    return Ok(ToolOutcome::Failed(
                        Failure::new(
                            "tool-not-dispatched",
                            "派发前无法确认工作区调用授权，操作未提交",
                        )
                        .not_dispatched(),
                    ));
                };
                dispatch
                    .verify_configured_grants(&facts.snapshot)
                    .map_err(io::Error::other)?;
                let frozen = frozen_workspace(
                    &facts.snapshot,
                    &facts.session,
                    name["name"].as_str().ok_or_else(denied)?,
                )
                .ok_or_else(denied)?;
                if facts.intent_watermark > receipt.watermark
                    || facts.operation.get() != raw.get()
                    || !frozen.authorized(&operation)
                    || parse(facts.model_arguments.get().as_bytes())
                        .map_err(io::Error::other)?
                        .encode()
                        != operation.arguments_json
                {
                    return Err(denied());
                }
                if frozen.decision == "human-approval" {
                    let approval: super::state::tool_execution::Approval =
                        serde_json::from_str(facts.approval.as_deref().ok_or_else(denied)?.get())?;
                    if operation.policy != "approval-required"
                        || approval.status != "consumed"
                        || approval.decision != "approved"
                        || !approval.binds(&raw)
                    {
                        return Err(denied());
                    }
                } else if operation.policy != frozen.decision || !operation.approval_id.is_empty() {
                    return Err(denied());
                }
                let run = current(&*store, &operation.run_id, false)?;
                if run.task_id != operation.task_id {
                    return Err(denied());
                }
                let (current, quarantined) = store.workspace_current(&operation.task_id, false)?;
                if quarantined
                    || current.as_ref().map_or(0, |base| base.revision)
                        != operation.workspace_revision
                {
                    let failure = if quarantined {
                        Failure::new(
                            "context-quarantined",
                            "历史内容已隔离，不能用于模型或后续执行",
                        )
                    } else {
                        Failure::new(
                            "workspace-revision-conflict",
                            "任务工作区已变化，请重新读取后重试",
                        )
                    };
                    return Ok(ToolOutcome::Failed(failure.not_dispatched()));
                }
                if cancel.is_cancelled() {
                    return Ok(ToolOutcome::Failed(
                        Failure::new("cancelled", "工具调用已取消").not_dispatched(),
                    ));
                }
                let arguments = frozen
                    .tool
                    .arguments(&RawValue::from_string(operation.arguments_json.clone())?)?;
                Ok(frozen.tool.call(
                    store.workspace_files(),
                    &operation,
                    current.as_ref(),
                    &arguments,
                    &cancel,
                ))
            };
            invoke()
                .map(|outcome| (outcome, permit))
                .map_err(classify_not_committed)
        })
        .await
    }

    async fn call_skill(
        &self,
        raw: Box<RawValue>,
        receipt: CommitReceipt,
        cancel: &CancellationToken,
    ) -> Result<Result<skill_loading::Read, Failure>, Error> {
        self.store
            .await_replicated(receipt.watermark, cancel)
            .await
            .map_err(Error::Replica)?;
        let permit = (self.admit)().await.map_err(Error::Admission)?;
        let store = self.store.clone();
        let packages = self.skills.clone();
        let dispatch = self.dispatch.clone();
        let cancel = cancel.clone();
        blocking(move || {
            let _permit = permit;
            let result = (|| {
                let operation: Operation =
                    serde_json::from_str(raw.get()).map_err(io::Error::other)?;
                let facts = store
                    .dispatch_records(&operation.id)?
                    .ok_or_else(|| io::Error::other("技能调用已变化"))?;
                dispatch
                    .verify_configured_grants(&facts.snapshot)
                    .map_err(io::Error::other)?;
                let name = serde_json::from_str::<serde_json::Value>(operation.capability.get())?;
                let (document, digest) = frozen_skill(
                    &facts.snapshot,
                    &facts.session,
                    name["name"].as_str().unwrap_or(""),
                )
                .ok_or_else(|| io::Error::other("技能调用已变化"))?;
                if facts.intent_watermark > receipt.watermark
                    || facts.operation.get() != raw.get()
                    || document.get() != operation.capability.get()
                    || digest != operation.snapshot_digest
                {
                    return Err(io::Error::other("技能调用已变化"));
                }
                let tool = skill_loading::frozen(&facts.snapshot, &document)
                    .ok_or_else(|| io::Error::other("技能调用已变化"))?;
                let Some(packages) = &packages else {
                    return Ok(Err(Failure::new("skill-unavailable", "技能存储未就绪")));
                };
                let run = current(&*store, &operation.run_id, true)?;
                let history = store.skill_loads(&run.id)?;
                if store.skill_revoked(&tool.reference.id, tool.reference.revision)? {
                    return Ok(Err(Failure::new("capability-revoked", "技能修订已撤销")));
                }
                if cancel.is_cancelled() {
                    return Ok(Err(Failure::new("cancelled", "工具调用已取消")));
                }
                let arguments = RawValue::from_string(operation.arguments_json)?;
                Ok(skill_loading::read(
                    packages,
                    &facts.snapshot,
                    &tool,
                    &arguments,
                    &run,
                    &history,
                ))
            })();
            result.map_err(classify_not_committed)
        })
        .await
    }

    async fn call_mcp(
        &self,
        tool: super::mcp_tool::Tool,
        operation: Box<RawValue>,
        receipt: CommitReceipt,
        cancel: &CancellationToken,
    ) -> Result<crate::mcp::CallResult, crate::mcp::CallError> {
        use crate::mcp::Error;
        let unavailable = Error::new(503, "mcp-unavailable", "MCP 配置或连接组件不可用");
        let denied = Error::new(
            409,
            "tool-not-dispatched",
            "派发前无法确认 MCP 调用授权，操作未提交",
        );
        let record: Operation = serde_json::from_str(operation.get()).map_err(|_| denied)?;
        let legacy_plan = if record.access.is_none() {
            record
                .execution
                .as_deref()
                .map(super::mcp_tool::LegacyPlan::read)
                .transpose()
                .map_err(|_| denied)?
        } else {
            None
        };
        let container = if record.access.is_some() {
            super::mcp_tool::ContainerAccess::from_operation(&record).map_err(|_| denied)?
        } else {
            None
        };
        let store = self.mcp.as_ref().ok_or(unavailable)?.clone();
        let issued = self
            .dispatch
            .issue(operation, receipt, cancel)
            .await
            .map_err(|_| denied)?;
        let id = issued.ticket.binding().dispatch.clone();
        let check = {
            let facts = self.store.clone();
            let store = store.clone();
            let config = self.execution_config.clone();
            let container = container.clone();
            let legacy_plan = legacy_plan.clone();
            let id = tool.reference.id.clone();
            let revision = tool.reference.revision;
            move || {
                if facts.mcp_revoked(&id, revision).map_err(|_| unavailable)? {
                    return Err(Error::new(409, "capability-revoked", "MCP 服务修订已撤销"));
                }
                let server = store.get(&id, revision as i32)?;
                if let Some(container) = &container {
                    let command = store.probe_command(&id, revision as i32, config.as_deref())?;
                    if !container.matches_command(&command) {
                        return Err(denied);
                    }
                }
                if let Some(plan) = &legacy_plan {
                    if !server.fixed_stdio().is_some_and(|spec| plan.matches(&spec)) {
                        return Err(denied);
                    }
                    if let Some(grant) = plan.grant() {
                        let current = config
                            .as_ref()
                            .ok_or(unavailable)?
                            .selection([], [grant.key()])
                            .map_err(|error| Error::new(error.status, error.code, error.message))?;
                        if current.grants.as_slice() != std::slice::from_ref(grant) {
                            return Err(denied);
                        }
                    }
                }
                Ok(())
            }
        };
        let (check, issued, tool, legacy) = tokio::task::spawn_blocking({
            let authority = self.dispatch.authority();
            let store = store.clone();
            let facts = self.store.clone();
            move || {
                authority
                    .admit(
                        &issued.ticket,
                        &tool.catalog_digest,
                        &tool.name,
                        &crate::tools::digest(issued.arguments_json.get().as_bytes()),
                    )
                    .map_err(|_| denied)?;
                check()?;
                store.exact_tool(&tool)?;
                let legacy = if store
                    .get(&tool.reference.id, tool.revision())?
                    .fixed_stdio()
                    .is_some()
                {
                    let records = facts
                        .dispatch_records(&issued.ticket.binding().operation)
                        .map_err(|_| unavailable)?
                        .ok_or(denied)?;
                    let snapshot: serde_json::Value =
                        serde_json::from_str(records.snapshot.get()).map_err(|_| denied)?;
                    matches!(snapshot["authorizationMode"].as_str(), None | Some(""))
                } else {
                    false
                };
                Ok::<_, Error>((check, issued, tool, legacy))
            }
        })
        .await
        .map_err(|_| unavailable)??;
        let ticket = issued.ticket;
        let operation_id = ticket.binding().operation.clone();
        let container = match container {
            Some(access) => Some(crate::mcp::ContainerInvocation {
                engine: self.mcp_engine.as_ref().ok_or(unavailable)?,
                access,
            }),
            None => None,
        };
        store
            .call(
                crate::mcp::Invocation {
                    tool: &tool,
                    dispatch: &id,
                    operation: &operation_id,
                    arguments: issued.arguments,
                    cancel,
                    legacy_engine: self.mcp_engine.as_ref().filter(|_| legacy),
                    legacy_plan,
                    container,
                },
                || async {
                    let (check, ticket, token) = (check.clone(), ticket.clone(), cancel.clone());
                    tokio::task::spawn_blocking(move || {
                        check()?;
                        ticket.consume_backend(&token).map_err(|_| denied)?;
                        Ok(ticket)
                    })
                    .await
                    .map_err(|_| unavailable)?
                },
                || {
                    let (check, ticket, token) = (check.clone(), ticket.clone(), cancel.clone());
                    async move {
                        tokio::task::spawn_blocking(move || {
                            check()?;
                            ticket.recheck_backend(&token).map_err(|_| denied)
                        })
                        .await
                        .map_err(|_| unavailable)?
                    }
                },
            )
            .await
    }

    async fn call_tool(
        &self,
        catalogs: &Catalogs,
        operation: Box<RawValue>,
        receipt: CommitReceipt,
        cancel: &CancellationToken,
        writes: bool,
    ) -> Result<Box<RawValue>, ToolError> {
        let before_dispatch = |error: String| {
            if writes {
                ToolError::Business {
                    code: "tool-not-dispatched",
                    message: "派发前无法确认授权或加载能力，未提交操作".into(),
                    not_dispatched: true,
                }
            } else {
                error.into()
            }
        };
        let issued = self
            .dispatch
            .issue(operation, receipt, cancel)
            .await
            .map_err(before_dispatch)?;
        let lease = catalogs
            .acquire(&issued.catalog, cancel.clone())
            .await
            .map_err(before_dispatch)?;
        let handler = lease
            .lookup(&issued.tool)
            .ok_or_else(|| before_dispatch("能力目录缺少固定工具".into()))?;
        let report = handler
            .dispatch_raw(issued.ticket, issued.arguments_json, cancel.clone())
            .await;
        lease.release().await?;
        let value = report?.into_result()?;
        let json = super::state::chat::encode(&value).map_err(|error| error.to_string())?;
        Ok(RawValue::from_string(json).map_err(|error| error.to_string())?)
    }

    async fn record_read_failure(
        &self,
        operation: Box<RawValue>,
        failure: Failure,
        cancel: &CancellationToken,
    ) -> Result<(ReadRetry, CommitReceipt), Error> {
        let store = self.store.clone();
        let cancel = cancel.clone();
        blocking(move || {
            transaction(&*store, &CancellationToken::new(), |tx| {
                if store.write_faulted() {
                    return Err(domain(unavailable("任务存储不可用，无法确认工具结果")));
                }
                tx.record_read_failure(&operation, &failure, cancel.is_cancelled(), &stamp()?)
            })
        })
        .await
    }

    pub(crate) fn drafts(&self) -> Drafts {
        self.drafts.clone()
    }

    /// Called by a ready Worker slot after verifying the fixed capability catalog.
    pub async fn claim_chat(
        &self,
        run_id: &str,
        snapshot_digest: &str,
        cancel: &CancellationToken,
    ) -> Result<bool, Error> {
        let admission = (self.admit)().await.map_err(Error::Admission)?;
        if let Some(fault) = self.store.replica_error() {
            return Err(Error::Replica(fault));
        }
        let (run_id, snapshot_digest) = (run_id.to_owned(), snapshot_digest.to_owned());
        let store = self.store.clone();
        let token = cancel.clone();
        let (claimed, receipt) = blocking(move || {
            let result = transaction(&*store, &token, |tx| {
                if store.write_faulted() {
                    return Err(domain(unavailable("任务存储不可用，运行领取已暂停")));
                }
                tx.claim_chat(&run_id, &snapshot_digest, &stamp()?)
            });
            drop(admission);
            result
        })
        .await?;
        if claimed {
            self.store
                .await_replicated(receipt.watermark, cancel)
                .await
                .map_err(Error::Replica)?;
        }
        Ok(claimed)
    }

    /// Called once the Worker has acknowledged finalization and exited the Agent loop.
    pub async fn complete_chat(
        &self,
        run_id: &str,
        response_id: &str,
    ) -> Result<CommitReceipt, Error> {
        let (run_id, response_id) = (run_id.to_owned(), response_id.to_owned());
        let store = self.store.clone();
        blocking(move || {
            transaction(&*store, &CancellationToken::new(), |tx| {
                if store.write_faulted() {
                    return Err(domain(unavailable("任务存储不可用，无法确认运行终态")));
                }
                tx.complete_chat(&run_id, &response_id, &stamp()?)
            })
            .map(|(_, receipt)| receipt)
        })
        .await
    }

    pub(super) async fn complete_chat_from_worker(
        &self,
        id: &str,
        answer: &str,
        cancel: &CancellationToken,
    ) -> Result<(), Error> {
        self.consolidate_final_memory(id, answer, cancel).await?;
        let receipt = self.complete_chat(id, answer).await?;
        self.store
            .await_replicated(receipt.watermark, cancel)
            .await
            .map_err(Error::Replica)
    }

    pub(super) async fn chat_completion_ready(
        &self,
        run: &str,
        response: &str,
        cancel: &CancellationToken,
    ) -> Result<bool, Error> {
        let admission = (self.admit)().await.map_err(Error::Admission)?;
        let store = self.store.clone();
        let token = cancel.clone();
        let (run, response) = (run.to_owned(), response.to_owned());
        let (ready, receipt) = blocking(move || {
            let _admission = admission;
            transaction(&*store, &token, |tx| {
                if store.write_faulted() {
                    return Err(domain(unavailable("任务存储不可用，无法核对运行终态")));
                }
                current(tx, &run, true)?;
                tx.check_chat_completion(&run, &response, &stamp()?)
            })
        })
        .await?;
        self.store
            .await_replicated(receipt.watermark, cancel)
            .await
            .map_err(Error::Replica)?;
        Ok(ready)
    }

    pub(super) async fn complete_workflow_agent(
        &self,
        id: &str,
        answer: &str,
        cancel: &CancellationToken,
    ) -> Result<(), Error> {
        let store = self.store.clone();
        let (run, response) = (id.to_owned(), answer.to_owned());
        let invocation = blocking(move || {
            let facts = store
                .workflow_output_facts(&run, &response)
                .map_err(classify_not_committed)?;
            chat_context::control(facts, Purpose::WorkflowOutput).map_err(Error::Model)
        })
        .await?;
        let result = self
            .invoke(id, invocation, Progress::default(), cancel)
            .await?;
        let output = result.record.id;
        self.consolidate_final_memory(id, &output, cancel).await?;
        let store = self.store.clone();
        let token = cancel.clone();
        let (id, answer) = (id.to_owned(), answer.to_owned());
        let (_, receipt) = blocking(move || {
            transaction(&*store, &token, |tx| {
                if store.write_faulted() {
                    return Err(domain(unavailable("任务存储不可用，无法确认工作流终态")));
                }
                tx.complete_workflow_model(&id, &answer, &output, &stamp()?)
            })
        })
        .await?;
        self.store
            .await_replicated(receipt.watermark, cancel)
            .await
            .map_err(Error::Replica)
    }

    async fn consolidate_final_memory(
        &self,
        id: &str,
        source: &str,
        cancel: &CancellationToken,
    ) -> Result<(), Error> {
        let store = self.store.clone();
        let (run, source) = (id.to_owned(), source.to_owned());
        let memory = blocking(move || {
            store
                .final_memory_facts(&run, &source)
                .map_err(classify_not_committed)?
                .map(|facts| chat_context::control(facts, Purpose::FinalMemory))
                .transpose()
                .map_err(Error::Model)
        })
        .await;
        match memory {
            Ok(Some(invocation)) => match self
                .invoke(id, invocation, Progress::default(), cancel)
                .await
            {
                Ok(_) => {}
                Err(Error::Model(problem))
                    if !cancel.is_cancelled()
                        && !matches!(
                            problem.code,
                            "invalid-agent-operation"
                                | "context-changed"
                                | "storage-unavailable"
                                | "workflow-step-budget"
                                | "workflow-budget"
                        ) => {}
                Err(error) => return Err(error),
            },
            Ok(None) => {}
            Err(Error::Model(problem)) if problem.code == "context-capacity" => {}
            Err(error) => return Err(error),
        }
        Ok(())
    }

    pub(super) async fn settle_chat_worker(
        &self,
        id: String,
        exit: WorkerExit,
    ) -> Result<(), Error> {
        self.settle_worker(id, exit, None).await
    }

    pub(super) async fn summarize_failure(
        &self,
        id: &str,
        failure: &Failure,
        cancel: &CancellationToken,
    ) {
        if cancel.is_cancelled()
            || self.store.replica_error().is_some()
            || failure.code.starts_with("storage-")
            || failure.code.starts_with("record-storage")
            || matches!(
                failure.code.as_str(),
                "cancelled"
                    | "model-cancelled"
                    | "panel-update"
                    | "model-budget"
                    | "token-budget"
                    | "result-budget"
                    | "run-timeout"
                    | "call-budget"
                    | "call-limit"
            )
        {
            return;
        }
        let store = self.store.clone();
        let run_id = id.to_owned();
        let failure = failure.clone();
        let token = cancel.clone();
        let prepared = blocking(move || {
            let (prepared, _) = transaction(&*store, &token, |tx| {
                let run = current(tx, &run_id, true)?;
                Ok(tx
                    .prepare_failure_summary(&run_id, &failure)?
                    .and_then(|facts| chat_context::failure_summary(&run, facts)))
            })?;
            Ok(prepared)
        })
        .await;
        if let Ok(Some(invocation)) = prepared {
            let _ = self
                .invoke(id, invocation, Progress::default(), cancel)
                .await;
        }
    }

    pub(super) async fn workflow_operation_budget(&self, id: String) -> Result<Duration, Error> {
        let store = self.store.clone();
        blocking(move || {
            let raw = store
                .run(&id)
                .map_err(classify_not_committed)?
                .ok_or_else(|| classify_not_committed(io::Error::other("工作流运行不存在")))?;
            let run: ModelRun = serde_json::from_str(raw.get())
                .map_err(|error| classify_not_committed(error.into()))?;
            let millis = u64::try_from(run.workflow_active_reserved).unwrap_or_default();
            if run.id != id || run.workflow_id.is_empty() || run.status != "running" || millis == 0
            {
                return Err(classify_not_committed(io::Error::other(
                    "工作流活动时间预留已变化",
                )));
            }
            Ok(Duration::from_millis(millis))
        })
        .await
    }

    pub(super) async fn settle_workflow_operation(
        &self,
        id: String,
        exit: WorkerExit,
        elapsed: Duration,
    ) -> Result<(), Error> {
        self.settle_worker(id, exit, Some(elapsed)).await
    }

    async fn settle_worker(
        &self,
        id: String,
        exit: WorkerExit,
        elapsed: Option<Duration>,
    ) -> Result<(), Error> {
        let store = self.store.clone();
        blocking(move || {
            transaction(&*store, &CancellationToken::new(), |tx| {
                if store.write_faulted() {
                    return Err(domain(unavailable("任务存储不可用，无法确认 Worker 退出")));
                }
                let at = stamp()?;
                tx.settle_chat_worker(&id, &at, &exit)?;
                if let Some(elapsed) = elapsed {
                    tx.settle_workflow_time(
                        &id,
                        i64::try_from(elapsed.as_millis()).map_err(io::Error::other)?,
                        &at,
                    )?;
                }
                Ok(())
            })?;
            Ok(())
        })
        .await
    }

    pub(super) async fn advance_workflow(
        &self,
        work: WorkflowWork,
        limits: BatchLimits,
        cancel: &CancellationToken,
    ) -> Result<bool, Error> {
        let permit = (self.admit)().await.map_err(Error::Admission)?;
        let token = cancel.clone();
        let store = self.store.clone();
        let receipt = blocking(move || {
            let _permit = permit;
            if let WorkflowWork::Promote(WorkflowPromotion::Composite(id)) = &work {
                let at = stamp().map_err(classify_not_committed)?;
                return store.advance_workflow_composite(id, &at, &token).map_err(
                    |error| match error {
                        UpdateError::NotCommitted(error) => classify_not_committed(error),
                        error => Error::Storage(error),
                    },
                );
            }
            let (advanced, receipt) = transaction(&*store, &token, |tx| {
                let at = stamp()?;
                match work {
                    WorkflowWork::Control(id) => tx.step_workflow_control(&id, &at),
                    WorkflowWork::Promote(job) => tx.promote_workflow(&job, limits, &at),
                }
            })?;
            Ok(advanced.then_some(receipt))
        })
        .await?;
        if let Some(receipt) = receipt {
            self.store
                .await_replicated(receipt.watermark, cancel)
                .await
                .map_err(Error::Replica)?;
        }
        Ok(receipt.is_some())
    }

    pub(super) async fn expire_approvals(
        &self,
        cancel: &CancellationToken,
    ) -> Result<usize, Error> {
        let permit = (self.admit)().await.map_err(Error::Admission)?;
        let token = cancel.clone();
        let store = self.store.clone();
        let (count, _) = blocking(move || {
            let _permit = permit;
            transaction(&*store, &token, |tx| tx.expire_approvals(&stamp()?))
        })
        .await?;
        Ok(count)
    }

    pub(super) async fn promote_continuous_waiters(
        &self,
        cancel: &CancellationToken,
    ) -> Result<usize, Error> {
        let store = self.store.clone();
        let at = stamp().map_err(classify_not_committed)?;
        let candidates = blocking({
            let store = store.clone();
            let at = at.clone();
            move || {
                store
                    .due_continuous_chat_waiters(&at)
                    .map_err(classify_not_committed)
            }
        })
        .await?;
        let ready: Vec<_> = candidates
            .into_iter()
            .filter_map(|candidate| {
                let digest =
                    super::dispatch::runnable_chat_digest(&candidate.snapshot, &candidate.session)?;
                Some((candidate.id, digest))
            })
            .collect();
        if ready.is_empty() {
            return Ok(0);
        }
        let permit = (self.admit)().await.map_err(Error::Admission)?;
        let token = cancel.clone();
        let (count, _) = blocking(move || {
            let _permit = permit;
            transaction(&*store, &token, |tx| {
                if store.write_faulted() || store.replica_error().is_some() {
                    return Ok(0);
                }
                let mut count = 0;
                for (id, digest) in &ready {
                    count += usize::from(tx.resume_continuous_chat(id, digest, &at)?);
                }
                Ok(count)
            })
        })
        .await?;
        Ok(count)
    }

    /// Runs an already claimed ordinary chat model invocation. Admission, provider I/O and
    /// response visibility each use the committed evidence of the previous phase.
    pub async fn invoke(
        &self,
        run_id: &str,
        call: Invocation,
        progress: Progress<'_>,
        cancel: &CancellationToken,
    ) -> Result<CommittedModel, Error> {
        let (model, problem) = self
            .invoke_model(run_id, call, progress, cancel, None, None)
            .await?;
        match problem {
            Some(problem) => Err(Error::Model(problem)),
            None => Ok(model),
        }
    }

    async fn invoke_model(
        &self,
        run_id: &str,
        mut call: Invocation,
        progress: Progress<'_>,
        cancel: &CancellationToken,
        coverage: Option<MemoryCursor>,
        retry: Option<i64>,
    ) -> Result<(CommittedModel, Option<Problem>), Error> {
        let checkpoint = match (coverage, call.purpose, call.expected_sequence.as_deref()) {
            (Some(coverage), Purpose::Checkpoint, Some(sequence)) => {
                let before = number_cursor(sequence).map_err(classify_not_committed)?;
                Some((
                    coverage,
                    before
                        .checked_add(1)
                        .ok_or_else(|| Error::Model(unavailable("模型事件游标超出范围")))?,
                ))
            }
            (None, Purpose::Checkpoint, _) | (Some(_), _, _) => {
                return Err(Error::Model(unavailable(
                    "工作记忆检查点缺少固定的覆盖范围",
                )));
            }
            (None, _, _) => None,
        };
        let checkpoint_request = checkpoint.is_some();
        let admission = (self.admit)().await.map_err(Error::Admission)?;
        let id = run_id.to_owned();
        let owner = self.clone();
        let token = cancel.clone();
        let (intent, request, receipt) = blocking(move || {
            let result = owner.begin(&id, &mut call, &token);
            drop(admission);
            result.map(|(intent, receipt)| (intent, call.request, receipt))
        })
        .await?;
        let display = self.drafts.track(&intent.record);
        let result = self
            .send(&intent, receipt, &request, progress, cancel, &display.draft)
            .await;
        let draft = display.draft.lock().expect("model draft lock").clone();
        let mut record = intent.record;
        let error = settle_response(
            &mut record,
            result,
            draft,
            intent.response_limit,
            &request,
            intent.validate_tool_schema,
            &intent.blocked_methods,
        );
        let maximum = request.max_tokens;
        let owner = self.clone();
        let token = cancel.clone();
        let (model, receipt, budget_error) =
            blocking(move || owner.finish(record, maximum, checkpoint, &token, retry)).await?;
        drop(display);
        if !checkpoint_request && model.correction == ModelCorrection::None && error.is_some() {
            return Ok((model, error));
        }
        // A completed provider call can be retried only via persisted scheduler policy.
        // Returning a Worker projection requires the receipt to be visible to recovery.
        self.store
            .await_replicated(receipt.watermark, cancel)
            .await
            .map_err(Error::Replica)?;
        if cancel.is_cancelled() {
            return Err(Error::Model(cancelled()));
        }
        if let Some(problem) = budget_error {
            return Err(Error::Model(problem));
        }
        Ok((model, error))
    }

    fn begin(
        &self,
        id: &str,
        call: &mut Invocation,
        cancel: &CancellationToken,
    ) -> Result<(Intent, CommitReceipt), Error> {
        // Resolve credentials before taking the SQLite transaction. Session writes
        // can hold the profile read lock while acquiring the store.
        let pinned = current(&*self.store, id, true)
            .map_err(classify_not_committed)?
            .model
            .ok_or_else(|| Error::Model(unavailable("运行固定的模型版本不可用")))?;
        let profile = self
            .profiles
            .resolve(&pinned.id, pinned.revision, true)
            .map_err(|_| Error::Model(unavailable("运行固定的模型版本不可用")))?;
        let (intent, receipt) = transaction(&*self.store, cancel, |tx| {
            if self.store.write_faulted() {
                return Err(domain(unavailable("任务存储不可用，模型请求已暂停")));
            }
            let run = current(tx, id, true)?;
            if matches!(call.purpose, Purpose::FailureSummary) != run.pending_failure.is_some() {
                return Err(domain(Problem::new(
                    409,
                    "context-changed",
                    "待收尾的运行事实已变化",
                )));
            }
            if call
                .expected_sequence
                .as_ref()
                .is_some_and(|sequence| sequence != &run.last_seq)
            {
                return Err(domain(Problem::new(
                    409,
                    "context-changed",
                    "推理准备后运行事实已变化",
                )));
            }
            if run.model.as_ref().is_none_or(|model| {
                model.id != profile.profile.id || model.revision != profile.profile.revision
            }) {
                return Err(domain(unavailable("运行固定的模型版本不可用")));
            }
            let mut timeout = Duration::from_secs(
                u64::try_from(run.limits.model_timeout_seconds)
                    .ok()
                    .filter(|value| {
                        *value > 0
                            && Instant::now()
                                .checked_add(Duration::from_secs(*value))
                                .is_some()
                    })
                    .ok_or_else(|| domain(unavailable("运行固定的模型时限无效")))?,
            );
            if matches!(call.purpose, Purpose::FailureSummary) {
                timeout = timeout.min(Duration::from_secs(10));
                if call.request.tool_choice != "none"
                    || !call.request.tools.is_empty()
                    || !call.request.reasoning_level.is_empty()
                    || call.request.max_tokens > 2048
                    || call.estimated_tokens > 8192
                {
                    return Err(domain(unavailable("失败分析请求超出独立限制")));
                }
            }
            let response_limit = run.limits.model_response_bytes;
            if !(1..=4 * 1024 * 1024).contains(&response_limit) {
                return Err(domain(unavailable("运行固定的模型响应限额无效")));
            }
            budget(&run, call)?;
            let inference = matches!(call.purpose, Purpose::Inference);
            if matches!(call.purpose, Purpose::WorkflowOutput) {
                let [tool] = call.request.tools.as_slice() else {
                    return Err(domain(unavailable("工作流结构化结果缺少固定输出工具")));
                };
                if run.workflow_id.is_empty()
                    || call.request.tool_choice != chat_context::WORKFLOW_TOOL
                    || tool.name != chat_context::WORKFLOW_TOOL
                    || tool.parameters.get() != run.workflow_output_schema_json
                    || !call.request.reasoning_level.is_empty()
                {
                    return Err(domain(unavailable("工作流结构化结果工具与固定契约不一致")));
                }
            }
            if matches!(call.purpose, Purpose::Checkpoint | Purpose::FinalMemory)
                && (call.request.tool_choice != chat_context::MEMORY_TOOL
                    || !matches!(call.request.tools.as_slice(), [tool] if tool.name == chat_context::MEMORY_TOOL)
                    || !call.request.reasoning_level.is_empty())
            {
                return Err(domain(unavailable("记忆请求必须使用固定整理工具")));
            }
            if inference
                && let Some(selection) = &run.selection
                && !(call.tool_search_correction && call.request.tool_choice == "tool_search")
            {
                call.request
                    .reasoning_level
                    .clone_from(&selection.reasoning_level);
            }
            call.request.continuous = run.continuous();
            let id = random_id()?;
            let retry = if let Some(wait) = run
                .wait
                .as_ref()
                .filter(|wait| run.continuous() && !wait.request_id.is_empty())
            {
                tx.model_request(&run.id, &wait.request_id)?
                    .map_or(inference, |record| record.purpose == call.purpose.name())
                    .then_some(wait)
            } else {
                None
            };
            let (logical_id, attempt) = match (run.continuous(), retry) {
                (true, Some(wait)) => (
                    wait.request_id.clone(),
                    wait.attempts
                        .checked_add(1)
                        .filter(|attempt| *attempt >= 1)
                        .ok_or_else(|| {
                            io::Error::new(io::ErrorKind::InvalidData, "模型请求重试次数无效")
                        })?,
                ),
                (true, _) => (id.clone(), 1),
                _ => (String::new(), 0),
            };
            let mut usage = run.usage.clone();
            usage.start(call.estimated_tokens)?;
            let mut record = ModelRequest {
                logical_id,
                attempt,
                id,
                run_id: run.id.clone(),
                index: run.usage.model_requests,
                purpose: call.purpose.name().into(),
                status: "running".into(),
                started_at: stamp()?,
                context_refs: call.context_refs.take(),
                memory_revision: call.memory_revision,
                estimated_tokens: call.estimated_tokens,
                history_seq: run.history_seq.clone(),
                ..Default::default()
            };
            if inference {
                record.estimated_breakdown = call.estimated_breakdown.take();
                record.context_item_ids = std::mem::take(&mut call.context_item_ids);
                if run.driver_version == "v2"
                    && run.snapshot.as_ref().is_some_and(|snapshot| {
                        matches!(
                            snapshot.tool_loading.as_str(),
                            "on-demand/v1" | "on-demand/v2"
                        )
                    })
                {
                    record.tool_names = call
                        .request
                        .tools
                        .iter()
                        .map(|tool| tool.name.clone())
                        .collect();
                }
            }
            let mut event = run.event(
                "model/started",
                &record.started_at,
                &usage,
                Some(&record.purpose),
                json!({"modelRequestId":record.id,"purpose":record.purpose}),
            )?;
            if !run.workflow_id.is_empty() {
                event.workflow_token_delta = record
                    .estimated_tokens
                    .checked_add(call.request.max_tokens)
                    .ok_or_else(|| {
                        domain(Problem::new(409, "workflow-budget", "工作流模型预算溢出"))
                    })?;
            }
            tx.write_model_event(&event, &record)?;
            Ok(Intent {
                record,
                profile,
                timeout,
                response_limit,
                blocked_methods: if inference && run.continuous() {
                    run.diagnosis
                        .map_or_else(Vec::new, |diagnosis| diagnosis.methods)
                } else {
                    Vec::new()
                },
                validate_tool_schema: inference
                    && run.driver_version == "v2"
                    && matches!(
                        run.recovery_policy.as_str(),
                        "evidence-recovery/v1" | "evidence-recovery/v2"
                    ),
            })
        })?;
        Ok((intent, receipt))
    }

    async fn send(
        &self,
        intent: &Intent,
        receipt: CommitReceipt,
        request: &Request,
        mut progress: Progress<'_>,
        cancel: &CancellationToken,
        draft: &Mutex<Draft>,
    ) -> Result<Response, Problem> {
        let Some(deadline) = Instant::now().checked_add(intent.timeout) else {
            return Err(unavailable("运行固定的模型时限无效"));
        };
        match timeout_at(
            deadline,
            self.store.await_replicated(receipt.watermark, cancel),
        )
        .await
        {
            Ok(Ok(())) => (),
            _ if cancel.is_cancelled() => return Err(cancelled()),
            _ => {
                return Err(Problem::new(
                    503,
                    "record-storage-unavailable",
                    "记录副本同步未完成，尚未发出模型请求",
                ));
            }
        }
        let perform = async {
            let _permit = (self.admit)()
                .await
                .map_err(|error| Problem::new(error.status, error.code, error.message))?;
            let store = self.store.clone();
            let run_id = intent.record.run_id.clone();
            let request_id = intent.record.id.clone();
            let token = cancel.clone();
            blocking(move || {
                transaction(&*store, &token, |tx| {
                    if store.write_faulted() {
                        return Err(domain(unavailable("任务存储不可用，模型请求已暂停")));
                    }
                    current(tx, &run_id, true)?;
                    pending(tx, &run_id, &request_id)?;
                    Ok(())
                })
                .map(|_| ())
            })
            .await
            .map_err(|error| match error {
                Error::Model(problem) => problem,
                _ => Problem::new(503, "storage-unavailable", "任务存储不可用，模型请求已暂停"),
            })?;
            if intent.record.purpose != "inference" {
                return self
                    .client
                    .complete(&intent.profile, request, Progress::default(), cancel)
                    .await;
            }
            let mut reason = |delta: &str| {
                if !cancel.is_cancelled()
                    && draft.lock().expect("model display lock").append(
                        true,
                        delta,
                        intent.response_limit,
                    )
                    && let Some(emit) = progress.reasoning.as_mut()
                {
                    emit(delta);
                }
            };
            let mut content = |delta: &str| {
                if !cancel.is_cancelled()
                    && draft.lock().expect("model display lock").append(
                        false,
                        delta,
                        intent.response_limit,
                    )
                    && let Some(emit) = progress.content.as_mut()
                {
                    emit(delta);
                }
            };
            self.client
                .complete(
                    &intent.profile,
                    request,
                    Progress {
                        reasoning: Some(&mut reason),
                        content: Some(&mut content),
                    },
                    cancel,
                )
                .await
        };
        tokio::select! {
            biased;
            _ = cancel.cancelled() => Err(cancelled()),
            result = timeout_at(deadline, perform) => match result {
                Ok(result) => result,
                Err(_) => {
                    let mut problem = Problem::new(504, "model-timeout", "模型请求超过时间限制");
                    problem.retryable = true;
                    Err(problem)
                }
            },
        }
    }

    fn finish(
        &self,
        mut record: ModelRequest,
        max_tokens: i64,
        checkpoint: Option<(MemoryCursor, i64)>,
        cancel: &CancellationToken,
        retry: Option<i64>,
    ) -> Result<(CommittedModel, CommitReceipt, Option<Problem>), Error> {
        let ((budget_error, checkpoint, correction, continuous), receipt) = transaction(
            &*self.store,
            &CancellationToken::new(),
            |tx| {
                let run = current(tx, &record.run_id, false)?;
                let prior = pending(tx, &record.run_id, &record.id)?;
                if prior.index != record.index || run.usage.model_requests != record.index + 1 {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "模型请求与运行用量不相符",
                    ));
                }
                let mut usage = run.usage.clone();
                usage.finish(&record, max_tokens)?;
                record.ended_at = stamp()?;
                record.event_seq = run.next_sequence()?.to_string();
                let mut event = run.event("model/finished", &record.ended_at, &usage, None,
                json!({"modelRequestId":record.id,"purpose":record.purpose,"status":record.status,"error":record.error}))?;
                if record.purpose == "inference"
                    && record.status == "succeeded"
                    && run.wait.as_ref().is_some_and(|wait| {
                        matches!(wait.kind.as_str(), "waiting-model" | "waiting-storage")
                    })
                {
                    let mut changes: serde_json::Value = serde_json::from_str(&event.changes)?;
                    changes["wait"] = serde_json::Value::Null;
                    event.changes = changes.to_string();
                }
                if !run.workflow_id.is_empty() && record.response.is_some() {
                    event.workflow_token_delta = usage
                        .tokens
                        .checked_sub(run.usage.tokens)
                        .and_then(|delta| delta.checked_sub(max_tokens))
                        .ok_or_else(|| io::Error::other("工作流模型实际用量溢出"))?;
                }
                let over_limit = tx.write_model_event(&event, &record)?;
                if record.purpose == "failure-summary" && !cancel.is_cancelled() {
                    tx.save_failure_analysis(&record)?;
                }
                let correction = if run.workflow_id.is_empty() && !cancel.is_cancelled() {
                    tx.observe_model_recovery(&record, retry)?
                } else {
                    ModelCorrection::None
                };
                let checkpoint = if let Some((coverage, start)) = checkpoint
                    && number_cursor(&run.last_seq)? == start
                    && run.cancel_requested_at.is_empty()
                    && !cancel.is_cancelled()
                {
                    let updated = record.status == "succeeded"
                        && tx.save_memory_checkpoint(&record, coverage)?;
                    let inference_sequence = event
                        .sequence
                        .checked_add(i64::from(updated))
                        .ok_or_else(|| io::Error::other("工作记忆检查点游标超出范围"))?
                        .to_string();
                    Some(CheckpointSettlement {
                        inference_sequence,
                        updated,
                    })
                } else {
                    None
                };
                let budget_error = if over_limit {
                    Some(Problem::new(
                        409,
                        "workflow-budget",
                        "模型累计 token 用量超过工作流实例预算",
                    ))
                } else if !run.workflow_id.is_empty()
                    && usage
                        .actual_tokens
                        .is_some_and(|actual| actual > run.limits.token_budget)
                {
                    Some(Problem::new(
                        409,
                        "workflow-step-budget",
                        "已确认的模型 token 用量超过步骤运行预算",
                    ))
                } else {
                    None
                };
                Ok((
                    budget_error,
                    checkpoint,
                    correction,
                    run.continuous() && run.evidence_recovery(),
                ))
            },
        )?;
        Ok((
            CommittedModel {
                record,
                checkpoint,
                correction,
                continuous,
            },
            receipt,
            budget_error,
        ))
    }
}

impl Draft {
    fn append(&mut self, reasoning: bool, delta: &str, limit: i64) -> bool {
        if self.reasoning.len() + self.content.len() + delta.len() > limit as usize {
            return false;
        }
        if reasoning {
            self.reasoning.push_str(delta);
        } else {
            self.content.push_str(delta);
        }
        true
    }
}

fn settle_response(
    record: &mut ModelRequest,
    result: Result<Response, Problem>,
    draft: Draft,
    limit: i64,
    request: &Request,
    validate_tool_schema: bool,
    blocked_methods: &[BlockedMethod],
) -> Option<Problem> {
    let result = result.and_then(|mut response| {
        if record.purpose != "inference" {
            response.reasoning.clear();
        }
        if !response_bytes(&response).is_ok_and(|size| size <= limit) {
            return Err(Problem::new(
                400,
                "model-response-too-large",
                "模型响应超过容量限制",
            ));
        }
        if !blocked_methods.is_empty() {
            for call in &response.tool_calls {
                let (key, _) = recovery_method(&call.name, &call.arguments);
                if blocked_methods.iter().any(|method| method.key == key) {
                    let mut problem = Problem::new(
                        409,
                        "method-blocked",
                        "该方法按相同参数已连续失败，整批未执行；请读取相关新证据或更换方法",
                    );
                    problem.correction_key = key;
                    return Err(problem);
                }
            }
        }
        if validate_tool_schema {
            for call in &response.tool_calls {
                let tool = request
                    .tools
                    .iter()
                    .find(|tool| tool.name == call.name)
                    .ok_or_else(|| {
                        Problem::new(502, "model-tool-not-loaded", "模型调用了本次尚未加载的工具")
                    })?;
                if call.name == chat_input::TOOL {
                    // Clarification rejections are durable tool receipts so the model can retry.
                    continue;
                }
                let validation = if call.name == chat_context::catalog::SEARCH_NAME {
                    chat_context::catalog::SearchArgs::parse(&call.arguments).map(|_| ())
                } else {
                    schema::check(&tool.parameters, &call.arguments)
                };
                if let Err(hint) = validation {
                    let mut problem = Problem::new(
                        400,
                        "model-tool-schema-invalid",
                        format!("{hint}；本批操作均未执行，请根据工具定义修正完整参数后重新提议"),
                    );
                    problem.correction_key = correction_fingerprint(std::slice::from_ref(call));
                    return Err(problem);
                }
            }
        }
        Ok(response)
    });
    match result {
        Ok(response) => {
            record.status = "succeeded".into();
            record.response = Some(response);
            None
        }
        Err(problem) => {
            let cancelled = problem.code == "model-cancelled";
            record.status = if cancelled { "cancelled" } else { "failed" }.into();
            record.correction_key.clone_from(&problem.correction_key);
            record.reasoning = draft.reasoning;
            record.content = draft.content;
            record.error = Some(ModelFailure {
                code: if cancelled { "cancelled" } else { problem.code }.into(),
                message: problem.message.to_string(),
                retryable: problem.retryable,
                retry_after_seconds: i64::try_from(problem.retry_after_seconds).unwrap_or(i64::MAX),
                ..Default::default()
            });
            Some(problem)
        }
    }
}

fn current(tx: &dyn ReadView, id: &str, dispatch: bool) -> io::Result<ModelRun> {
    let document = tx
        .run(id)?
        .ok_or_else(|| domain(Problem::new(404, "not-found", "运行记录不存在")))?;
    let run: ModelRun = serde_json::from_str(document.get()).map_err(io::Error::other)?;
    if run.id != id
        || run.session_id.is_empty()
        || !matches!(run.driver_version.as_str(), "v1" | "v2")
    {
        return Err(domain(Problem::new(
            409,
            "invalid-agent-operation",
            "运行未登记为普通 Agent 会话",
        )));
    }
    if run.status != "running"
        || run.policy_frozen
        || !run.superseded_by_run_id.is_empty()
        || dispatch && !run.cancel_requested_at.is_empty()
    {
        return Err(domain(cancelled()));
    }
    if !run.workflow_id.is_empty() {
        if run.driver != "agent"
            || !run.budget_policy.is_empty()
            || !run.recovery_policy.is_empty()
            || !tx.workflow_model_active(id, dispatch)?
        {
            return Err(domain(cancelled()));
        }
    } else if tx
        .session(&run.session_id)?
        .is_none_or(|session| session.active_run_id != id || !session.active_workflow_id.is_empty())
    {
        return Err(domain(cancelled()));
    }
    if !matches!(
        run.budget_policy.as_str(),
        "" | "resource-budget/v1" | "resource-budget/v2"
    ) || !matches!(
        run.recovery_policy.as_str(),
        "" | "evidence-recovery/v1" | "evidence-recovery/v2"
    ) || (run.budget_policy == "resource-budget/v2"
        || run.recovery_policy == "evidence-recovery/v2")
        && !(run.continuous() && run.recovery_policy == "evidence-recovery/v2")
    {
        return Err(domain(unavailable("运行固定的模型策略不可用")));
    }
    Ok(run)
}

fn pending(tx: &dyn ReadView, run: &str, id: &str) -> io::Result<ModelRequest> {
    tx.model_request(run, id)?
        .filter(|record| record.status == "running")
        .ok_or_else(|| domain(cancelled()))
}

fn budget(run: &ModelRun, call: &Invocation) -> io::Result<()> {
    if call.estimated_tokens < 1 || call.request.max_tokens < 1 || run.usage.model_requests < 0 {
        return Err(domain(Problem::new(
            400,
            "invalid-model-request",
            "模型估算用量或输出上限无效",
        )));
    }
    if run.resource_budget()
        && matches!(call.purpose, Purpose::Inference)
        && run.usage.result_bytes >= run.limits.run_result_bytes
    {
        return Err(domain(Problem::new(
            400,
            "result-budget",
            "本轮工具结果容量已用完",
        )));
    }
    if !run.continuous() {
        let reserve = match call.purpose {
            Purpose::FinalMemory | Purpose::FailureSummary => 0,
            Purpose::WorkflowOutput => 1,
            _ if !run.workflow_id.is_empty() => 2,
            _ => 1,
        };
        let bounded_count = !(run.resource_budget() && run.limits.max_model_requests == 0);
        let prompt = run.usage.tokens.saturating_add(call.estimated_tokens);
        if bounded_count
            && run.usage.model_requests.saturating_add(1 + reserve) > run.limits.max_model_requests
            || prompt > run.limits.token_budget
            || matches!(call.purpose, Purpose::FailureSummary)
                && prompt.saturating_add(call.request.max_tokens) > run.limits.token_budget
        {
            return Err(domain(Problem::new(
                400,
                if run.workflow_id.is_empty() {
                    "model-budget"
                } else {
                    "workflow-step-budget"
                },
                "模型请求次数或 token 预算已耗尽",
            )));
        }
    }
    Ok(())
}

fn transaction<T>(
    store: &dyn SessionStore,
    cancel: &CancellationToken,
    work: impl FnOnce(&mut dyn Transaction) -> io::Result<T>,
) -> Result<(T, CommitReceipt), Error> {
    let mut work = Some(work);
    let mut result = None;
    let receipt = store
        .update(cancel, &mut |tx| {
            result = Some(work.take().expect("transaction callback runs once")(tx)?);
            Ok(())
        })
        .map_err(|error| match error {
            UpdateError::NotCommitted(error) => classify_not_committed(error),
            error => Error::Storage(error),
        })?;
    Ok((result.expect("transaction returns its output"), receipt))
}

fn classify_not_committed(error: io::Error) -> Error {
    if error
        .get_ref()
        .is_some_and(|cause| cause.is::<ReadInterrupted>())
    {
        return Error::Model(Problem::new(
            503,
            ReadInterrupted::CODE,
            ReadInterrupted::MESSAGE,
        ));
    }
    if error.kind() == io::ErrorKind::Interrupted {
        return Error::Model(cancelled());
    }
    if error.get_ref().is_some_and(|cause| cause.is::<Problem>()) {
        return Error::Model(*error.into_inner().unwrap().downcast::<Problem>().unwrap());
    }
    if error
        .get_ref()
        .is_some_and(|cause| cause.is::<BatchRejection>())
    {
        return Error::Admission(
            *error
                .into_inner()
                .unwrap()
                .downcast::<BatchRejection>()
                .unwrap(),
        );
    }
    Error::Storage(UpdateError::NotCommitted(error))
}

async fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> Result<T, Error> + Send + 'static,
) -> Result<T, Error> {
    tokio::task::spawn_blocking(work)
        .await
        .map_err(|error| Error::Storage(UpdateError::CommitUnknown(io::Error::other(error))))?
}

fn domain(error: Problem) -> io::Error {
    io::Error::other(error)
}
fn unavailable(message: &'static str) -> Problem {
    Problem::new(503, "model-unavailable", message)
}
fn cancelled() -> Problem {
    Problem::new(499, "model-cancelled", "模型请求已取消")
}
