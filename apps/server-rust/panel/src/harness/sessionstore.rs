use super::{
    reconciliation::{Intent, Reference, Review, TaskObservation},
    state::{
        Session, SessionOrder,
        batch::QueuedBatch,
        batch_execution::{BatchCall, BatchEvent, BatchSnapshot},
        chat::{QueuedChat, WorkerExit},
        chat_context::InferenceFacts,
        chat_input::{AnswerInput, AnswerReceipt},
        model_request::{ModelEvent, ModelRequest},
        tool_execution::{ToolOutcome, ToolRequest, ToolStart},
    },
};
use serde_json::value::RawValue;
use std::{fmt, future::Future, io, path::Path, pin::Pin};
use tokio_util::sync::CancellationToken;

pub mod sqlite;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CommitReceipt {
    pub watermark: i64,
}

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

pub trait ReadView {
    fn list_runs(&self, query: &RunQuery) -> io::Result<FactPage>;
    fn run_with_task(&self, id: &str) -> io::Result<Option<Box<RawValue>>>;
    fn queued_count(&self) -> io::Result<usize>;
    fn has_queued_batch(&self) -> io::Result<bool>;
    fn queued_chats(&self) -> io::Result<Vec<PendingChat>>;
    fn has_chat_resource_waiters(&self) -> io::Result<bool>;
    fn due_chat_model_waiters(&self, at: &str) -> io::Result<Vec<PendingChat>>;
    fn accepted_request(&self, request_id: &str) -> io::Result<Option<AcceptedRequest>>;
    fn task(&self, id: &str) -> io::Result<Option<Box<RawValue>>>;
    fn task_details(&self, id: &str) -> io::Result<Box<RawValue>>;
    fn list_tasks(&self, session_id: &str, cursor: i64, limit: i64) -> io::Result<FactPage>;
    fn task_memory(&self, id: &str, revision: i64) -> io::Result<Box<RawValue>>;
    fn session(&self, id: &str) -> io::Result<Option<Session>>;
    fn environment(&self, id: &str) -> io::Result<Option<EnvironmentRevision>>;
    fn list_sessions(&self, order: &SessionOrder, limit: i64) -> io::Result<FactPage>;
    fn session_messages(&self, id: &str, after: i64, limit: i64) -> io::Result<FactPage>;
    fn run(&self, id: &str) -> io::Result<Option<Box<RawValue>>>;
    fn chat_snapshot(&self, id: &str) -> io::Result<super::state::chat_timeline::Snapshot>;
    fn run_operations(&self, id: &str) -> io::Result<Vec<Box<RawValue>>>;
    fn dispatch_records(&self, operation: &str) -> io::Result<Option<DispatchRecords>>;
    fn dispatch_is_active(&self, operation: &str) -> io::Result<bool>;
    fn approvals(&self, workflow: &str, run: &str) -> io::Result<Vec<Box<RawValue>>>;
    fn run_context_items(&self, id: &str) -> io::Result<Vec<Box<RawValue>>>;
    fn execution_barriers(&self, workflow_id: &str) -> io::Result<Vec<Box<RawValue>>>;
    fn attachment(&self, id: &str) -> io::Result<Option<Attachment>>;
    fn run_events(&self, id: &str, after: &str, limit: i64) -> io::Result<FactPage>;
    fn run_calls(&self, id: &str, from: &str, limit: i64) -> io::Result<FactPage>;
    fn model_requests(&self, id: &str, from: &str, limit: i64) -> io::Result<FactPage>;
    fn model_request(&self, run_id: &str, id: &str) -> io::Result<Option<ModelRequest>>;
    fn inference_facts(&self, run_id: &str) -> io::Result<InferenceFacts>;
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
    fn begin_reconciliation(
        &mut self,
        id: &str,
        decision: &str,
        evidence: &str,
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
    fn recover_at_start(&mut self, at: &str) -> io::Result<()>;
    fn claim_chat(&mut self, id: &str, snapshot: &str, at: &str) -> io::Result<bool>;
    fn check_chat_completion(&mut self, id: &str, response_id: &str, at: &str) -> io::Result<bool>;
    fn complete_chat(&mut self, id: &str, response_id: &str, at: &str) -> io::Result<()>;
    fn cancel_chat(&mut self, id: &str, at: &str) -> io::Result<()>;
    fn request_running_chat_cancel(&mut self, id: &str, at: &str) -> io::Result<()>;
    fn settle_chat_worker(&mut self, id: &str, at: &str, exit: &WorkerExit) -> io::Result<()>;
    fn resume_chat_model(&mut self, id: &str, digest: &str, at: &str) -> io::Result<bool>;
    fn answer_chat(
        &mut self,
        run: &str,
        question: &str,
        input: &AnswerInput,
        at: &str,
    ) -> io::Result<AnswerReceipt>;
    fn save_session(&mut self, session: &Session) -> io::Result<()>;
    fn delete_unbound_attachment(&mut self, id: &str) -> io::Result<()>;
    fn save_attachment(
        &mut self,
        metadata: &super::state::MessageAttachment,
        at: &str,
        content: &[u8],
    ) -> io::Result<()>;
    fn write_model_event(&mut self, event: &ModelEvent, record: &ModelRequest) -> io::Result<()>;
    fn decide_approval(&mut self, id: &str, decision: &str, at: &str) -> io::Result<Box<RawValue>>;
    fn expire_approvals(&mut self, at: &str) -> io::Result<usize>;
    fn start_tool(&mut self, request: &ToolRequest, at: &str) -> io::Result<ToolStart>;
    fn promote_tool_waiters(&mut self, at: &str) -> io::Result<usize>;
    fn finish_tool(
        &mut self,
        operation: &RawValue,
        outcome: &ToolOutcome,
        at: &str,
    ) -> io::Result<super::state::tool_execution::ExecutedTool>;
}

/// Blocking persistence port. The callback only reads or saves facts and runs at most once.
pub trait SessionStore: ReadView + Send + Sync {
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
