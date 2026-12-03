use super::{
    Submission,
    runtime::{BatchRuntime, BatchTools},
    submit,
};
use crate::harness::{
    chat_worker::ChatWorker,
    model_runtime::ModelRuntime,
    reconciliation::ObservedProgress,
    sessionstore::{SessionStore, UpdateError, WorkflowWork},
    state::batch::{BatchInput, BatchLimits, BatchRejection, reject},
};
use crate::tools::Catalogs;
use elysian_agent_worker::process::{Options, Worker};
use std::{
    future::Future,
    io,
    pin::Pin,
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};
use tokio::{
    sync::{Notify, watch},
    task::JoinHandle,
    time::{Instant, sleep, sleep_until},
};
use tokio_util::{sync::CancellationToken, task::TaskTracker};

const IDLE_TIMEOUT: Duration = Duration::from_secs(60);
const RETRY: Duration = Duration::from_secs(1);

pub type DispatchPermit = Box<dyn Send>;
type GateFuture = Pin<Box<dyn Future<Output = Result<DispatchPermit, BatchRejection>> + Send>>;
pub type DispatchGate = Arc<dyn Fn() -> GateFuture + Send + Sync>;

#[derive(Clone)]
pub struct BatchService(Arc<Inner>);
struct Inner {
    store: Arc<dyn SessionStore>,
    runtime: Arc<BatchRuntime>,
    chat: Option<ChatWorker>,
    limits: BatchLimits,
    gate: DispatchGate,
    startup_block: Option<BatchRejection>,
    stop: CancellationToken,
    wake: watch::Sender<u64>,
    workspace_cleanup: Notify,
    unavailable: AtomicUsize,
    task_progress: Mutex<ObservedProgress>,
    probes: Mutex<TaskTracker>,
}

pub struct BatchPool {
    service: BatchService,
    tasks: Vec<JoinHandle<()>>,
}

impl BatchPool {
    pub(crate) fn watch_task_reconciliations(
        &mut self,
        domain: Arc<dyn crate::harness::reconciliation::DomainTasks>,
    ) {
        self.tasks
            .push(tokio::spawn(crate::harness::reconciliation::watch(
                self.service(),
                domain,
            )));
    }

    pub fn open(
        store: Arc<dyn SessionStore>,
        tools: Arc<dyn BatchTools>,
        options: Options,
        limits: BatchLimits,
        gate: DispatchGate,
    ) -> Result<Self, UpdateError> {
        Self::open_managed(store, tools, options, limits, gate, None, None)
    }

    pub(crate) fn open_managed(
        store: Arc<dyn SessionStore>,
        tools: Arc<dyn BatchTools>,
        options: Options,
        limits: BatchLimits,
        gate: DispatchGate,
        startup_block: Option<BatchRejection>,
        chat: Option<(ModelRuntime, Catalogs)>,
    ) -> Result<Self, UpdateError> {
        if !(1..=4).contains(&limits.concurrency) {
            return Err(UpdateError::NotCommitted(io::Error::new(
                io::ErrorKind::InvalidInput,
                "Agent 并发须为 1 至 4",
            )));
        }
        let runtime = BatchRuntime::open(store.clone(), tools)?;
        let (wake, _) = watch::channel(0);
        let inner = Arc::new(Inner {
            store,
            runtime,
            chat: chat.map(|(runtime, catalogs)| ChatWorker::new(runtime, catalogs)),
            limits,
            gate,
            startup_block,
            stop: CancellationToken::new(),
            wake,
            workspace_cleanup: Notify::new(),
            unavailable: AtomicUsize::new(0),
            task_progress: Mutex::default(),
            probes: Mutex::default(),
        });
        let mut tasks: Vec<_> = (0..limits.concurrency)
            .map(|_| tokio::spawn(slot(inner.clone(), options.clone())))
            .collect();
        tasks.push(tokio::spawn(retention(inner.clone())));
        if inner.chat.is_some() {
            tasks.push(tokio::spawn(promote_chat_waiters(inner.clone())));
        }
        Ok(Self {
            service: BatchService(inner),
            tasks,
        })
    }

    pub fn service(&self) -> BatchService {
        self.service.clone()
    }

    pub fn stop(&self) {
        let probes = self.service.0.probes.lock().expect("MCP 探测任务锁");
        self.service.0.stop.cancel();
        probes.close();
    }

    pub async fn close(mut self) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        self.stop();
        let probes = self
            .service
            .0
            .probes
            .lock()
            .expect("MCP 探测任务锁")
            .clone();
        probes.wait().await;
        let mut error = None;
        for slot in self.tasks.drain(..) {
            if let Err(failure) = slot.await {
                error.get_or_insert(failure);
            }
        }
        if let Some(chat) = &self.service.0.chat {
            chat.close().await?;
        }
        error.map_or(Ok(()), |error| Err(error.into()))
    }
}
impl Drop for BatchPool {
    fn drop(&mut self) {
        self.stop();
    }
}

impl BatchService {
    pub(crate) fn spawn_probe<T: Send + 'static>(
        &self,
        future: impl Future<Output = T> + Send + 'static,
    ) -> Result<JoinHandle<T>, BatchRejection> {
        let probes = self.0.probes.lock().expect("MCP 探测任务锁");
        if probes.is_closed() {
            return Err(problem("runtime-stopped", "任务运行内核已停止"));
        }
        Ok(probes.spawn(future))
    }

    pub(crate) fn set_task_progress(&self, progress: ObservedProgress) {
        *self.0.task_progress.lock().expect("任务进度锁") = progress;
    }

    pub(crate) fn project_task_progress(
        &self,
        snapshot: &mut crate::harness::state::chat_timeline::Snapshot,
    ) {
        snapshot.apply_task_progress(&self.0.task_progress.lock().expect("任务进度锁"));
    }

    pub(crate) fn run_worker_active(&self, id: &str) -> bool {
        self.0.chat.as_ref().is_some_and(|chat| chat.owns(id))
    }

    pub fn store(&self) -> &dyn SessionStore {
        &*self.0.store
    }
    pub fn limits(&self) -> BatchLimits {
        self.0.limits
    }
    pub(crate) fn shutdown(&self) -> &CancellationToken {
        &self.0.stop
    }
    pub fn worker(&self) -> &'static str {
        if self.0.stop.is_cancelled() {
            "stopped"
        } else if self.0.unavailable.load(Ordering::Acquire) == self.0.limits.concurrency {
            "unavailable"
        } else {
            "ready"
        }
    }
    pub fn storage_ready(&self) -> bool {
        !self.0.store.write_faulted() && self.0.store.replica_error().is_none()
    }
    pub fn tools_ready(&self) -> bool {
        self.0.runtime.available()
    }

    pub(crate) fn chat_ready(&self) -> Result<(), crate::harness::model::Problem> {
        let failure = if self.0.stop.is_cancelled() {
            Some(problem("runtime-stopped", "任务运行内核已停止"))
        } else if !self.storage_ready() {
            Some(problem(
                "record-storage-unavailable",
                "记录存储不可用，派发已暂停",
            ))
        } else if let Some(error) = self.0.startup_block {
            Some(error)
        } else if self.worker() != "ready" {
            Some(problem("worker-unavailable", "任务 Worker 尚未就绪"))
        } else {
            None
        };
        failure.map_or(Ok(()), |error| {
            Err(crate::harness::model::Problem::new(
                error.status,
                error.code,
                error.message,
            ))
        })
    }

    pub(crate) fn wake(&self) {
        self.0.signal();
    }

    pub(crate) async fn admit_chat_write(&self) -> Result<DispatchPermit, BatchRejection> {
        if self.0.stop.is_cancelled() {
            return Err(problem("runtime-stopped", "任务运行内核已停止"));
        }
        if !self.storage_ready() {
            return Err(problem(
                "record-storage-unavailable",
                "运行记录副本不可用，请稍后重试",
            ));
        }
        (self.0.gate)().await
    }

    pub(crate) fn readiness(&self) -> Result<(), BatchRejection> {
        if self.0.stop.is_cancelled() {
            return Err(problem("runtime-stopped", "任务运行内核已停止"));
        }
        if !self.storage_ready() {
            return Err(problem(
                "record-storage-unavailable",
                "记录存储不可用，派发已暂停",
            ));
        }
        if let Some(error) = self.0.startup_block {
            return Err(error);
        }
        if self.0.runtime.blocked() {
            return Err(problem("runtime-unavailable", "批处理派发已暂停"));
        }
        if self.worker() != "ready" {
            return Err(problem("worker-unavailable", "任务 Worker 尚未就绪"));
        }
        if !self.tools_ready() {
            return Err(problem(
                "tools-unavailable",
                "只读工具依赖的 Docker 通道不可用",
            ));
        }
        Ok(())
    }

    pub fn submit(&self, input: BatchInput) -> Result<Submission, UpdateError> {
        if self.0.stop.is_cancelled() {
            return Err(UpdateError::NotCommitted(reject(
                503,
                "runtime-stopped",
                "任务运行内核已停止",
            )));
        }
        let result = submit(
            self.store(),
            &self.0.stop,
            input,
            self.limits(),
            self.readiness(),
        );
        if let Ok(accepted) = &result
            && !accepted.duplicate
        {
            self.0.signal();
        }
        result
    }

    pub fn cancel(&self, id: &str) -> Result<Box<serde_json::value::RawValue>, UpdateError> {
        if self.0.stop.is_cancelled() {
            return Err(UpdateError::NotCommitted(reject(
                503,
                "runtime-stopped",
                "任务运行内核已停止",
            )));
        }
        let (_, run) = if let Some(chat) = &self.0.chat {
            chat.control(id, |owned| {
                self.0.runtime.cancel_with_chat(id, &self.0.stop, owned)
            })?
        } else {
            self.0.runtime.cancel(id, &self.0.stop)?
        };
        self.0.signal();
        Ok(run)
    }

    pub(crate) fn delete_session(&self, id: &str) -> Result<(), UpdateError> {
        let store = self.store();
        let cancel = &self.0.stop;
        if let Some(chat) = &self.0.chat {
            chat.delete_session(store, id, cancel)?;
        } else {
            store.update(cancel, &mut |tx| tx.delete_session(id).map(drop))?;
        }
        self.0.workspace_cleanup.notify_one();
        self.wake();
        Ok(())
    }
}

impl Inner {
    fn signal(&self) {
        self.wake
            .send_modify(|version| *version = version.wrapping_add(1));
    }
    fn dispatch_fault(&self) -> bool {
        self.runtime.blocked() || self.store.write_faulted() || self.store.replica_error().is_some()
    }
}

struct SlotReadiness<'a> {
    inner: &'a Inner,
    failed: bool,
}
impl SlotReadiness<'_> {
    fn set_failed(&mut self, failed: bool) {
        match (self.failed, failed) {
            (false, true) => {
                self.inner.unavailable.fetch_add(1, Ordering::AcqRel);
            }
            (true, false) => {
                self.inner.unavailable.fetch_sub(1, Ordering::AcqRel);
            }
            _ => {}
        }
        self.failed = failed;
    }
}
impl Drop for SlotReadiness<'_> {
    fn drop(&mut self) {
        self.set_failed(false);
    }
}

async fn slot(inner: Arc<Inner>, options: Options) {
    let mut wake = inner.wake.subscribe();
    let mut process: Option<Worker> = None;
    let mut idle = None;
    let mut retry = RETRY;
    let mut prefer_chat = false;
    let mut prefer_workflow = true;
    let mut readiness = SlotReadiness {
        inner: &inner,
        failed: false,
    };
    while !inner.stop.is_cancelled() {
        if process.as_ref().is_some_and(|worker| {
            worker.is_finished() || idle.is_some_and(|deadline| Instant::now() >= deadline)
        }) {
            let worker = process.take().expect("worker is present");
            worker.close().await;
            idle = None;
        }
        wake.borrow_and_update();
        if inner.dispatch_fault() {
            if process.is_some() {
                idle.get_or_insert_with(|| Instant::now() + IDLE_TIMEOUT);
            }
            pause(&inner.stop, RETRY).await;
            continue;
        }
        let queue = inner.clone();
        let (batch, chat, workflow) = match tokio::task::spawn_blocking(move || -> io::Result<_> {
            let batch = queue.store.has_queued_batch()?;
            let Some(worker) = &queue.chat else {
                return Ok((batch, None, None));
            };
            let chat = worker.pending(&*queue.store)?;
            let work = match queue.store.next_workflow_control()? {
                Some(id) => Some(WorkflowWork::Control(id)),
                None => queue
                    .store
                    .next_workflow_promotion(queue.limits.queue_capacity)?
                    .map(WorkflowWork::Promote),
            };
            Ok((batch, chat, work))
        })
        .await
        {
            Ok(Ok(pending)) => pending,
            _ => {
                pause(&inner.stop, RETRY).await;
                continue;
            }
        };
        if let Some(work) = workflow.filter(|_| prefer_workflow || !batch && chat.is_none()) {
            prefer_workflow = false;
            let runtime = inner.chat.as_ref().expect("workflow runtime is present");
            match runtime
                .advance_workflow(work, inner.limits, &inner.stop)
                .await
            {
                Ok(true) => inner.signal(),
                Ok(false) => {}
                Err(_) => pause(&inner.stop, RETRY).await,
            }
            continue;
        }
        prefer_workflow = true;
        if !batch && chat.is_none() && !readiness.failed {
            if let Some(worker) = &process {
                let until = *idle.get_or_insert_with(|| Instant::now() + IDLE_TIMEOUT);
                tokio::select! {
                    _=inner.stop.cancelled()=>break,
                    _=wake.changed()=>{},
                    _=worker.done()=>{},
                    _=sleep_until(until)=>{},
                }
            } else {
                tokio::select! {_=inner.stop.cancelled()=>break,_=wake.changed()=>{}}
            }
            continue;
        }

        if process.is_none() {
            match Worker::spawn(&inner.stop, options.clone()).await {
                Ok(worker) => {
                    process = Some(worker);
                    readiness.set_failed(false);
                    retry = RETRY;
                }
                Err(_) => {
                    readiness.set_failed(true);
                    pause(&inner.stop, retry).await;
                    retry = (retry * 2).min(Duration::from_secs(30));
                }
            }
            // The queue and maintenance state may have changed during the handshake.
            continue;
        }

        let worker = process.as_mut().expect("worker is present");
        if let Some(pending) = chat.filter(|_| !batch || prefer_chat) {
            prefer_chat = false;
            let chat = inner.chat.as_ref().expect("a chat is pending");
            if matches!(chat.run(worker, pending, &inner.stop).await, Ok(true)) {
                idle = None;
            } else {
                pause(&inner.stop, RETRY).await;
            }
            continue;
        }
        prefer_chat = true;
        let guard = tokio::select! {
            biased;
            _=inner.stop.cancelled()=>break,
            permit=(inner.gate)()=>permit,
        };
        let Ok(guard) = guard else {
            idle.get_or_insert_with(|| Instant::now() + IDLE_TIMEOUT);
            pause(&inner.stop, RETRY).await;
            continue;
        };
        match inner
            .runtime
            .run_next_guarded(worker, &inner.stop, guard)
            .await
        {
            Ok(Some(_)) => idle = None,
            Ok(None) => {}
            Err(_) => pause(&inner.stop, RETRY).await,
        }
    }
    if let Some(worker) = process {
        worker.close().await;
    }
}

async fn promote_chat_waiters(inner: Arc<Inner>) {
    let Some(chat) = &inner.chat else { return };
    let mut approval_check = Instant::now();
    loop {
        pause(&inner.stop, RETRY).await;
        if inner.stop.is_cancelled() {
            return;
        }
        if inner.dispatch_fault() {
            continue;
        }
        if Instant::now() >= approval_check {
            approval_check = Instant::now() + Duration::from_secs(5);
            if chat
                .expire_approvals(&inner.stop)
                .await
                .is_ok_and(|count| count > 0)
            {
                inner.signal();
            }
        }
        let store = inner.store.clone();
        let pending = tokio::task::spawn_blocking(move || store.has_chat_resource_waiters()).await;
        if let Ok(Ok(resources)) = pending
            && chat
                .promote(resources, &inner.stop)
                .await
                .is_ok_and(|count| count > 0)
        {
            inner.signal();
        }
    }
}

async fn retention(inner: Arc<Inner>) {
    let mut interval = tokio::time::interval(Duration::from_secs(3600));
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        let sweep = tokio::select! {
            biased;
            _ = inner.stop.cancelled() => return,
            _ = interval.tick() => true,
            _ = inner.workspace_cleanup.notified() => false,
        };
        if inner.dispatch_fault() {
            continue;
        }
        if !sweep {
            let (store, stop) = (inner.store.clone(), inner.stop.clone());
            let _ =
                tokio::task::spawn_blocking(move || store.clean_session_workspaces(&stop)).await;
            continue;
        }
        let read = inner.store.clone();
        let watermark = tokio::task::spawn_blocking(move || read.committed_watermark()).await;
        let Ok(Ok(watermark)) = watermark else {
            continue;
        };
        if inner
            .store
            .await_replicated(watermark, &inner.stop)
            .await
            .is_err()
        {
            continue;
        }
        let store = inner.store.clone();
        let stop = inner.stop.clone();
        let seconds = inner.limits.retention_days.saturating_mul(86400);
        let seconds = i64::try_from(seconds).unwrap_or(i64::MAX);
        let _ = tokio::task::spawn_blocking(move || {
            let now = time::OffsetDateTime::now_utc();
            let cutoff = now
                .checked_sub(time::Duration::seconds(seconds))
                .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "任务保留期无效"))?
                .format(&time::format_description::well_known::Rfc3339)
                .map_err(io::Error::other)?;
            let orphan_cutoff = (now - time::Duration::hours(24))
                .format(&time::format_description::well_known::Rfc3339)
                .map_err(io::Error::other)?;
            store
                .update(&stop, &mut |tx| {
                    tx.prune_batches(&cutoff)?;
                    tx.prune_sessions(&cutoff)?;
                    tx.prune_unbound_attachments(&orphan_cutoff)
                })
                .map_err(io::Error::other)?;
            store.clean_session_workspaces(&stop)
        })
        .await;
    }
}

async fn pause(stop: &CancellationToken, duration: Duration) {
    tokio::select! {_=stop.cancelled()=>{},_=sleep(duration)=>{}}
}

fn problem(code: &'static str, message: &'static str) -> BatchRejection {
    BatchRejection {
        status: 503,
        code,
        message,
    }
}
