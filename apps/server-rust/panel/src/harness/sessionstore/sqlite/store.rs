use super::{
    super::{
        AcceptedRequest, Attachment, CommitReceipt, DispatchRecords, EnvironmentRevision, FactPage,
        PendingChat, ReadInterrupted, ReadView, ReplicaError, RunQuery, SessionStore, Transaction,
        UpdateError, WorkflowPromotion,
    },
    approvals, attachments, batch, chat, chat_context, dispatch, history, invalid, migrations,
    model_requests, open_readonly, path_with_suffix, reconciliation,
    replica::{Replica, recover_rebuilds},
    resource_rules, revocations, session_cleanup, skill_loading, tasks, timeline, tool_execution,
};
use crate::harness::state::{
    MessageAttachment, Session,
    batch::{BatchLimits, QueuedBatch},
    batch_execution::{BatchCall, BatchEvent, BatchSnapshot, Failure},
    chat::{QueuedChat, WorkerExit},
    chat_context::InferenceFacts,
    chat_input::{AnswerInput, AnswerReceipt},
    chat_timeline::Snapshot,
    model_request::{ModelCorrection, ModelEvent, ModelRequest},
    tool_execution::{
        ExecutedTool, ReadRetry, ToolOutcome, ToolPreparation, ToolRequest, ToolStart,
    },
};
use crate::harness::workspace::{Store as Workspaces, Version as WorkspaceVersion};
use elysian_go_compat::escape_json_for_go;
use nix::fcntl::{Flock, FlockArg, OFlag};
use rusqlite::{Connection, ErrorCode, OpenFlags, OptionalExtension, TransactionBehavior, params};
use serde_json::value::RawValue;
use std::{
    collections::HashSet,
    fs::{self, File, OpenOptions},
    future::Future,
    io,
    os::unix::fs::{DirBuilderExt, OpenOptionsExt},
    path::{Path, PathBuf},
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
    reader: Mutex<Option<Connection>>,
    db: Arc<Database>,
    path: PathBuf,
    workspaces: Workspaces,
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
            reader: Mutex::new(None),
            db,
            workspaces: Workspaces::new(path.with_file_name("agent-workspaces")),
            path,
        })
    }

    fn open_reader(&self) -> io::Result<Connection> {
        let db = Connection::open_with_flags(
            &self.path,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NOFOLLOW,
        )
        .map_err(io::Error::other)?;
        db.busy_timeout(Duration::from_secs(5))
            .map_err(io::Error::other)?;
        db.pragma_update(None, "foreign_keys", true)
            .map_err(io::Error::other)?;
        db.pragma_update(None, "synchronous", "FULL")
            .map_err(io::Error::other)?;
        Ok(db)
    }

    fn read<T>(&self, read: impl Fn(&Connection) -> io::Result<T>) -> io::Result<T> {
        let mut reader = self
            .reader
            .lock()
            .map_err(|_| io::Error::other("运行存储读取已中断"))?;
        for _ in 0..2 {
            if reader.is_none() {
                *reader = Some(self.open_reader()?);
            }
            let db = reader.as_mut().expect("read connection opened");
            let result = (|| {
                let tx = db.transaction().map_err(io::Error::other)?;
                let value = read(&tx)?;
                tx.commit().map_err(io::Error::other)?;
                Ok(value)
            })();
            if !matches!(&result, Err(error) if sqlite_interrupted(error)) {
                return result;
            }
            // The query results and read transaction have dropped before reopening.
            reader.take();
        }
        Err(io::Error::other(ReadInterrupted))
    }

    fn write(
        &self,
        cancel: &CancellationToken,
        update: impl FnOnce(&Connection) -> io::Result<()>,
    ) -> Result<CommitReceipt, UpdateError> {
        use UpdateError::{CommitUnknown, NotCommitted};
        let check_cancel = || {
            if cancel.is_cancelled() {
                Err(io::Error::new(
                    io::ErrorKind::Interrupted,
                    "运行记录提交已取消",
                ))
            } else {
                Ok(())
            }
        };
        check_cancel().map_err(NotCommitted)?;
        let mut db = self.db.connection().map_err(NotCommitted)?;
        check_cancel().map_err(NotCommitted)?;
        // Reserve the writer before reading decisions that the same transaction applies.
        let tx = db
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|error| {
                self.db.write_faulted.store(true, Ordering::Release);
                NotCommitted(io::Error::other(error))
            })?;
        let result = check_cancel()
            .and_then(|()| update(&tx))
            .and_then(|()| committed_watermark(&tx));
        let watermark = match result {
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

fn sqlite_interrupted(error: &io::Error) -> bool {
    error
        .get_ref()
        .and_then(|cause| cause.downcast_ref::<rusqlite::Error>())
        .is_some_and(|cause| cause.sqlite_error_code() == Some(ErrorCode::OperationInterrupted))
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
    fn resource_rules(&self) -> io::Result<Vec<Box<RawValue>>> {
        self.read(|db| SqliteTransaction(db).resource_rules())
    }
    fn resource_rule(&self, id: &str, revision: i64) -> io::Result<Box<RawValue>> {
        self.read(|db| SqliteTransaction(db).resource_rule(id, revision))
    }
    fn workspace_current(
        &self,
        task: &str,
        require_idle: bool,
    ) -> io::Result<(Option<WorkspaceVersion>, bool)> {
        self.read(|db| SqliteTransaction(db).workspace_current(task, require_idle))
    }
    fn inference_facts(&self, run_id: &str) -> io::Result<InferenceFacts> {
        self.read(|db| SqliteTransaction(db).inference_facts(run_id))
    }
    fn workflow_output_facts(&self, run: &str, response: &str) -> io::Result<InferenceFacts> {
        self.read(|db| SqliteTransaction(db).workflow_output_facts(run, response))
    }
    fn final_memory_facts(&self, run: &str, source: &str) -> io::Result<Option<InferenceFacts>> {
        self.read(|db| SqliteTransaction(db).final_memory_facts(run, source))
    }
    fn task_details(&self, id: &str) -> io::Result<Box<RawValue>> {
        self.read(|db| SqliteTransaction(db).task_details(id))
    }
    fn list_tasks(&self, session_id: &str, cursor: i64, limit: i64) -> io::Result<FactPage> {
        self.read(|db| SqliteTransaction(db).list_tasks(session_id, cursor, limit))
    }
    fn task_memory(&self, id: &str, revision: i64) -> io::Result<Box<RawValue>> {
        self.read(|db| SqliteTransaction(db).task_memory(id, revision))
    }
    fn task(&self, id: &str) -> io::Result<Option<Box<RawValue>>> {
        self.read(|db| SqliteTransaction(db).task(id))
    }
    fn list_runs(&self, query: &RunQuery) -> io::Result<FactPage> {
        self.read(|db| SqliteTransaction(db).list_runs(query))
    }
    fn run_with_task(&self, id: &str) -> io::Result<Option<Box<RawValue>>> {
        self.read(|db| SqliteTransaction(db).run_with_task(id))
    }
    fn queued_count(&self) -> io::Result<usize> {
        self.read(|db| SqliteTransaction(db).queued_count())
    }
    fn has_queued_batch(&self) -> io::Result<bool> {
        self.read(|db| SqliteTransaction(db).has_queued_batch())
    }
    fn queued_chats(&self) -> io::Result<Vec<PendingChat>> {
        self.read(|db| SqliteTransaction(db).queued_chats())
    }
    fn queued_workflow_models(&self) -> io::Result<Vec<PendingChat>> {
        self.read(|db| SqliteTransaction(db).queued_workflow_models())
    }
    fn workflow_model_active(&self, run: &str, dispatch: bool) -> io::Result<bool> {
        self.read(|db| SqliteTransaction(db).workflow_model_active(run, dispatch))
    }
    fn queued_workflow_operations(&self) -> io::Result<Vec<(ToolRequest, String)>> {
        self.read(|db| SqliteTransaction(db).queued_workflow_operations())
    }
    fn next_workflow_control(&self) -> io::Result<Option<String>> {
        self.read(|db| SqliteTransaction(db).next_workflow_control())
    }
    fn next_workflow_promotion(&self, capacity: usize) -> io::Result<Option<WorkflowPromotion>> {
        self.read(|db| SqliteTransaction(db).next_workflow_promotion(capacity))
    }
    fn has_chat_resource_waiters(&self) -> io::Result<bool> {
        self.read(|db| SqliteTransaction(db).has_chat_resource_waiters())
    }
    fn due_continuous_chat_waiters(&self, at: &str) -> io::Result<Vec<PendingChat>> {
        self.read(|db| SqliteTransaction(db).due_continuous_chat_waiters(at))
    }

    fn accepted_request(&self, id: &str) -> io::Result<Option<AcceptedRequest>> {
        self.read(|db| SqliteTransaction(db).accepted_request(id))
    }

    fn session(&self, id: &str) -> io::Result<Option<Session>> {
        self.read(|db| SqliteTransaction(db).session(id))
    }
    fn environment(&self, id: &str) -> io::Result<Option<EnvironmentRevision>> {
        self.read(|db| SqliteTransaction(db).environment(id))
    }

    fn list_sessions(
        &self,
        order: &crate::harness::state::SessionOrder,
        limit: i64,
    ) -> io::Result<FactPage> {
        self.read(|db| SqliteTransaction(db).list_sessions(order, limit))
    }

    fn session_messages(&self, id: &str, after: i64, limit: i64) -> io::Result<FactPage> {
        self.read(|db| SqliteTransaction(db).session_messages(id, after, limit))
    }

    fn run(&self, id: &str) -> io::Result<Option<Box<RawValue>>> {
        self.read(|db| SqliteTransaction(db).run(id))
    }

    fn chat_snapshot(&self, id: &str) -> io::Result<Snapshot> {
        self.read(|db| SqliteTransaction(db).chat_snapshot(id))
    }

    fn run_operations(&self, id: &str) -> io::Result<Vec<Box<RawValue>>> {
        self.read(|db| SqliteTransaction(db).run_operations(id))
    }

    fn dispatch_records(&self, operation: &str) -> io::Result<Option<DispatchRecords>> {
        self.read(|db| SqliteTransaction(db).dispatch_records(operation))
    }

    fn approvals(&self, workflow: &str, run: &str) -> io::Result<Vec<Box<RawValue>>> {
        self.read(|db| SqliteTransaction(db).approvals(workflow, run))
    }

    fn dispatch_is_active(&self, operation: &str, dispatch: &str) -> io::Result<bool> {
        self.read(|db| SqliteTransaction(db).dispatch_is_active(operation, dispatch))
    }
    fn verify_runtime_preparation(&self, operation: &RawValue, at: &str) -> io::Result<()> {
        self.read(|db| SqliteTransaction(db).verify_runtime_preparation(operation, at))
    }

    fn run_context_items(&self, id: &str) -> io::Result<Vec<Box<RawValue>>> {
        self.read(|db| SqliteTransaction(db).run_context_items(id))
    }

    fn skill_revoked(&self, id: &str, revision: i64) -> io::Result<bool> {
        self.read(|db| SqliteTransaction(db).skill_revoked(id, revision))
    }

    fn mcp_revoked(&self, id: &str, revision: i64) -> io::Result<bool> {
        self.read(|db| SqliteTransaction(db).mcp_revoked(id, revision))
    }

    fn grant_revoked(&self, id: &str, revision: i64) -> io::Result<bool> {
        self.read(|db| SqliteTransaction(db).grant_revoked(id, revision))
    }

    fn skill_loads(&self, run_id: &str) -> io::Result<Vec<crate::harness::skill_loading::Loaded>> {
        self.read(|db| SqliteTransaction(db).skill_loads(run_id))
    }

    fn capability_revocations(
        &self,
        kind: &str,
        id: &str,
        after: &str,
        limit: i64,
    ) -> io::Result<FactPage> {
        self.read(|db| SqliteTransaction(db).capability_revocations(kind, id, after, limit))
    }

    fn execution_barriers(&self, workflow_id: &str) -> io::Result<Vec<Box<RawValue>>> {
        self.read(|db| SqliteTransaction(db).execution_barriers(workflow_id))
    }

    fn resource_leases(&self) -> io::Result<Vec<Box<RawValue>>> {
        self.read(|db| SqliteTransaction(db).resource_leases())
    }

    fn mcp_probe_request(&self, id: &str) -> io::Result<Box<RawValue>> {
        self.read(|db| SqliteTransaction(db).mcp_probe_request(id))
    }
    fn find_mcp_probe_request(
        &self,
        server: &str,
        revision: i32,
        request: &str,
    ) -> io::Result<Option<Box<RawValue>>> {
        self.read(|db| SqliteTransaction(db).find_mcp_probe_request(server, revision, request))
    }

    fn verify_mcp_probe(&self, lease: &str, server: &str, revision: i32) -> io::Result<()> {
        self.read(|db| SqliteTransaction(db).verify_mcp_probe(lease, server, revision))
    }

    fn attachment(&self, id: &str) -> io::Result<Option<Attachment>> {
        self.read(|db| SqliteTransaction(db).attachment(id))
    }

    fn run_events(&self, id: &str, after: &str, limit: i64) -> io::Result<FactPage> {
        self.read(|db| SqliteTransaction(db).run_events(id, after, limit))
    }

    fn run_calls(&self, id: &str, from: &str, limit: i64) -> io::Result<FactPage> {
        self.read(|db| SqliteTransaction(db).run_calls(id, from, limit))
    }

    fn model_requests(&self, id: &str, from: &str, limit: i64) -> io::Result<FactPage> {
        self.read(|db| SqliteTransaction(db).model_requests(id, from, limit))
    }

    fn model_request(&self, run_id: &str, id: &str) -> io::Result<Option<ModelRequest>> {
        self.read(|db| SqliteTransaction(db).model_request(run_id, id))
    }
}

impl SessionStore for SqliteStore {
    fn workspace_files(&self) -> &Workspaces {
        &self.workspaces
    }

    fn advance_workflow_composite(
        &self,
        id: &str,
        at: &str,
        cancel: &CancellationToken,
    ) -> Result<Option<CommitReceipt>, UpdateError> {
        use super::workflow_recovery::composite::{Prepared, plan};
        use UpdateError::NotCommitted;

        let check_writable = || {
            if self.write_faulted() {
                return Err(io::Error::other("运行状态写入失败，已停止派发任务"));
            }
            if cancel.is_cancelled() {
                return Err(io::Error::new(
                    io::ErrorKind::Interrupted,
                    "工作流推进已取消",
                ));
            }
            Ok(())
        };
        check_writable().map_err(NotCommitted)?;
        let initial = {
            let db = self.db.connection().map_err(NotCommitted)?;
            plan(&db, id).map_err(NotCommitted)?
        };
        let Some(initial) = initial else {
            return Ok(None);
        };
        let mut prepared = Prepared::default();
        let discard = |candidate: &Prepared| {
            if let Err(error) = candidate.discard(&self.workspaces) {
                eprintln!("工作流候选工作区清理未完成：{error}");
            }
        };
        if let Err(error) = initial.prepare(&self.workspaces, cancel, &mut prepared)
            && !prepared.reject(&error)
        {
            discard(&prepared);
            return Err(NotCommitted(error));
        }

        let mut advanced = false;
        let mut adopted = false;
        let receipt = self.write(cancel, |db| {
            check_writable()?;
            if let Some(fresh) = plan(db, id)?.filter(|fresh| initial.matches(fresh)) {
                adopted = fresh.apply(db, &prepared, at)?;
                advanced = true;
            }
            Ok(())
        });
        if matches!(receipt, Err(NotCommitted(_))) || (receipt.is_ok() && !adopted) {
            discard(&prepared);
        }
        receipt.map(|receipt| advanced.then_some(receipt))
    }

    fn clean_session_workspaces(&self, cancel: &CancellationToken) -> io::Result<()> {
        let db = self.db.connection()?;
        session_cleanup::clean_workspaces(&db, self.workspaces.path(), cancel)
    }

    fn barrier_run(&self, id: &str) -> io::Result<Option<String>> {
        self.db
            .connection()?
            .query_row(
                "SELECT run_id FROM execution_barriers WHERE id=?",
                [id],
                |row| row.get(0),
            )
            .optional()
            .map_err(io::Error::other)
    }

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
        reconciliation::pending(&*self.db.connection()?)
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
    fn resource_rules(&self) -> io::Result<Vec<Box<RawValue>>> {
        resource_rules::list(self.0)
    }
    fn resource_rule(&self, id: &str, revision: i64) -> io::Result<Box<RawValue>> {
        resource_rules::read(self.0, id, revision)
    }
    fn workspace_current(
        &self,
        task: &str,
        require_idle: bool,
    ) -> io::Result<(Option<WorkspaceVersion>, bool)> {
        super::workspace::current(self.0, task, require_idle)
    }
    fn inference_facts(&self, run_id: &str) -> io::Result<InferenceFacts> {
        chat_context::read(self.0, run_id)
    }
    fn workflow_output_facts(&self, run: &str, response: &str) -> io::Result<InferenceFacts> {
        chat_context::read_output(self.0, run, response)
    }
    fn final_memory_facts(&self, run: &str, source: &str) -> io::Result<Option<InferenceFacts>> {
        chat_context::read_final_memory(self.0, run, source)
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
    fn queued_workflow_models(&self) -> io::Result<Vec<PendingChat>> {
        super::workflow_recovery::operation::pending_models(self.0)
    }
    fn workflow_model_active(&self, run: &str, dispatch: bool) -> io::Result<bool> {
        super::workflow_recovery::operation::model_binding(self.0, run, "running", !dispatch)
            .map(|binding| binding.is_some())
    }
    fn queued_workflow_operations(&self) -> io::Result<Vec<(ToolRequest, String)>> {
        super::workflow_recovery::operation::pending(self.0)
    }
    fn next_workflow_control(&self) -> io::Result<Option<String>> {
        super::workflow_recovery::control::next(self.0)
    }
    fn next_workflow_promotion(&self, capacity: usize) -> io::Result<Option<WorkflowPromotion>> {
        super::workflow_recovery::scheduler::next(self.0, capacity)
    }
    fn has_chat_resource_waiters(&self) -> io::Result<bool> {
        chat::has_resource_waiters(self.0)
    }
    fn due_continuous_chat_waiters(&self, at: &str) -> io::Result<Vec<PendingChat>> {
        chat::due_waiters(self.0, at)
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

    fn dispatch_is_active(&self, operation: &str, dispatch: &str) -> io::Result<bool> {
        dispatch::active(self.0, operation, dispatch)
    }
    fn verify_runtime_preparation(&self, operation: &RawValue, at: &str) -> io::Result<()> {
        tool_execution::verify_runtime_preparation(self.0, operation, at)
    }

    fn run_context_items(&self, id: &str) -> io::Result<Vec<Box<RawValue>>> {
        history::context_items(self.0, id)
    }

    fn skill_revoked(&self, id: &str, revision: i64) -> io::Result<bool> {
        revocations::contains(self.0, "skill", id, revision)
    }

    fn mcp_revoked(&self, id: &str, revision: i64) -> io::Result<bool> {
        revocations::contains(self.0, "mcp", id, revision)
    }

    fn grant_revoked(&self, id: &str, revision: i64) -> io::Result<bool> {
        revocations::contains(self.0, "grant", id, revision)
    }

    fn skill_loads(&self, run_id: &str) -> io::Result<Vec<crate::harness::skill_loading::Loaded>> {
        skill_loading::history(self.0, run_id)
    }

    fn capability_revocations(
        &self,
        kind: &str,
        id: &str,
        after: &str,
        limit: i64,
    ) -> io::Result<FactPage> {
        revocations::page(self.0, kind, id, after, limit)
    }

    fn execution_barriers(&self, workflow_id: &str) -> io::Result<Vec<Box<RawValue>>> {
        history::execution_barriers(self.0, workflow_id)
    }

    fn resource_leases(&self) -> io::Result<Vec<Box<RawValue>>> {
        super::mcp::leases(self.0)
    }

    fn mcp_probe_request(&self, id: &str) -> io::Result<Box<RawValue>> {
        super::mcp::request(self.0, id)
    }
    fn find_mcp_probe_request(
        &self,
        server: &str,
        revision: i32,
        request: &str,
    ) -> io::Result<Option<Box<RawValue>>> {
        super::mcp::access::find(self.0, server, revision, request)
    }

    fn verify_mcp_probe(&self, lease: &str, server: &str, revision: i32) -> io::Result<()> {
        super::mcp::verify_probe(self.0, lease, server, revision)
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
    fn put_resource_rule(
        &mut self,
        id: Option<&str>,
        expected: i64,
        input: &crate::harness::resource_rules::Input,
        at: &str,
    ) -> io::Result<Box<RawValue>> {
        resource_rules::put(self.0, id, expected, input, at)
    }
    fn commit_workspace(
        &mut self,
        version: &WorkspaceVersion,
        require_idle: bool,
    ) -> io::Result<()> {
        super::workspace::commit(self.0, version, require_idle)
    }

    fn queue_orphan_workspace(&mut self, task: &str) -> io::Result<()> {
        super::workspace::queue_orphan(self.0, task)
    }

    fn create_mcp_probe_request(
        &mut self,
        proposal: serde_json::Value,
    ) -> io::Result<Box<RawValue>> {
        super::mcp::access::create(self.0, proposal)
    }
    fn update_mcp_probe_request(
        &mut self,
        id: &str,
        action: crate::harness::sessionstore::ProbeUpdate,
        at: &str,
    ) -> io::Result<(Box<RawValue>, bool)> {
        super::mcp::access::update(self.0, id, action, at)
    }
    fn begin_mcp_probe(
        &mut self,
        lease: &str,
        server: &str,
        revision: i32,
        at: &str,
    ) -> io::Result<()> {
        super::mcp::begin_probe(self.0, lease, server, revision, at)
    }

    fn finish_mcp_probe(
        &mut self,
        lease: &str,
        server: &str,
        revision: i32,
        unknown: bool,
        at: &str,
    ) -> io::Result<bool> {
        super::mcp::finish_probe(self.0, lease, server, revision, unknown, at)
    }

    fn cancel_mcp_probe_request(
        &mut self,
        id: &str,
        request_id: &str,
        at: &str,
    ) -> io::Result<Box<RawValue>> {
        super::mcp::cancel_request(self.0, id, request_id, at)
    }

    fn revoke_capability(
        &mut self,
        kind: &str,
        id: &str,
        revision: i64,
        reason: &str,
        at: &str,
    ) -> io::Result<()> {
        revocations::record(self.0, kind, id, revision, reason, at)
    }

    fn reconcile_probe_lease(
        &mut self,
        lease: &str,
        evidence: &str,
        decision: &str,
        at: &str,
    ) -> io::Result<Box<RawValue>> {
        super::mcp::reconcile_probe(self.0, lease, evidence, decision, at)
    }
    fn begin_reconciliation(
        &mut self,
        id: &str,
        decision: &str,
        evidence: &str,
        observed_run: Option<&str>,
        worker_active: bool,
    ) -> io::Result<crate::harness::reconciliation::Review> {
        reconciliation::begin(self.0, id, decision, evidence, observed_run, worker_active)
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
    fn step_workflow_control(&mut self, id: &str, at: &str) -> io::Result<bool> {
        super::workflow_recovery::control::step(self.0, id, at)
    }
    fn promote_workflow(
        &mut self,
        job: &WorkflowPromotion,
        limits: BatchLimits,
        at: &str,
    ) -> io::Result<bool> {
        super::workflow_recovery::scheduler::promote(self.0, job, limits, at)
    }
    fn claim_chat(&mut self, id: &str, snapshot: &str, at: &str) -> io::Result<bool> {
        if chat::claim(self.0, id, snapshot, at)? {
            return Ok(true);
        }
        super::workflow_recovery::operation::claim(self.0, id, snapshot, at)
    }
    fn recover_at_start(&mut self, at: &str, maintenance_fence: bool) -> io::Result<()> {
        chat::recover_at_start(self.0, at, maintenance_fence)?;
        super::workflow_recovery::recover(self.0, at, maintenance_fence)
    }
    fn complete_chat(&mut self, id: &str, response_id: &str, at: &str) -> io::Result<()> {
        chat::complete(self.0, id, response_id, at)
    }
    fn complete_workflow_model(
        &mut self,
        id: &str,
        answer: &str,
        output: &str,
        at: &str,
    ) -> io::Result<()> {
        super::workflow_recovery::operation::complete_agent(self.0, id, answer, output, at)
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
    fn settle_workflow_time(&mut self, id: &str, elapsed: i64, at: &str) -> io::Result<()> {
        super::workflow_recovery::operation::settle_time(self.0, id, elapsed, at)
    }
    fn resume_continuous_chat(&mut self, id: &str, digest: &str, at: &str) -> io::Result<bool> {
        chat::resume_waiter(self.0, id, digest, at)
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
    fn write_model_event(&mut self, event: &ModelEvent, record: &ModelRequest) -> io::Result<bool> {
        model_requests::write(self.0, event, record)
    }
    fn observe_model_recovery(
        &mut self,
        record: &ModelRequest,
        retry: Option<i64>,
    ) -> io::Result<ModelCorrection> {
        chat::protocol::observe(self.0, record, retry)
    }
    fn prepare_failure_summary(
        &mut self,
        id: &str,
        failure: &crate::harness::state::batch_execution::Failure,
    ) -> io::Result<Option<String>> {
        super::retirement_report::prepare_summary(self.0, id, failure)
    }
    fn save_failure_analysis(&mut self, record: &ModelRequest) -> io::Result<()> {
        super::retirement_report::save_analysis(self.0, record)
    }
    fn save_tool_diagnosis(
        &mut self,
        id: &str,
        sequence: &str,
        at: &str,
        diagnosis: Option<&crate::harness::state::model_request::RunDiagnosis>,
    ) -> io::Result<()> {
        chat::diagnosis::save(self.0, id, sequence, at, diagnosis)
    }
    fn save_memory_checkpoint(
        &mut self,
        record: &ModelRequest,
        coverage: crate::harness::state::chat::MemoryCursor,
    ) -> io::Result<bool> {
        chat::save_memory_checkpoint(self.0, record, coverage)
    }
    fn decide_approval(&mut self, id: &str, decision: &str, at: &str) -> io::Result<Box<RawValue>> {
        approvals::decide(self.0, id, decision, at)
    }
    fn decide_access(
        &mut self,
        id: &str,
        decision: &crate::harness::state::tool_execution::AccessDecision,
        at: &str,
    ) -> io::Result<Box<RawValue>> {
        approvals::decide_access(self.0, id, decision, at)
    }
    fn expire_approvals(&mut self, at: &str) -> io::Result<usize> {
        approvals::expire(self.0, at)
    }
    fn start_tool(
        &mut self,
        request: &ToolRequest,
        prepared: Option<&ToolPreparation>,
        at: &str,
    ) -> io::Result<ToolStart> {
        tool_execution::start(self.0, request, prepared, at)
    }
    fn promote_tool_waiters(&mut self, at: &str) -> io::Result<usize> {
        tool_execution::promote(self.0, at)
    }
    fn report_runtime_preparation(
        &mut self,
        operation: &RawValue,
        progress: elysian_execution::engine::runtime::Progress,
        at: &str,
    ) -> io::Result<()> {
        tool_execution::report_runtime_preparation(self.0, operation, progress, at)
    }
    fn runtime_preparation_failed(
        &mut self,
        operation: &RawValue,
        failure: elysian_execution::engine::runtime::Error,
        at: &str,
    ) -> io::Result<()> {
        tool_execution::runtime_preparation_failed(self.0, operation, failure, at)
    }
    fn finish_tool(
        &mut self,
        operation: &RawValue,
        outcome: &ToolOutcome,
        at: &str,
    ) -> io::Result<ExecutedTool> {
        tool_execution::finish(self.0, operation, outcome, at)
    }
    fn record_read_failure(
        &mut self,
        operation: &RawValue,
        failure: &Failure,
        cancelled: bool,
        at: &str,
    ) -> io::Result<ReadRetry> {
        tool_execution::record_read_failure(self.0, operation, failure, cancelled, at)
    }
    fn prune_batches(&mut self, cutoff: &str) -> io::Result<()> {
        batch::prune(self.0, cutoff)
    }

    fn prune_sessions(&mut self, cutoff: &str) -> io::Result<()> {
        session_cleanup::prune(self.0, cutoff)
    }

    fn delete_session(&mut self, id: &str) -> io::Result<Vec<String>> {
        session_cleanup::delete(self.0, id)
    }

    fn claim_session_task_cleanup(
        &mut self,
        now: &str,
        retry_at: &str,
    ) -> io::Result<Vec<(String, crate::task_records::Reference)>> {
        session_cleanup::claim(self.0, now, retry_at)
    }

    fn complete_session_task_cleanup(&mut self, id: &str, retry_at: &str) -> io::Result<()> {
        self.0
            .execute(
                "DELETE FROM session_task_cleanup WHERE id=?1 AND retry_at=?2",
                params![id, retry_at],
            )
            .map_err(io::Error::other)?;
        Ok(())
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

    fn insert_environment(
        &mut self,
        id: &str,
        revision: i64,
        document: &RawValue,
    ) -> io::Result<()> {
        self.0
            .execute(
                "INSERT INTO environments(session_id,revision,document) VALUES(?,?,?)",
                params![id, revision, document.get()],
            )
            .map_err(io::Error::other)?;
        Ok(())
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

#[cfg(test)]
mod read_tests {
    use super::*;
    use std::cell::Cell;

    struct Fixture(PathBuf);

    impl Fixture {
        fn new() -> Self {
            Self(std::env::temp_dir().join(crate::harness::state::random_id().unwrap()))
        }

        fn open(&self) -> SqliteStore {
            SqliteStore::open(&self.0.join("runs.sqlite")).unwrap()
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            fs::remove_dir_all(&self.0).unwrap();
        }
    }

    fn interrupted() -> io::Error {
        io::Error::other(rusqlite::Error::SqliteFailure(
            rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_INTERRUPT),
            None,
        ))
    }

    #[test]
    fn update_reserves_the_write_lock_before_reading() {
        let fixture = Fixture::new();
        let store = fixture.open();
        let external = Connection::open(&store.path).unwrap();
        external.busy_timeout(Duration::ZERO).unwrap();
        store
            .write(&CancellationToken::new(), |db| {
                let count: i64 = db
                    .query_row("SELECT COUNT(*) FROM runs", [], |row| row.get(0))
                    .map_err(io::Error::other)?;
                assert_eq!(count, 0);
                assert_eq!(
                    external
                        .execute("DELETE FROM resource_leases", [])
                        .unwrap_err()
                        .sqlite_error_code(),
                    Some(ErrorCode::DatabaseBusy)
                );
                db.execute("DELETE FROM resource_leases", [])
                    .map(|_| ())
                    .map_err(io::Error::other)
            })
            .unwrap();
        assert!(!store.write_faulted());
    }

    #[test]
    fn interrupted_read_reopens_the_connection_with_its_read_pragmas() {
        let fixture = Fixture::new();
        let store = fixture.open();
        assert_eq!(store.queued_count().unwrap(), 0);
        store
            .reader
            .lock()
            .unwrap()
            .as_mut()
            .unwrap()
            .progress_handler(1, Some(|| true))
            .unwrap();
        assert_eq!(store.queued_count().unwrap(), 0);
        store
            .read(|db| {
                assert!(db.is_readonly("main").map_err(io::Error::other)?);
                for (pragma, expected) in [
                    ("foreign_keys", 1),
                    ("synchronous", 2),
                    ("busy_timeout", 5000),
                ] {
                    let actual: i64 = db
                        .pragma_query_value(None, pragma, |row| row.get(0))
                        .map_err(io::Error::other)?;
                    assert_eq!(actual, expected);
                }
                Ok(())
            })
            .unwrap();
        assert!(!store.write_faulted());
    }

    #[test]
    fn interrupted_reads_retry_once_and_never_clear_a_write_fault() {
        let fixture = Fixture::new();
        let store = fixture.open();
        let tries = Cell::new(0);
        assert!(matches!(
            store.write(&CancellationToken::new(), |_| {
                tries.set(tries.get() + 1);
                Err(interrupted())
            }),
            Err(UpdateError::NotCommitted(_))
        ));
        assert_eq!(tries.replace(0), 1);
        assert!(store.write_faulted());
        let error = store
            .read::<()>(|_| {
                tries.set(tries.get() + 1);
                Err(interrupted())
            })
            .unwrap_err();
        assert!(error.get_ref().unwrap().is::<ReadInterrupted>());
        assert_eq!(tries.get(), 2);
        assert!(store.reader.lock().unwrap().is_none());
        assert_eq!(store.queued_count().unwrap(), 0);
        assert!(store.write_faulted());
    }
}
