use super::{
    super::{
        AcceptedRequest, Attachment, CommitReceipt, DispatchRecords, EnvironmentRevision, FactPage,
        PendingChat, ReadView, ReplicaError, RunQuery, SessionStore, Transaction, UpdateError,
    },
    approvals, attachments, batch, chat, chat_context, dispatch, history, invalid, migrations,
    model_requests, open_readonly, path_with_suffix, reconciliation,
    replica::{Replica, recover_rebuilds},
    tasks, timeline, tool_execution,
};
use crate::harness::state::{
    MessageAttachment, Session,
    batch::QueuedBatch,
    batch_execution::{BatchCall, BatchEvent, BatchSnapshot},
    chat::{QueuedChat, WorkerExit},
    chat_context::InferenceFacts,
    chat_input::{AnswerInput, AnswerReceipt},
    chat_timeline::Snapshot,
    model_request::{ModelEvent, ModelRequest},
    tool_execution::{ExecutedTool, ToolOutcome, ToolRequest, ToolStart},
};
use elysian_go_compat::escape_json_for_go;
use nix::fcntl::{Flock, FlockArg, OFlag};
use rusqlite::{Connection, OpenFlags, OptionalExtension, params};
use serde_json::value::RawValue;
use std::{
    collections::HashSet,
    fs::{self, File, OpenOptions},
    future::Future,
    io,
    os::unix::fs::{DirBuilderExt, OpenOptionsExt},
    path::Path,
    pin::Pin,
    sync::{
        Arc, Mutex, MutexGuard,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};
use tokio_util::sync::CancellationToken;

const SCHEMA_VERSION: i64 = 12;
const SCHEMA: &str = include_str!(concat!(env!("OUT_DIR"), "/harness-schema.sql"));
include!(concat!(env!("OUT_DIR"), "/harness-schema.rs"));

pub struct SqliteStore {
    // Stop the replica before dropping the database and its process lock.
    replica: Replica,
    db: Arc<Database>,
}

pub(super) struct Database {
    db: Mutex<Connection>,
    _lock: Flock<File>,
    write_faulted: AtomicBool,
}

impl SqliteStore {
    pub fn open(path: &Path) -> io::Result<Self> {
        if !path.is_absolute() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "运行数据库必须使用绝对路径",
            ));
        }
        let name = path
            .file_name()
            .ok_or_else(|| invalid("运行数据库路径无效"))?;
        let dir = path.parent().ok_or_else(|| invalid("运行数据库目录无效"))?;
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(dir)?;
        let path = dir.canonicalize()?.join(name);
        let lock = open_regular(&path_with_suffix(&path, ".lock"))?;
        let lock =
            Flock::lock(lock, FlockArg::LockExclusiveNonblock).map_err(
                |(_, error)| match error {
                    nix::errno::Errno::EAGAIN => io::Error::new(
                        io::ErrorKind::WouldBlock,
                        "运行数据库已由另一个面板进程持有",
                    ),
                    error => error.into(),
                },
            )?;

        let empty = empty_database_file(&path)?;
        let version = if empty {
            0
        } else {
            let db = open_readonly(&path, &CancellationToken::new())?
                .ok_or_else(|| invalid("运行数据库已丢失"))?;
            validate_database(&db, &path)?
        };
        if version == 0 {
            if empty {
                for suffix in ["-wal", "-shm", "-journal"] {
                    match fs::symlink_metadata(path_with_suffix(&path, suffix)) {
                        Err(err) if err.kind() == io::ErrorKind::NotFound => {}
                        Err(err) => return Err(err),
                        Ok(_) => return Err(invalid("运行数据库缺失或为空，但仍有数据库相关文件")),
                    }
                }
            }
            if has_record_files(&path.with_file_name("agent-records"))? {
                return Err(invalid("运行数据库缺失或为空，但历史 JSONL 记录仍在"));
            }
            if empty {
                open_regular(&path)?;
            }
        }
        let mut db = Connection::open_with_flags(
            &path,
            OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NOFOLLOW,
        )
        .map_err(io::Error::other)?;
        db.busy_timeout(Duration::from_secs(5))
            .map_err(io::Error::other)?;
        db.pragma_update(None, "foreign_keys", true)
            .map_err(io::Error::other)?;
        let journal: String = db
            .pragma_update_and_check(None, "journal_mode", "WAL", |row| row.get(0))
            .map_err(io::Error::other)?;
        if !journal.eq_ignore_ascii_case("wal") {
            return Err(invalid("运行数据库无法启用 WAL"));
        }
        db.pragma_update(None, "synchronous", "FULL")
            .map_err(io::Error::other)?;
        if version == 0 {
            let tx = db.transaction().map_err(io::Error::other)?;
            tx.execute_batch(SCHEMA).map_err(io::Error::other)?;
            tx.pragma_update(None, "user_version", SCHEMA_VERSION)
                .map_err(io::Error::other)?;
            tx.commit().map_err(io::Error::other)?;
        }
        if (1..11).contains(&version) {
            migrations::upgrade_to_11(&mut db, version)?;
        }
        let db = Arc::new(Database {
            db: Mutex::new(db),
            _lock: lock,
            write_faulted: AtomicBool::new(false),
        });
        let records_root = path.with_file_name("agent-records");
        if (1..=11).contains(&version) {
            migrations::retire(&db, &records_root)?;
        }
        recover_rebuilds(&db, &records_root).map_err(io::Error::other)?;
        Ok(Self {
            replica: Replica::start(db.clone(), records_root)?,
            db,
        })
    }

    fn write(
        &self,
        cancel: &CancellationToken,
        update: impl FnOnce(&Connection) -> io::Result<()>,
    ) -> Result<CommitReceipt, UpdateError> {
        use UpdateError::{CommitUnknown, NotCommitted};
        let check_cancel = || {
            if cancel.is_cancelled() {
                Err(NotCommitted(io::Error::new(
                    io::ErrorKind::Interrupted,
                    "运行记录提交已取消",
                )))
            } else {
                Ok(())
            }
        };
        check_cancel()?;
        let mut db = self.db.connection().map_err(NotCommitted)?;
        check_cancel()?;
        let tx = db.transaction().map_err(|error| {
            self.db.write_faulted.store(true, Ordering::Release);
            NotCommitted(io::Error::other(error))
        })?;
        let watermark = match update(&tx).and_then(|()| committed_watermark(&tx)) {
            Ok(watermark) => watermark,
            Err(error) => {
                if let Err(rollback) = tx.finish() {
                    self.db.write_faulted.store(true, Ordering::Release);
                    return Err(CommitUnknown(io::Error::other(format!(
                        "{error}；回滚失败：{rollback}"
                    ))));
                }
                if error
                    .get_ref()
                    .and_then(|cause| cause.downcast_ref::<rusqlite::Error>())
                    .is_some_and(|cause| cause.sqlite_error().is_some())
                {
                    self.db.write_faulted.store(true, Ordering::Release);
                }
                return Err(NotCommitted(error));
            }
        };
        tx.commit().map_err(|error| {
            self.db.write_faulted.store(true, Ordering::Release);
            CommitUnknown(io::Error::other(error))
        })?;
        drop(db);
        self.replica.wake();
        Ok(CommitReceipt { watermark })
    }
}

impl Database {
    pub(super) fn connection(&self) -> io::Result<MutexGuard<'_, Connection>> {
        let db = self
            .db
            .lock()
            .map_err(|_| io::Error::other("运行存储已中断"))?;
        if !db.is_autocommit() {
            return Err(io::Error::other("运行数据库仍有未确认的事务"));
        }
        Ok(db)
    }

    pub(super) fn write_faulted(&self) -> bool {
        self.write_faulted.load(Ordering::Acquire) || self.db.is_poisoned()
    }
}

impl ReadView for SqliteStore {
    fn inference_facts(&self, run_id: &str) -> io::Result<InferenceFacts> {
        let mut db = self.db.connection()?;
        let tx = db.transaction().map_err(io::Error::other)?;
        let facts = chat_context::read(&tx, run_id)?;
        tx.commit().map_err(io::Error::other)?;
        Ok(facts)
    }
    fn task_details(&self, id: &str) -> io::Result<Box<RawValue>> {
        tasks::details(&*self.db.connection()?, id)
    }
    fn list_tasks(&self, session_id: &str, cursor: i64, limit: i64) -> io::Result<FactPage> {
        tasks::list(&*self.db.connection()?, session_id, cursor, limit)
    }
    fn task_memory(&self, id: &str, revision: i64) -> io::Result<Box<RawValue>> {
        tasks::memory(&*self.db.connection()?, id, revision)
    }
    fn task(&self, id: &str) -> io::Result<Option<Box<RawValue>>> {
        chat::task(&*self.db.connection()?, id)
    }
    fn list_runs(&self, query: &RunQuery) -> io::Result<FactPage> {
        history::list_runs(&*self.db.connection()?, query)
    }
    fn run_with_task(&self, id: &str) -> io::Result<Option<Box<RawValue>>> {
        history::run_with_task(&*self.db.connection()?, id)
    }
    fn queued_count(&self) -> io::Result<usize> {
        history::queued_count(&*self.db.connection()?)
    }
    fn has_queued_batch(&self) -> io::Result<bool> {
        batch::queued(&*self.db.connection()?)
    }
    fn queued_chats(&self) -> io::Result<Vec<PendingChat>> {
        chat::queued(&*self.db.connection()?)
    }
    fn has_chat_resource_waiters(&self) -> io::Result<bool> {
        chat::has_resource_waiters(&*self.db.connection()?)
    }
    fn due_chat_model_waiters(&self, at: &str) -> io::Result<Vec<PendingChat>> {
        chat::due_model_waiters(&*self.db.connection()?, at)
    }

    fn accepted_request(&self, id: &str) -> io::Result<Option<AcceptedRequest>> {
        history::request(&*self.db.connection()?, id)
    }

    fn session(&self, id: &str) -> io::Result<Option<Session>> {
        read_session(&*self.db.connection()?, id)
    }
    fn environment(&self, id: &str) -> io::Result<Option<EnvironmentRevision>> {
        history::environment(&*self.db.connection()?, id)
    }

    fn list_sessions(
        &self,
        order: &crate::harness::state::SessionOrder,
        limit: i64,
    ) -> io::Result<FactPage> {
        history::list_sessions(&*self.db.connection()?, order, limit)
    }

    fn session_messages(&self, id: &str, after: i64, limit: i64) -> io::Result<FactPage> {
        history::session_messages(&*self.db.connection()?, id, after, limit)
    }

    fn run(&self, id: &str) -> io::Result<Option<Box<RawValue>>> {
        history::run(&*self.db.connection()?, id)
    }

    fn chat_snapshot(&self, id: &str) -> io::Result<Snapshot> {
        let mut db = self.db.connection()?;
        let tx = db.transaction().map_err(io::Error::other)?;
        let snapshot = timeline::read(&tx, id)?;
        tx.commit().map_err(io::Error::other)?;
        Ok(snapshot)
    }

    fn run_operations(&self, id: &str) -> io::Result<Vec<Box<RawValue>>> {
        history::operations(&*self.db.connection()?, id)
    }

    fn dispatch_records(&self, operation: &str) -> io::Result<Option<DispatchRecords>> {
        dispatch::read(&*self.db.connection()?, operation)
    }

    fn approvals(&self, workflow: &str, run: &str) -> io::Result<Vec<Box<RawValue>>> {
        approvals::list(&*self.db.connection()?, workflow, run)
    }

    fn dispatch_is_active(&self, operation: &str) -> io::Result<bool> {
        dispatch::active(&*self.db.connection()?, operation)
    }

    fn run_context_items(&self, id: &str) -> io::Result<Vec<Box<RawValue>>> {
        history::context_items(&*self.db.connection()?, id)
    }

    fn execution_barriers(&self, workflow_id: &str) -> io::Result<Vec<Box<RawValue>>> {
        history::execution_barriers(&*self.db.connection()?, workflow_id)
    }

    fn attachment(&self, id: &str) -> io::Result<Option<Attachment>> {
        attachments::read(&*self.db.connection()?, id)
    }

    fn run_events(&self, id: &str, after: &str, limit: i64) -> io::Result<FactPage> {
        history::events(&*self.db.connection()?, id, after, limit)
    }

    fn run_calls(&self, id: &str, from: &str, limit: i64) -> io::Result<FactPage> {
        history::calls(&*self.db.connection()?, id, from, limit)
    }

    fn model_requests(&self, id: &str, from: &str, limit: i64) -> io::Result<FactPage> {
        history::model_requests(&*self.db.connection()?, id, from, limit)
    }

    fn model_request(&self, run_id: &str, id: &str) -> io::Result<Option<ModelRequest>> {
        model_requests::read(&*self.db.connection()?, run_id, id)
    }
}

impl SessionStore for SqliteStore {
    fn unverified_operations(&self, run: &str) -> io::Result<Vec<Box<RawValue>>> {
        history::documents(
            &*self.db.connection()?,
            "SELECT o.document FROM operations o WHERE o.run_id=? AND o.state='unknown'
             AND NOT EXISTS(SELECT 1 FROM execution_barriers b
                 WHERE b.operation_id=o.id AND b.state='reconciled') ORDER BY o.rowid",
            run,
        )
    }

    fn pending_reconciliations(&self) -> io::Result<Vec<crate::harness::reconciliation::Intent>> {
        history::documents(
            &*self.db.connection()?,
            "SELECT document->'$.reconciliation' FROM execution_barriers
             WHERE state='unknown' AND document->>'$.reconciliation.tool'=? ORDER BY rowid",
            crate::harness::reconciliation::TOOL,
        )
    }

    fn monitored_tasks(&self, at: &str) -> io::Result<Vec<Box<RawValue>>> {
        reconciliation::monitored_tasks(&*self.db.connection()?, at)
    }

    fn update(
        &self,
        cancel: &CancellationToken,
        update: &mut dyn FnMut(&mut dyn Transaction) -> io::Result<()>,
    ) -> Result<CommitReceipt, UpdateError> {
        self.write(cancel, |tx| update(&mut SqliteTransaction(tx)))
    }

    fn committed_watermark(&self) -> io::Result<i64> {
        committed_watermark(&*self.db.connection()?)
    }

    fn write_faulted(&self) -> bool {
        self.db.write_faulted()
    }

    fn replica_error(&self) -> Option<ReplicaError> {
        self.replica.failure()
    }

    fn await_replicated<'a>(
        &'a self,
        target: i64,
        cancel: &'a CancellationToken,
    ) -> Pin<Box<dyn Future<Output = Result<(), ReplicaError>> + Send + 'a>> {
        Box::pin(self.replica.await_replicated(&self.db, target, cancel))
    }
}

struct SqliteTransaction<'a>(&'a Connection);

impl ReadView for SqliteTransaction<'_> {
    fn inference_facts(&self, run_id: &str) -> io::Result<InferenceFacts> {
        chat_context::read(self.0, run_id)
    }
    fn task_details(&self, id: &str) -> io::Result<Box<RawValue>> {
        tasks::details(self.0, id)
    }
    fn list_tasks(&self, session_id: &str, cursor: i64, limit: i64) -> io::Result<FactPage> {
        tasks::list(self.0, session_id, cursor, limit)
    }
    fn task_memory(&self, id: &str, revision: i64) -> io::Result<Box<RawValue>> {
        tasks::memory(self.0, id, revision)
    }
    fn task(&self, id: &str) -> io::Result<Option<Box<RawValue>>> {
        chat::task(self.0, id)
    }
    fn list_runs(&self, query: &RunQuery) -> io::Result<FactPage> {
        history::list_runs(self.0, query)
    }
    fn run_with_task(&self, id: &str) -> io::Result<Option<Box<RawValue>>> {
        history::run_with_task(self.0, id)
    }
    fn queued_count(&self) -> io::Result<usize> {
        history::queued_count(self.0)
    }
    fn has_queued_batch(&self) -> io::Result<bool> {
        batch::queued(self.0)
    }
    fn queued_chats(&self) -> io::Result<Vec<PendingChat>> {
        chat::queued(self.0)
    }
    fn has_chat_resource_waiters(&self) -> io::Result<bool> {
        chat::has_resource_waiters(self.0)
    }
    fn due_chat_model_waiters(&self, at: &str) -> io::Result<Vec<PendingChat>> {
        chat::due_model_waiters(self.0, at)
    }

    fn accepted_request(&self, id: &str) -> io::Result<Option<AcceptedRequest>> {
        history::request(self.0, id)
    }

    fn session(&self, id: &str) -> io::Result<Option<Session>> {
        read_session(self.0, id)
    }
    fn environment(&self, id: &str) -> io::Result<Option<EnvironmentRevision>> {
        history::environment(self.0, id)
    }

    fn list_sessions(
        &self,
        order: &crate::harness::state::SessionOrder,
        limit: i64,
    ) -> io::Result<FactPage> {
        history::list_sessions(self.0, order, limit)
    }

    fn session_messages(&self, id: &str, after: i64, limit: i64) -> io::Result<FactPage> {
        history::session_messages(self.0, id, after, limit)
    }

    fn run(&self, id: &str) -> io::Result<Option<Box<RawValue>>> {
        history::run(self.0, id)
    }

    fn chat_snapshot(&self, id: &str) -> io::Result<Snapshot> {
        timeline::read(self.0, id)
    }

    fn run_operations(&self, id: &str) -> io::Result<Vec<Box<RawValue>>> {
        history::operations(self.0, id)
    }

    fn dispatch_records(&self, operation: &str) -> io::Result<Option<DispatchRecords>> {
        dispatch::read(self.0, operation)
    }

    fn approvals(&self, workflow: &str, run: &str) -> io::Result<Vec<Box<RawValue>>> {
        approvals::list(self.0, workflow, run)
    }

    fn dispatch_is_active(&self, operation: &str) -> io::Result<bool> {
        dispatch::active(self.0, operation)
    }

    fn run_context_items(&self, id: &str) -> io::Result<Vec<Box<RawValue>>> {
        history::context_items(self.0, id)
    }

    fn execution_barriers(&self, workflow_id: &str) -> io::Result<Vec<Box<RawValue>>> {
        history::execution_barriers(self.0, workflow_id)
    }

    fn attachment(&self, id: &str) -> io::Result<Option<Attachment>> {
        attachments::read(self.0, id)
    }

    fn run_events(&self, id: &str, after: &str, limit: i64) -> io::Result<FactPage> {
        history::events(self.0, id, after, limit)
    }

    fn run_calls(&self, id: &str, from: &str, limit: i64) -> io::Result<FactPage> {
        history::calls(self.0, id, from, limit)
    }

    fn model_requests(&self, id: &str, from: &str, limit: i64) -> io::Result<FactPage> {
        history::model_requests(self.0, id, from, limit)
    }

    fn model_request(&self, run_id: &str, id: &str) -> io::Result<Option<ModelRequest>> {
        model_requests::read(self.0, run_id, id)
    }
}

impl Transaction for SqliteTransaction<'_> {
    fn begin_reconciliation(
        &mut self,
        id: &str,
        decision: &str,
        evidence: &str,
    ) -> io::Result<crate::harness::reconciliation::Review> {
        reconciliation::begin(self.0, id, decision, evidence)
    }

    fn finish_reconciliation(
        &mut self,
        intent: &crate::harness::reconciliation::Intent,
        at: &str,
    ) -> io::Result<Box<RawValue>> {
        reconciliation::finish(self.0, intent, at)
    }

    fn begin_task_verification(
        &mut self,
        run: &str,
        id: &str,
        at: &str,
        deadline: &str,
    ) -> io::Result<Box<RawValue>> {
        reconciliation::begin_verification(self.0, run, id, at, deadline)
    }

    fn bind_verified_task(
        &mut self,
        expected: &RawValue,
        reference: &crate::harness::reconciliation::Reference,
    ) -> io::Result<()> {
        reconciliation::bind_verified_task(self.0, expected, reference)
    }

    fn record_task_observation(
        &mut self,
        expected: &RawValue,
        observation: Option<&crate::harness::reconciliation::TaskObservation>,
        at: &str,
    ) -> io::Result<bool> {
        reconciliation::record_task_observation(self.0, expected, observation, at)
    }

    fn prune_unbound_attachments(&mut self, cutoff: &str) -> io::Result<()> {
        attachments::prune_unbound(self.0, cutoff)
    }

    fn insert_chat(&mut self, request: &QueuedChat<'_>) -> io::Result<AcceptedRequest> {
        chat::insert(self.0, request)
    }
    fn claim_chat(&mut self, id: &str, snapshot: &str, at: &str) -> io::Result<bool> {
        chat::claim(self.0, id, snapshot, at)
    }
    fn recover_at_start(&mut self, at: &str) -> io::Result<()> {
        chat::recover_at_start(self.0, at)
    }
    fn complete_chat(&mut self, id: &str, response_id: &str, at: &str) -> io::Result<()> {
        chat::complete(self.0, id, response_id, at)
    }
    fn check_chat_completion(&mut self, id: &str, response_id: &str, at: &str) -> io::Result<bool> {
        chat::check_completion(self.0, id, response_id, at)
    }
    fn cancel_chat(&mut self, id: &str, at: &str) -> io::Result<()> {
        chat::cancel(self.0, id, at)
    }
    fn request_running_chat_cancel(&mut self, id: &str, at: &str) -> io::Result<()> {
        chat::request_running(self.0, id, at)
    }
    fn settle_chat_worker(&mut self, id: &str, at: &str, exit: &WorkerExit) -> io::Result<()> {
        chat::settle(self.0, id, at, exit)
    }
    fn resume_chat_model(&mut self, id: &str, digest: &str, at: &str) -> io::Result<bool> {
        chat::resume_model(self.0, id, digest, at)
    }
    fn answer_chat(
        &mut self,
        run: &str,
        question: &str,
        input: &AnswerInput,
        at: &str,
    ) -> io::Result<AnswerReceipt> {
        chat::answer(self.0, run, question, input, at)
    }
    fn write_model_event(&mut self, event: &ModelEvent, record: &ModelRequest) -> io::Result<()> {
        model_requests::write(self.0, event, record)
    }
    fn decide_approval(&mut self, id: &str, decision: &str, at: &str) -> io::Result<Box<RawValue>> {
        approvals::decide(self.0, id, decision, at)
    }
    fn expire_approvals(&mut self, at: &str) -> io::Result<usize> {
        approvals::expire(self.0, at)
    }
    fn start_tool(&mut self, request: &ToolRequest, at: &str) -> io::Result<ToolStart> {
        tool_execution::start(self.0, request, at)
    }
    fn promote_tool_waiters(&mut self, at: &str) -> io::Result<usize> {
        tool_execution::promote(self.0, at)
    }
    fn finish_tool(
        &mut self,
        operation: &RawValue,
        outcome: &ToolOutcome,
        at: &str,
    ) -> io::Result<ExecutedTool> {
        tool_execution::finish(self.0, operation, outcome, at)
    }
    fn prune_batches(&mut self, cutoff: &str) -> io::Result<()> {
        batch::prune(self.0, cutoff)
    }
    fn next_batch(&self) -> io::Result<Option<BatchSnapshot>> {
        batch::next(self.0)
    }
    fn batch(&self, id: &str) -> io::Result<Option<BatchSnapshot>> {
        batch::snapshot(self.0, id)
    }
    fn running_batches(&self) -> io::Result<Vec<BatchSnapshot>> {
        batch::running(self.0)
    }
    fn batch_call(&self, id: &str, index: usize) -> io::Result<Option<BatchCall>> {
        batch::read_call(self.0, id, index)
    }
    fn succeeded_batch_calls(&self, id: &str) -> io::Result<usize> {
        batch::count_succeeded(self.0, id)
    }
    fn write_batch_event(&mut self, event: &BatchEvent) -> io::Result<()> {
        batch::event(self.0, event)
    }
    fn save_batch_call(&mut self, call: &BatchCall) -> io::Result<()> {
        batch::save_call(self.0, call)
    }
    fn interrupt_batch_calls(&mut self, id: &str, at: &str) -> io::Result<()> {
        batch::interrupt_calls(self.0, id, at)
    }

    fn insert_batch(&mut self, batch: &QueuedBatch<'_>) -> io::Result<AcceptedRequest> {
        let (task, initial, event, queued) = batch.documents()?;
        self.0
            .execute(
                "INSERT INTO tasks(id,request_id,input,document) VALUES(?,?,?,?)",
                params![batch.task_id(), batch.request_id(), batch.canonical(), task],
            )
            .map_err(io::Error::other)?;
        self.0.execute("INSERT INTO runs(id,task_id,state,created_at,document,request_id,canonical_input,run_number)
            VALUES(?,?,'queued',?,?,?,?,1)",
            params![batch.run_id(),batch.task_id(),batch.at(),initial,batch.request_id(),batch.canonical()]).map_err(io::Error::other)?;
        self.0
            .execute(
                "INSERT INTO run_events(run_id,seq,document) VALUES(?,1,?)",
                params![batch.run_id(), event],
            )
            .map_err(io::Error::other)?;
        self.0
            .execute(
                "UPDATE runs SET document=? WHERE id=?",
                params![queued, batch.run_id()],
            )
            .map_err(io::Error::other)?;
        Ok(AcceptedRequest {
            run: RawValue::from_string(queued)?,
            task: RawValue::from_string(task)?,
            canonical: batch.canonical().into(),
        })
    }

    fn save_session(&mut self, session: &Session) -> io::Result<()> {
        save_session(self.0, session)
    }

    fn delete_unbound_attachment(&mut self, id: &str) -> io::Result<()> {
        attachments::delete_unbound(self.0, id)
    }

    fn save_attachment(
        &mut self,
        metadata: &MessageAttachment,
        at: &str,
        content: &[u8],
    ) -> io::Result<()> {
        attachments::insert(self.0, metadata, at, content)
    }
}

pub(super) fn save_session(db: &Connection, session: &Session) -> io::Result<()> {
    let seq = session.persistence_sequence()?;
    let document = escape_json_for_go(&serde_json::to_string(session).map_err(io::Error::other)?);
    db.execute(
            "INSERT INTO sessions(id,last_activity_at,active_run_id,last_seq,document,active_workflow_id)
             VALUES(?,?,?,?,?,?)
             ON CONFLICT(id) DO UPDATE SET last_activity_at=excluded.last_activity_at,
              active_run_id=excluded.active_run_id,last_seq=excluded.last_seq,
              document=excluded.document,active_workflow_id=excluded.active_workflow_id",
            params![session.id, session.last_activity_at, session.active_run_id, seq, document, session.active_workflow_id],
        ).map_err(io::Error::other)?;
    Ok(())
}

pub(super) fn read_session(db: &Connection, id: &str) -> io::Result<Option<Session>> {
    let document: Option<String> = db
        .query_row(
            "SELECT CAST(document AS TEXT) FROM sessions WHERE id=?",
            [id],
            |row| row.get(0),
        )
        .optional()
        .map_err(io::Error::other)?;
    document
        .map(|value| serde_json::from_str(&value).map_err(io::Error::other))
        .transpose()
}

fn committed_watermark(db: &Connection) -> io::Result<i64> {
    db.query_row(
        "SELECT COALESCE(MAX(seq),0) FROM agent_record_outbox",
        [],
        |row| row.get(0),
    )
    .map_err(io::Error::other)
}

fn open_regular(path: &Path) -> io::Result<File> {
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .custom_flags((OFlag::O_NOFOLLOW | OFlag::O_NONBLOCK).bits())
        .open(path)?;
    if !file.metadata()?.is_file() {
        return Err(invalid("运行数据库与锁必须是普通文件"));
    }
    Ok(file)
}

fn empty_database_file(path: &Path) -> io::Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(info) if info.is_file() => Ok(info.len() == 0),
        Ok(_) => Err(invalid("运行数据库与锁必须是普通文件")),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(true),
        Err(err) => Err(err),
    }
}

fn has_record_files(path: &Path) -> io::Result<bool> {
    match fs::symlink_metadata(path) {
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(err) => Err(err),
        Ok(info) if !info.is_dir() => Ok(true),
        Ok(_) => {
            for entry in fs::read_dir(path)? {
                if has_record_files(&entry?.path())? {
                    return Ok(true);
                }
            }
            Ok(false)
        }
    }
}

// An empty header is an interrupted fresh initialization. Recognized legacy schemas upgrade under the lock.
fn validate_database(db: &Connection, path: &Path) -> io::Result<i64> {
    let version: i64 = db
        .pragma_query_value(None, "user_version", |row| row.get(0))
        .map_err(io::Error::other)?;
    if !(0..=SCHEMA_VERSION).contains(&version) {
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            format!("运行数据库版本 {version} 尚不能由此 Rust 构建打开"),
        ));
    }
    let integrity: String = db
        .pragma_query_value(None, "quick_check", |row| row.get(0))
        .map_err(io::Error::other)?;
    if integrity != "ok" {
        return Err(invalid("运行数据库完整性检查未通过"));
    }
    validate_objects(db, version)?;
    if version == 0 {
        return Ok(0);
    }
    let mut presence = String::from("SELECT EXISTS(SELECT 1 FROM runs)");
    if version >= 6 {
        presence.push_str(" OR EXISTS(SELECT 1 FROM agent_record_outbox) OR EXISTS(SELECT 1 FROM agent_record_cleanup)");
    }
    if version == 12 {
        presence.push_str(" OR EXISTS(SELECT 1 FROM agent_record_rebuild)");
    }
    let has_facts: bool = db
        .query_row(&presence, [], |row| row.get(0))
        .map_err(io::Error::other)?;
    if !has_facts && has_record_files(&path.with_file_name("agent-records"))? {
        return Err(invalid("运行数据库缺少事实，但历史 JSONL 记录仍在"));
    }
    Ok(version)
}

pub(super) fn validate_objects(db: &Connection, version: i64) -> io::Result<()> {
    let mut schema = db
        .prepare("SELECT type,name FROM sqlite_schema")
        .map_err(io::Error::other)?;
    let objects = schema
        .query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })
        .map_err(io::Error::other)?
        .collect::<Result<HashSet<_>, _>>()
        .map_err(io::Error::other)?;
    if version == 0 {
        return if objects.is_empty() {
            Ok(())
        } else {
            Err(invalid("运行数据库含未登记版本的数据表"))
        };
    }
    for &(kind, name) in REQUIRED_OBJECTS {
        if name.starts_with("sqlite_")
            || (version < 12 && matches!(name, "agent_record_rebuild" | "context_exclusions"))
        {
            continue;
        }
        if version < 11
            && !matches!(
                name,
                "runs" | "tasks" | "calls" | "run_events" | "runs_state"
            )
        {
            continue;
        }
        if !objects.contains(&(kind.to_owned(), name.to_owned())) {
            return Err(invalid(&format!("运行数据库缺少 {kind} {name}")));
        }
    }
    Ok(())
}
