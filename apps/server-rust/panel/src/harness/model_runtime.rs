use super::{
    batch::pool::DispatchGate,
    chat_context::{self, Next},
    dispatch::DispatchAuthorizer,
    model::{
        CompletionClient, Problem, Progress, Request, ResolvedProfile, Response, Store,
        correction_fingerprint,
    },
    schema,
    sessionstore::{CommitReceipt, ReadView, ReplicaError, SessionStore, Transaction, UpdateError},
    state::{
        batch::BatchRejection,
        batch_execution::Failure,
        chat::WorkerExit,
        chat_input,
        chat_timeline::Draft,
        model_request::{
            ContextBreakdown, EvidenceRef, ModelFailure, ModelRequest, ModelRun, response_bytes,
        },
        random_id, stamp,
        tool_execution::{DispatchKind, ExecutedTool, ToolOutcome, ToolRequest, ToolStart},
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

#[derive(Clone, Copy, Default)]
pub enum Purpose {
    #[default]
    Inference,
    Checkpoint,
    FinalMemory,
    FailureSummary,
}

impl Purpose {
    fn name(self) -> &'static str {
        match self {
            Self::Inference => "inference",
            Self::Checkpoint => "checkpoint",
            Self::FinalMemory => "final-memory",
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
    Storage(UpdateError),
    Replica(ReplicaError),
    Admission(BatchRejection),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Model(problem) => problem.fmt(f),
            Self::Storage(problem) => problem.fmt(f),
            Self::Replica(problem) => problem.fmt(f),
            Self::Admission(problem) => problem.fmt(f),
        }
    }
}

impl std::error::Error for Error {}

pub struct CommittedModel {
    record: ModelRequest,
}

impl CommittedModel {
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
}

impl ModelRuntime {
    /// The server owns the store's process lock and has yet to start Worker slots.
    pub(crate) fn recover_at_start(store: &dyn SessionStore) -> Result<(), UpdateError> {
        store.update(&CancellationToken::new(), &mut |tx| {
            tx.recover_at_start(&stamp()?)
        })?;
        Ok(())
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
        }
    }

    pub fn dispatch_authorizer(&self) -> &DispatchAuthorizer {
        &self.dispatch
    }

    /// Builds the next provider request from the claimed Run, or resumes a durable response.
    pub async fn next_chat_model(
        &self,
        run: &str,
        progress: Progress<'_>,
        cancel: &CancellationToken,
    ) -> Result<ModelResponse, Error> {
        if cancel.is_cancelled() {
            return Err(Error::Model(cancelled()));
        }
        let store = self.store.clone();
        let id = run.to_owned();
        let next = blocking(move || {
            let facts = store.inference_facts(&id).map_err(classify_not_committed)?;
            chat_context::next(facts).map_err(Error::Model)
        })
        .await?;
        match next {
            Next::Replay(response, watermark, sequence) => {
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
            Next::Infer(invocation) => self
                .invoke(run, *invocation, progress, cancel)
                .await?
                .worker_response()
                .ok_or_else(|| Error::Model(unavailable("推理响应未确认"))),
        }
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
        let admission = (self.admit)().await.map_err(Error::Admission)?;
        if let Some(fault) = self.store.replica_error() {
            return Err(Error::Replica(fault));
        }
        let store = self.store.clone();
        let token = cancel.clone();
        let (start, receipt) = blocking(move || {
            let result = transaction(&*store, &token, |tx| {
                if store.write_faulted() {
                    return Err(domain(unavailable("任务存储不可用，工具派发已暂停")));
                }
                tx.start_tool(&request, &stamp()?)
            });
            drop(admission);
            result
        })
        .await?;
        let (operation, kind) = match start {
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
        let result = self
            .call_tool(catalogs, operation.clone(), receipt, cancel, kind.writes())
            .await;
        let outcome = match result {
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
            Err(ToolError::Internal(_)) => ToolOutcome::Failed(Failure::new(
                "tool-failed",
                "工具执行失败，请检查对应域状态",
            )),
        };
        let store = self.store.clone();
        let (saved, receipt) = blocking(move || {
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

    pub(super) async fn settle_chat_worker(
        &self,
        id: String,
        exit: WorkerExit,
    ) -> Result<(), Error> {
        let store = self.store.clone();
        blocking(move || {
            transaction(&*store, &CancellationToken::new(), |tx| {
                if store.write_faulted() {
                    return Err(domain(unavailable("任务存储不可用，无法确认 Worker 退出")));
                }
                tx.settle_chat_worker(&id, &stamp()?, &exit)
            })?;
            Ok(())
        })
        .await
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

    pub(super) async fn promote_model_waiters(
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
                    .due_chat_model_waiters(&at)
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
                let mut count = 0;
                for (id, digest) in &ready {
                    count += usize::from(tx.resume_chat_model(id, digest, &at)?);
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
        mut call: Invocation,
        progress: Progress<'_>,
        cancel: &CancellationToken,
    ) -> Result<CommittedModel, Error> {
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
        );
        let maximum = request.max_tokens;
        let owner = self.clone();
        let (record, receipt) = blocking(move || owner.finish(record, maximum)).await?;
        drop(display);
        if let Some(problem) = error {
            return Err(Error::Model(problem));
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
        Ok(CommittedModel { record })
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
            let timeout = Duration::from_secs(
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
            let response_limit = run.limits.model_response_bytes;
            if !(1..=4 * 1024 * 1024).contains(&response_limit) {
                return Err(domain(unavailable("运行固定的模型响应限额无效")));
            }
            budget(&run, call)?;
            let inference = matches!(call.purpose, Purpose::Inference);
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
            let (logical_id, attempt) = match (run.continuous(), &run.wait) {
                (true, Some(wait)) if !wait.request_id.is_empty() && inference => (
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
            let event = run.event(
                "model/started",
                &record.started_at,
                &usage,
                Some(&record.purpose),
                json!({"modelRequestId":record.id,"purpose":record.purpose}),
            )?;
            tx.write_model_event(&event, &record)?;
            Ok(Intent {
                record,
                profile,
                timeout,
                response_limit,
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
    ) -> Result<(ModelRequest, CommitReceipt), Error> {
        let (_, receipt) = transaction(&*self.store, &CancellationToken::new(), |tx| {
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
                && run
                    .wait
                    .as_ref()
                    .is_some_and(|wait| wait.kind == "waiting-model")
            {
                let mut changes: serde_json::Value = serde_json::from_str(&event.changes)?;
                changes["wait"] = serde_json::Value::Null;
                event.changes = changes.to_string();
            }
            tx.write_model_event(&event, &record)
        })?;
        Ok((record, receipt))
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
                retry_after_seconds: problem.retry_after_seconds as i64,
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
        || !run.workflow_id.is_empty()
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
    let session = tx
        .session(&run.session_id)?
        .filter(|session| session.active_run_id == id && session.active_workflow_id.is_empty());
    if session.is_none() {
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
        let reserve = i64::from(!matches!(call.purpose, Purpose::FinalMemory));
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
                "model-budget",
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
