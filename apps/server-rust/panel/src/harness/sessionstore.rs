use super::workspace;
use super::{
    reconciliation::{Intent, Reference, Review, TaskObservation},
    state::{
        Session, SessionOrder,
        batch::{BatchLimits, QueuedBatch},
        batch_execution::{BatchCall, BatchEvent, BatchSnapshot, Failure},
        chat::{MemoryCursor, QueuedChat, WorkerExit},
        chat_context::InferenceFacts,
        chat_input::{AnswerInput, AnswerReceipt},
        model_request::{ModelCorrection, ModelEvent, ModelRequest, RunDiagnosis},
        tool_execution::{
            AccessDecision, ReadRetry, ToolOutcome, ToolPreparation, ToolRequest, ToolStart,
        },
    },
};
use serde_json::Value;
use serde_json::value::RawValue;
use std::{fmt, future::Future, io, path::Path, pin::Pin};
use tokio_util::sync::CancellationToken;

pub mod sqlite;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CommitReceipt {
    pub watermark: i64,
}

#[derive(Debug)]
pub(crate) struct ReadInterrupted;

impl ReadInterrupted {
    pub(crate) const CODE: &'static str = "storage-read-transient";
    pub(crate) const MESSAGE: &'static str = "运行存储读取暂时中断";
}

impl fmt::Display for ReadInterrupted {
    fn fmt(&self, output: &mut fmt::Formatter<'_>) -> fmt::Result {
        output.write_str(Self::MESSAGE)
    }
}

impl std::error::Error for ReadInterrupted {}

#[derive(Debug)]
pub enum UpdateError {
    NotCommitted(io::Error),
    CommitUnknown(io::Error),
}

impl fmt::Display for UpdateError {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotCommitted(cause) => cause.fmt(out),
            Self::CommitUnknown(cause) => write!(out, "事务提交结果未确认：{cause}"),
        }
    }
}

impl std::error::Error for UpdateError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::NotCommitted(cause) | Self::CommitUnknown(cause) => Some(cause),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ReplicaError {
    Cancelled,
    WriteUnavailable,
    Unavailable(String),
    Integrity(String),
}

impl fmt::Display for ReplicaError {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Cancelled => out.write_str("记录同步等待已取消"),
            Self::WriteUnavailable => out.write_str("运行状态写入失败，已停止派发任务"),
            Self::Unavailable(cause) | Self::Integrity(cause) => out.write_str(cause),
        }
    }
}

impl std::error::Error for ReplicaError {}

#[derive(Debug)]
pub struct AcceptedRequest {
    pub run: Box<RawValue>,
    pub task: Box<RawValue>,
    pub canonical: String,
}

pub struct EnvironmentRevision {
    pub revision: i64,
    pub document: Box<RawValue>,
}

pub struct PendingChat {
    pub id: String,
    pub session: String,
    pub driver_version: i64,
    pub snapshot: Box<RawValue>,
}

/// Facts read together while the store owns its read view. The watermark covers
/// the committed dispatch intent and its authorization facts, before any I/O.
pub struct DispatchRecords {
    pub session: String,
    pub operation: Box<RawValue>,
    pub snapshot: Box<RawValue>,
    pub model_arguments: Box<RawValue>,
    pub authorization: Option<Box<RawValue>>,
    pub approval: Option<Box<RawValue>>,
    pub intent_watermark: i64,
    pub watermark: i64,
}

#[derive(Default)]
pub struct RunQuery {
    pub status: String,
    pub request_id: String,
    pub session_id: String,
    pub task_id: String,
    pub workflow_id: String,
    pub cursor: String,
    pub limit: i64,
}

#[derive(Debug, PartialEq, Eq)]
pub enum WorkflowPromotion {
    Sequential(String),
    Node(String),
    Composite(String),
}

pub(super) enum WorkflowWork {
    Control(String),
    Promote(WorkflowPromotion),
}

pub trait ReadView {
    fn resource_rules(&self) -> io::Result<Vec<Box<RawValue>>>;
    fn resource_rule(&self, id: &str, revision: i64) -> io::Result<Box<RawValue>>;
    fn list_runs(&self, query: &RunQuery) -> io::Result<FactPage>;
    fn run_with_task(&self, id: &str) -> io::Result<Option<Box<RawValue>>>;
    fn queued_count(&self) -> io::Result<usize>;
    fn has_queued_batch(&self) -> io::Result<bool>;
    fn queued_chats(&self) -> io::Result<Vec<PendingChat>>;
    fn queued_workflow_models(&self) -> io::Result<Vec<PendingChat>>;
    fn workflow_model_active(&self, run: &str, dispatch: bool) -> io::Result<bool>;
    fn queued_workflow_operations(&self) -> io::Result<Vec<(ToolRequest, String)>>;
    fn next_workflow_control(&self) -> io::Result<Option<String>>;
    fn next_workflow_promotion(&self, capacity: usize) -> io::Result<Option<WorkflowPromotion>>;
    fn has_chat_resource_waiters(&self) -> io::Result<bool>;
    fn due_continuous_chat_waiters(&self, at: &str) -> io::Result<Vec<PendingChat>>;
    fn accepted_request(&self, request_id: &str) -> io::Result<Option<AcceptedRequest>>;
    fn task(&self, id: &str) -> io::Result<Option<Box<RawValue>>>;
    fn task_details(&self, id: &str) -> io::Result<Box<RawValue>>;
    fn list_tasks(&self, session_id: &str, cursor: i64, limit: i64) -> io::Result<FactPage>;
    fn task_memory(&self, id: &str, revision: i64) -> io::Result<Box<RawValue>>;
    fn workspace_current(
        &self,
        task: &str,
        require_idle: bool,
    ) -> io::Result<(Option<workspace::Version>, bool)>;
    fn session(&self, id: &str) -> io::Result<Option<Session>>;
    fn environment(&self, id: &str) -> io::Result<Option<EnvironmentRevision>>;
    fn list_sessions(&self, order: &SessionOrder, limit: i64) -> io::Result<FactPage>;
    fn session_messages(&self, id: &str, after: i64, limit: i64) -> io::Result<FactPage>;
    fn run(&self, id: &str) -> io::Result<Option<Box<RawValue>>>;
    fn chat_snapshot(&self, id: &str) -> io::Result<super::state::chat_timeline::Snapshot>;
    fn run_operations(&self, id: &str) -> io::Result<Vec<Box<RawValue>>>;
    fn dispatch_records(&self, operation: &str) -> io::Result<Option<DispatchRecords>>;
    fn dispatch_is_active(&self, operation: &str, dispatch: &str) -> io::Result<bool>;
    fn verify_runtime_preparation(&self, operation: &RawValue, at: &str) -> io::Result<()>;
    fn approvals(&self, workflow: &str, run: &str) -> io::Result<Vec<Box<RawValue>>>;
    fn run_context_items(&self, id: &str) -> io::Result<Vec<Box<RawValue>>>;
    fn skill_revoked(&self, id: &str, revision: i64) -> io::Result<bool>;
    fn mcp_revoked(&self, id: &str, revision: i64) -> io::Result<bool>;
    fn grant_revoked(&self, id: &str, revision: i64) -> io::Result<bool>;
    fn skill_loads(&self, run_id: &str) -> io::Result<Vec<super::skill_loading::Loaded>>;
    fn capability_revocations(
        &self,
        kind: &str,
        id: &str,
        after: &str,
        limit: i64,
    ) -> io::Result<FactPage>;
    fn execution_barriers(&self, workflow_id: &str) -> io::Result<Vec<Box<RawValue>>>;
    fn resource_leases(&self) -> io::Result<Vec<Box<RawValue>>>;
    fn mcp_probe_request(&self, id: &str) -> io::Result<Box<RawValue>>;
    fn find_mcp_probe_request(
        &self,
        server: &str,
        revision: i32,
        request: &str,
    ) -> io::Result<Option<Box<RawValue>>>;
    fn verify_mcp_probe(&self, lease: &str, server: &str, revision: i32) -> io::Result<()>;
    fn attachment(&self, id: &str) -> io::Result<Option<Attachment>>;
    fn run_events(&self, id: &str, after: &str, limit: i64) -> io::Result<FactPage>;
    fn run_calls(&self, id: &str, from: &str, limit: i64) -> io::Result<FactPage>;
    fn model_requests(&self, id: &str, from: &str, limit: i64) -> io::Result<FactPage>;
    fn model_request(&self, run_id: &str, id: &str) -> io::Result<Option<ModelRequest>>;
    fn inference_facts(&self, run_id: &str) -> io::Result<InferenceFacts>;
    fn workflow_output_facts(&self, run: &str, response: &str) -> io::Result<InferenceFacts>;
    fn final_memory_facts(&self, run: &str, source: &str) -> io::Result<Option<InferenceFacts>>;
}

/// The original documents carry frozen snapshots, tool results and report facts.
#[derive(Debug)]
pub struct FactPage {
    pub items: Vec<Box<RawValue>>,
    pub next_cursor: Option<String>,
    pub has_more: bool,
}

pub struct Attachment {
    pub mime_type: String,
    pub content: Vec<u8>,
}

pub trait Transaction: ReadView {
    fn put_resource_rule(
        &mut self,
        id: Option<&str>,
        expected: i64,
        input: &super::resource_rules::Input,
        at: &str,
    ) -> io::Result<Box<RawValue>>;
    fn commit_workspace(
        &mut self,
        version: &workspace::Version,
        require_idle: bool,
    ) -> io::Result<()>;
    fn queue_orphan_workspace(&mut self, task: &str) -> io::Result<()>;
    fn create_mcp_probe_request(&mut self, proposal: Value) -> io::Result<Box<RawValue>>;
    fn update_mcp_probe_request(
        &mut self,
        id: &str,
        action: ProbeUpdate,
        at: &str,
    ) -> io::Result<(Box<RawValue>, bool)>;
    fn begin_mcp_probe(
        &mut self,
        lease: &str,
        server: &str,
        revision: i32,
        at: &str,
    ) -> io::Result<()>;
    fn finish_mcp_probe(
        &mut self,
        lease: &str,
        server: &str,
        revision: i32,
        unknown: bool,
        at: &str,
    ) -> io::Result<bool>;
    fn cancel_mcp_probe_request(
        &mut self,
        id: &str,
        request_id: &str,
        at: &str,
    ) -> io::Result<Box<RawValue>>;
    fn revoke_capability(
        &mut self,
        kind: &str,
        id: &str,
        revision: i64,
        reason: &str,
        at: &str,
    ) -> io::Result<()>;
    fn reconcile_probe_lease(
        &mut self,
        lease: &str,
        evidence: &str,
        decision: &str,
        at: &str,
    ) -> io::Result<Box<RawValue>>;
    fn begin_reconciliation(
        &mut self,
        id: &str,
        decision: &str,
        evidence: &str,
        observed_run: Option<&str>,
        worker_active: bool,
    ) -> io::Result<Review>;
    fn finish_reconciliation(&mut self, intent: &Intent, at: &str) -> io::Result<Box<RawValue>>;
    fn begin_task_verification(
        &mut self,
        run: &str,
        id: &str,
        at: &str,
        deadline: &str,
    ) -> io::Result<Box<RawValue>>;
    fn bind_verified_task(&mut self, expected: &RawValue, reference: &Reference) -> io::Result<()>;
    fn record_task_observation(
        &mut self,
        expected: &RawValue,
        observation: Option<&TaskObservation>,
        at: &str,
    ) -> io::Result<bool>;
    fn prune_batches(&mut self, cutoff: &str) -> io::Result<()>;
    fn prune_sessions(&mut self, cutoff: &str) -> io::Result<()>;
    fn delete_session(&mut self, id: &str) -> io::Result<Vec<String>>;
    fn claim_session_task_cleanup(
        &mut self,
        now: &str,
        retry_at: &str,
    ) -> io::Result<Vec<(String, Reference)>>;
    fn complete_session_task_cleanup(&mut self, id: &str, retry_at: &str) -> io::Result<()>;
    fn prune_unbound_attachments(&mut self, cutoff: &str) -> io::Result<()>;
    fn next_batch(&self) -> io::Result<Option<BatchSnapshot>>;
    fn batch(&self, run: &str) -> io::Result<Option<BatchSnapshot>>;
    fn running_batches(&self) -> io::Result<Vec<BatchSnapshot>>;
    fn batch_call(&self, run: &str, index: usize) -> io::Result<Option<BatchCall>>;
    fn succeeded_batch_calls(&self, run: &str) -> io::Result<usize>;
    fn write_batch_event(&mut self, event: &BatchEvent) -> io::Result<()>;
    fn save_batch_call(&mut self, call: &BatchCall) -> io::Result<()>;
    fn interrupt_batch_calls(&mut self, run: &str, at: &str) -> io::Result<()>;

    fn insert_batch(&mut self, batch: &QueuedBatch<'_>) -> io::Result<AcceptedRequest>;
    fn insert_chat(&mut self, chat: &QueuedChat<'_>) -> io::Result<AcceptedRequest>;
    fn recover_at_start(&mut self, at: &str, maintenance_fence: bool) -> io::Result<()>;
    fn step_workflow_control(&mut self, id: &str, at: &str) -> io::Result<bool>;
    fn promote_workflow(
        &mut self,
        job: &WorkflowPromotion,
        limits: BatchLimits,
        at: &str,
    ) -> io::Result<bool>;
    fn claim_chat(&mut self, id: &str, snapshot: &str, at: &str) -> io::Result<bool>;
    fn check_chat_completion(&mut self, id: &str, response_id: &str, at: &str) -> io::Result<bool>;
    fn complete_chat(&mut self, id: &str, response_id: &str, at: &str) -> io::Result<()>;
    fn complete_workflow_model(
        &mut self,
        id: &str,
        answer: &str,
        output: &str,
        at: &str,
    ) -> io::Result<()>;
    fn cancel_chat(&mut self, id: &str, at: &str) -> io::Result<()>;
    fn request_running_chat_cancel(&mut self, id: &str, at: &str) -> io::Result<()>;
    fn settle_chat_worker(&mut self, id: &str, at: &str, exit: &WorkerExit) -> io::Result<()>;
    fn settle_workflow_time(&mut self, id: &str, elapsed: i64, at: &str) -> io::Result<()>;
    fn resume_continuous_chat(&mut self, id: &str, digest: &str, at: &str) -> io::Result<bool>;
    fn answer_chat(
        &mut self,
        run: &str,
        question: &str,
        input: &AnswerInput,
        at: &str,
    ) -> io::Result<AnswerReceipt>;
    fn save_session(&mut self, session: &Session) -> io::Result<()>;
    fn insert_environment(
        &mut self,
        id: &str,
        revision: i64,
        document: &RawValue,
    ) -> io::Result<()>;
    fn delete_unbound_attachment(&mut self, id: &str) -> io::Result<()>;
    fn save_attachment(
        &mut self,
        metadata: &super::state::MessageAttachment,
        at: &str,
        content: &[u8],
    ) -> io::Result<()>;
    /// Returns whether the committed receipt took the workflow over its token limit.
    fn write_model_event(&mut self, event: &ModelEvent, record: &ModelRequest) -> io::Result<bool>;
    fn observe_model_recovery(
        &mut self,
        record: &ModelRequest,
        retry: Option<i64>,
    ) -> io::Result<ModelCorrection>;
    fn prepare_failure_summary(
        &mut self,
        id: &str,
        failure: &Failure,
    ) -> io::Result<Option<String>>;
    fn save_failure_analysis(&mut self, record: &ModelRequest) -> io::Result<()>;
    fn save_tool_diagnosis(
        &mut self,
        id: &str,
        sequence: &str,
        at: &str,
        diagnosis: Option<&RunDiagnosis>,
    ) -> io::Result<()>;
    fn save_memory_checkpoint(
        &mut self,
        record: &ModelRequest,
        coverage: MemoryCursor,
    ) -> io::Result<bool>;
    fn decide_approval(&mut self, id: &str, decision: &str, at: &str) -> io::Result<Box<RawValue>>;
    fn decide_access(
        &mut self,
        id: &str,
        decision: &AccessDecision,
        at: &str,
    ) -> io::Result<Box<RawValue>>;
    fn expire_approvals(&mut self, at: &str) -> io::Result<usize>;
    fn start_tool(
        &mut self,
        request: &ToolRequest,
        prepared: Option<&ToolPreparation>,
        at: &str,
    ) -> io::Result<ToolStart>;
    fn promote_tool_waiters(&mut self, at: &str) -> io::Result<usize>;
    fn report_runtime_preparation(
        &mut self,
        operation: &RawValue,
        progress: elysian_execution::engine::runtime::Progress,
        at: &str,
    ) -> io::Result<()>;
    fn runtime_preparation_failed(
        &mut self,
        operation: &RawValue,
        failure: elysian_execution::engine::runtime::Error,
        at: &str,
    ) -> io::Result<()>;
    fn finish_tool(
        &mut self,
        operation: &RawValue,
        outcome: &ToolOutcome,
        at: &str,
    ) -> io::Result<super::state::tool_execution::ExecutedTool>;
    fn record_read_failure(
        &mut self,
        operation: &RawValue,
        failure: &Failure,
        cancelled: bool,
        at: &str,
    ) -> io::Result<ReadRetry>;
}

pub enum ProbeUpdate {
    Decision {
        request: String,
        version: i32,
        digest: String,
        decision: String,
    },
    Progress(Value),
    Finished {
        unknown: bool,
        cancelled: bool,
        error: Option<&'static str>,
        catalog: Option<Value>,
    },
}

/// Blocking persistence port. The callback only reads or saves facts and runs at most once.
pub trait SessionStore: ReadView + Send + Sync {
    fn workspace_files(&self) -> &workspace::Store;
    fn advance_workflow_composite(
        &self,
        id: &str,
        at: &str,
        cancel: &CancellationToken,
    ) -> Result<Option<CommitReceipt>, UpdateError>;
    fn clean_session_workspaces(&self, cancel: &CancellationToken) -> io::Result<()>;
    fn barrier_run(&self, id: &str) -> io::Result<Option<String>>;
    fn unverified_operations(&self, run: &str) -> io::Result<Vec<Box<RawValue>>>;
    fn monitored_tasks(&self, at: &str) -> io::Result<Vec<Box<RawValue>>>;
    fn pending_reconciliations(&self) -> io::Result<Vec<Intent>>;
    fn update(
        &self,
        cancel: &CancellationToken,
        update: &mut dyn FnMut(&mut dyn Transaction) -> io::Result<()>,
    ) -> Result<CommitReceipt, UpdateError>;
    fn committed_watermark(&self) -> io::Result<i64>;
    fn write_faulted(&self) -> bool;
    fn replica_error(&self) -> Option<ReplicaError>;
    fn await_replicated<'a>(
        &'a self,
        target: i64,
        cancel: &'a CancellationToken,
    ) -> Pin<Box<dyn Future<Output = Result<(), ReplicaError>> + Send + 'a>>;
}

/// Maintenance uses this read-only port. Implementations perform blocking I/O.
pub trait Inspector: Send + Sync {
    fn preserve_facts(&self, path: &Path, cancel: &CancellationToken) -> io::Result<bool>;
    fn active_runs(&self, path: &Path, cancel: &CancellationToken) -> io::Result<i64>;
}
