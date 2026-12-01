use crate::harness::{
    sessionstore::{CommitReceipt, SessionStore, Transaction, UpdateError},
    state::batch::reject,
    state::batch_execution::{BatchCall, BatchRun, Failure, project},
    state::{random_id, stamp},
};
use elysian_agent_worker::{
    process::{Worker, WorkerError},
    protocol::Step,
};
use serde_json::{json, value::RawValue};
use std::{
    collections::HashMap,
    future::Future,
    io,
    pin::Pin,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};
use tokio::time::{Instant as AsyncInstant, sleep_until, timeout, timeout_at};
use tokio_util::sync::CancellationToken;

/// This receipt binds one persisted tool intent to the injected read-only tool service.
pub struct ToolIntent {
    pub call_id: String,
    pub run_id: String,
    pub tool: String,
}

pub type ToolResult = Result<Box<RawValue>, Failure>;
pub type ToolFuture = Pin<Box<dyn Future<Output = ToolResult> + Send + 'static>>;

pub trait BatchTools: Send + Sync {
    fn available(&self) -> bool;
    fn execute(&self, intent: ToolIntent, cancel: CancellationToken) -> ToolFuture;
}

pub struct BatchRuntime {
    store: Arc<dyn SessionStore>,
    tools: Arc<dyn BatchTools>,
    active: Mutex<HashMap<String, CancellationToken>>,
    blocked: AtomicBool,
}

#[derive(Default)]
struct Execution {
    callback: tokio::sync::Mutex<()>,
    failure: Mutex<Option<Failure>>,
    unresponsive: AtomicBool,
}

impl BatchRuntime {
    /// Recover before admitting Worker slots. The owning process holds the store lock.
    pub fn open(
        store: Arc<dyn SessionStore>,
        tools: Arc<dyn BatchTools>,
    ) -> Result<Arc<Self>, UpdateError> {
        store.update(&CancellationToken::new(), &mut |tx| {
            for snapshot in tx.running_batches()? {
                let run = snapshot.run;
                let at = stamp()?;
                tx.interrupt_batch_calls(&run.id, &at)?;
                let failure = Failure::new("panel-restarted", "面板重启中断了运行，未自动重跑");
                tx.write_batch_event(&run.finished(
                    "interrupted",
                    "panel-restarted",
                    Some(failure),
                    Duration::ZERO,
                    &at,
                )?)?;
            }
            Ok(())
        })?;
        Ok(Arc::new(Self {
            store,
            tools,
            active: Mutex::default(),
            blocked: AtomicBool::new(false),
        }))
    }

    pub fn cancel(
        &self,
        id: &str,
        cancel: &CancellationToken,
    ) -> Result<(CommitReceipt, Box<RawValue>), UpdateError> {
        self.cancel_with_chat(id, cancel, false)
    }

    pub(super) fn cancel_with_chat(
        &self,
        id: &str,
        cancel: &CancellationToken,
        chat_owned: bool,
    ) -> Result<(CommitReceipt, Box<RawValue>), UpdateError> {
        let active = self.active.lock().expect("批处理运行锁");
        let mut result = None;
        let receipt = self.store.update(cancel, &mut |tx| {
            if let Some(record) = tx.batch(id)? {
                let run = record.run;
                if matches!(run.status.as_str(), "queued" | "running")
                    && run.cancel_requested_at.is_empty()
                {
                    let at = stamp()?;
                    let queued = run.status == "queued";
                    let changes = if queued {
                        json!({"cancelRequestedAt":at,"status":"cancelled","endReason":"cancelled","endedAt":at})
                    } else {
                        json!({"cancelRequestedAt":at})
                    };
                    tx.write_batch_event(&run.event(
                        "run/cancel-requested", &at, None, None, changes,
                    )?)?;
                    if queued {
                        let run = load_run(tx, id)?;
                        tx.write_batch_event(&run.event("run/cancelled", &at, None, None, json!({}))?)?;
                    }
                }
            } else if chat_owned {
                tx.request_running_chat_cancel(id, &stamp()?)?;
            } else {
                tx.cancel_chat(id, &stamp()?)?;
            }
            result = Some(
                tx.run_with_task(id)?
                    .ok_or_else(|| reject(404, "not-found", "运行记录不存在"))?,
            );
            Ok(())
        })?;
        if let Some(token) = active.get(id) {
            token.cancel();
        }
        Ok((receipt, result.expect("取消事务带回运行快照")))
    }

    pub(super) fn available(&self) -> bool {
        self.tools.available()
    }
    pub(super) fn blocked(&self) -> bool {
        self.blocked.load(Ordering::Acquire)
    }

    /// A slot owns its Worker and calls this sequentially. Claims across slots are serialized.
    pub async fn run_next(
        self: &Arc<Self>,
        worker: &mut Worker,
        shutdown: &CancellationToken,
    ) -> Result<Option<String>, UpdateError> {
        self.run_next_guarded(worker, shutdown, ()).await
    }

    pub(super) async fn run_next_guarded(
        self: &Arc<Self>,
        worker: &mut Worker,
        shutdown: &CancellationToken,
        guard: impl Send + 'static,
    ) -> Result<Option<String>, UpdateError> {
        let stopping = shutdown.clone();
        let Some(mut claim) = self
            .storage_call(move |runtime| {
                let result = runtime.claim(&stopping);
                drop(guard);
                result
            })
            .await?
        else {
            return Ok(None);
        };
        self.run_claimed(worker, shutdown, &claim).await?;
        claim.owner.settled = true;
        Ok(Some(claim.run.id.clone()))
    }

    async fn storage_call<T: Send + 'static>(
        self: &Arc<Self>,
        operation: impl FnOnce(&Arc<Self>) -> Result<T, UpdateError> + Send + 'static,
    ) -> Result<T, UpdateError> {
        let runtime = self.clone();
        tokio::task::spawn_blocking(move || operation(&runtime))
            .await
            .map_err(|error| UpdateError::CommitUnknown(io::Error::other(error)))?
    }

    fn claim(self: &Arc<Self>, shutdown: &CancellationToken) -> Result<Option<Claim>, UpdateError> {
        let tools_ready = self.tools.available();
        let mut active = self.active.lock().expect("批处理运行锁");
        let token = shutdown.child_token();
        let mut claimed = None;
        let receipt = self.store.update(shutdown, &mut |tx| {
            if self.blocked.load(Ordering::Acquire) || self.store.write_faulted() {
                return Err(reject(503, "runtime-unavailable", "批处理派发已暂停"));
            }
            while let Some(snapshot) = tx.next_batch()? {
                let id = snapshot.run.id.clone();
                let at = stamp()?;
                let failure = match snapshot.into_worker_steps() {
                    Ok((run, steps)) if tools_ready => {
                        if !run.cancel_requested_at.is_empty() || run.usage.calls != 0 {
                            return Err(io::Error::new(
                                io::ErrorKind::InvalidData,
                                "已排队的批处理包含执行事实",
                            ));
                        }
                        tx.write_batch_event(&run.event(
                            "run/started",
                            &at,
                            None,
                            None,
                            json!({"status":"running","startedAt":at}),
                        )?)?;
                        claimed = Some((run, steps));
                        return Ok(());
                    }
                    Ok(_) => Failure::new("task-unavailable", "只读工具依赖不可用"),
                    Err(error) => Failure::new("task-unavailable", &error.to_string()),
                };
                let run = load_run(tx, &id)?;
                tx.write_batch_event(&run.finished(
                    "failed",
                    "task-unavailable",
                    Some(failure),
                    Duration::ZERO,
                    &at,
                )?)?;
            }
            Ok(())
        })?;
        Ok(claimed.map(|(run, steps)| {
            active.insert(run.id.clone(), token.clone());
            Claim {
                owner: ActiveClaim {
                    runtime: self.clone(),
                    id: run.id.clone(),
                    token,
                    settled: false,
                },
                run,
                steps,
                receipt,
            }
        }))
    }

    async fn run_claimed(
        self: &Arc<Self>,
        worker: &mut Worker,
        shutdown: &CancellationToken,
        claim: &Claim,
    ) -> Result<(), UpdateError> {
        let run = &claim.run;
        let token = &claim.owner.token;
        let steps = &claim.steps;
        let receipt = claim.receipt;
        let execution = Arc::new(Execution::default());
        let expected_count = steps.len();
        let began = Instant::now();
        let budget = Duration::from_secs(run.limits.run_timeout_seconds as u64)
            .saturating_sub(Duration::from_millis(run.active_milliseconds));
        let deadline = AsyncInstant::now().checked_add(budget).ok_or_else(|| {
            UpdateError::NotCommitted(io::Error::new(
                io::ErrorKind::InvalidData,
                "运行时限超出范围",
            ))
        })?;
        let replica = timeout_at(
            deadline,
            self.store.await_replicated(receipt.watermark, token),
        )
        .await;
        let mut exceeded = replica.is_err();
        let mut outcome = Err(WorkerError::Cancelled);
        if matches!(replica, Ok(Ok(()))) {
            let runtime = self.clone();
            let context = execution.clone();
            let run_id = run.id.clone();
            let run_future = worker.run_batch(token, &run.id, steps, move |cancel, index, step| {
                let runtime = runtime.clone();
                let context = context.clone();
                let run_id = run_id.clone();
                async move { runtime.invoke(&run_id, index, step, cancel, &context).await }
            });
            tokio::pin!(run_future);
            tokio::select! {
                biased;
                verdict=&mut run_future=>outcome=verdict,
                _=sleep_until(deadline)=>{
                    exceeded=true;
                    token.cancel();
                    outcome=run_future.await;
                }
            }
        }
        // An exited worker is no proof that its parent-side callback stopped.
        token.cancel();
        let grace = Duration::from_secs(run.limits.cancel_grace_seconds as u64)
            .saturating_add(Duration::from_secs(1));
        if timeout(grace, execution.callback.lock()).await.is_err() {
            self.mark_unresponsive(&execution);
        }
        let cause = execution.failure.lock().expect("批处理工具回执锁").take();
        let mut verdict = if execution.unresponsive.load(Ordering::Acquire) {
            Verdict::error(
                "interrupted",
                "tool-unresponsive",
                "工具未确认停止，运行结果未确认",
            )
        } else if shutdown.is_cancelled() {
            Verdict::error(
                "interrupted",
                "panel-stopped",
                "面板停止中断了运行，未自动重跑",
            )
        } else if exceeded {
            Verdict::error("failed", "run-timeout", "运行超过总时间限制")
        } else if let Ok(Err(error)) = replica
            && !matches!(error, crate::harness::sessionstore::ReplicaError::Cancelled)
        {
            Verdict::error(
                "interrupted",
                "record-storage-unavailable",
                "记录副本不可用，派发已暂停",
            )
        } else {
            match outcome {
                Ok(()) => Verdict::new("succeeded", "completed"),
                Err(WorkerError::Cancelled) => Verdict::new("cancelled", "cancelled"),
                Err(WorkerError::Tool { .. }) => {
                    let failure = cause.unwrap_or_else(tool_failed);
                    let status = if matches!(
                        failure.code.as_str(),
                        "storage-unavailable"
                            | "record-storage-unavailable"
                            | "panel-update"
                            | "maintenance-unavailable"
                    ) {
                        "interrupted"
                    } else {
                        "failed"
                    };
                    Verdict {
                        status,
                        reason: "tool-failed",
                        failure: Some(failure),
                    }
                }
                Err(_) => Verdict::error("interrupted", "worker-lost", "Worker 中断，未自动重跑"),
            }
        };
        let id = run.id.clone();
        self.storage_call(move |runtime| {
            runtime.store.update(&CancellationToken::new(), &mut |tx| {
                let saved = load_run(tx, &id)?;
                if saved.status != "running" {
                    return Ok(());
                }
                if verdict.reason != "tool-unresponsive" && !saved.cancel_requested_at.is_empty() {
                    verdict = Verdict::new("cancelled", "cancelled");
                }
                if verdict.status == "succeeded" && tx.succeeded_batch_calls(&id)? != expected_count
                {
                    verdict = Verdict::error(
                        "interrupted",
                        "incomplete-run",
                        "Worker 未完成全部步骤，运行结果未确认",
                    );
                }
                let at = stamp()?;
                tx.interrupt_batch_calls(&id, &at)?;
                let reason = verdict
                    .failure
                    .as_ref()
                    .map_or(verdict.reason, |cause| cause.code.as_str());
                tx.write_batch_event(&saved.finished(
                    verdict.status,
                    reason,
                    verdict.failure.clone(),
                    began.elapsed(),
                    &at,
                )?)
            })?;
            Ok(())
        })
        .await
    }

    async fn invoke(
        self: &Arc<Self>,
        id: &str,
        index: usize,
        step: Step,
        cancel: CancellationToken,
        execution: &Execution,
    ) -> Result<Option<Box<RawValue>>, String> {
        let _callback = execution.callback.lock().await;
        let result = self.launch_tool(id, index, step, &cancel, execution).await;
        match result {
            Ok(value) => Ok(Some(value)),
            Err(failure) => {
                let code = failure.code.clone();
                *execution.failure.lock().expect("批处理工具回执锁") = Some(failure);
                Err(code)
            }
        }
    }

    async fn launch_tool(
        self: &Arc<Self>,
        id: &str,
        index: usize,
        step: Step,
        cancel: &CancellationToken,
        execution: &Execution,
    ) -> ToolResult {
        let tool = step.tool;
        let (call, limits, ticket) = {
            let id = id.to_owned();
            let tool = tool.clone();
            let cancellation = cancel.clone();
            self.storage_call(move |runtime| {
                runtime.persist_intent(&id, index, &tool, &cancellation)
            })
            .await
            .map_err(storage)?
        };
        let deadline = AsyncInstant::now()
            .checked_add(Duration::from_secs(limits.call_timeout_seconds as u64))
            .ok_or_else(call_timeout)?;
        let result = tokio::select! {
            biased;
            _=cancel.cancelled()=>Err(cancelled()),
            _=tokio::time::sleep_until(deadline)=>Err(call_timeout()),
            ready=self.store.await_replicated(ticket.watermark,cancel)=>{
                ready.map_err(|error| match error {
                    crate::harness::sessionstore::ReplicaError::Cancelled=>cancelled(),
                    _=>Failure::new("record-storage-unavailable","记录副本不可用，派发已暂停"),
                })
            }
        };
        let result = match result {
            Ok(()) if cancel.is_cancelled() => Err(cancelled()),
            Ok(()) if self.store.write_faulted() || self.blocked.load(Ordering::Acquire) => {
                Err(Failure::new(
                    "record-storage-unavailable",
                    "运行状态写入失败，已停止派发任务",
                ))
            }
            Ok(()) if !self.tools.available() => Err(Failure::new(
                "tool-failed",
                "工具执行失败，请检查对应域的可用性",
            )),
            Ok(()) => {
                let token = cancel.child_token();
                let intent = ToolIntent {
                    call_id: call.id.clone(),
                    run_id: id.into(),
                    tool,
                };
                // Enter the injected implementation in a task so a panic is a failed receipt.
                let tools = self.tools.clone();
                let tool_token = token.clone();
                let mut work = tokio::spawn(async move { tools.execute(intent, tool_token).await });
                let timed_out = tokio::select! {
                    biased;
                    _=cancel.cancelled()=>false,
                    _=tokio::time::sleep_until(deadline)=>true,
                    value=&mut work=>return self.persist_result(call,value.unwrap_or_else(|_|Err(tool_failed())),limits.result_bytes).await,
                };
                token.cancel();
                match timeout(
                    Duration::from_secs(limits.cancel_grace_seconds as u64),
                    work,
                )
                .await
                {
                    Err(_) => {
                        self.mark_unresponsive(execution);
                        return Err(Failure::new(
                            "tool-unresponsive",
                            "工具未确认停止，结果未确认",
                        ));
                    }
                    Ok(_) if timed_out || AsyncInstant::now() >= deadline => Err(call_timeout()),
                    Ok(value) => value.unwrap_or_else(|_| Err(tool_failed())),
                }
            }
            Err(failure) => Err(failure),
        };
        self.persist_result(call, result, limits.result_bytes).await
    }

    fn persist_intent(
        &self,
        id: &str,
        index: usize,
        tool: &str,
        cancel: &CancellationToken,
    ) -> Result<
        (
            BatchCall,
            crate::harness::state::batch::BatchLimits,
            CommitReceipt,
        ),
        UpdateError,
    > {
        let mut planned = None;
        let ticket = self.store.update(cancel, &mut |tx| {
            let run = load_run(tx, id)?;
            if run.status != "running"
                || !run.cancel_requested_at.is_empty()
                || self.blocked.load(Ordering::Acquire)
            {
                return Err(io::Error::new(
                    io::ErrorKind::Interrupted,
                    "批处理已停止派发",
                ));
            }
            if run.usage.calls != index || tx.batch_call(id, index)?.is_some() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "批处理工具步骤越序",
                ));
            }
            let at = stamp()?;
            let call = BatchCall::started(random_id()?, id.into(), tool.to_owned(), index, &at)?;
            tx.save_batch_call(&call)?;
            tx.write_batch_event(&run.event(
                "call/started",
                &at,
                Some(&call),
                Some(json!({"tool":tool})),
                json!({"usage":{"calls":index+1}}),
            )?)?;
            planned = Some((call, run.limits));
            Ok(())
        })?;
        let (call, limits) = planned.expect("已登记批处理意图");
        Ok((call, limits, ticket))
    }

    async fn persist_result(
        self: &Arc<Self>,
        mut call: BatchCall,
        value: ToolResult,
        max: usize,
    ) -> ToolResult {
        let result = value.and_then(|raw| project(&raw, max));
        self.storage_call(move |runtime| runtime.save_result(&mut call, result))
            .await
            .map_err(storage)?
    }

    fn save_result(
        &self,
        call: &mut BatchCall,
        mut result: Result<(Box<RawValue>, bool), Failure>,
    ) -> Result<ToolResult, UpdateError> {
        let id = call.run_id.clone();
        self.store.update(&CancellationToken::new(), &mut |tx| {
            let run = load_run(tx, &id)?;
            let prior = tx.batch_call(&id, call.step_index)?;
            if run.status != "running"
                || !prior.is_some_and(|prior| prior.id == call.id && prior.status == "running")
            {
                return Err(io::Error::new(io::ErrorKind::Interrupted, "工具调用已结束"));
            }
            let at = stamp()?;
            let mut bytes = run.usage.result_bytes;
            match &result {
                Ok((raw, truncated))
                    if bytes.saturating_add(raw.get().len()) <= run.limits.run_result_bytes =>
                {
                    bytes += raw.get().len();
                    call.complete("succeeded", Some(raw.clone()), *truncated, None, &at)?;
                }
                Ok(_) => {
                    let failure = Failure::new("result-budget", "运行结果总量达到上限");
                    result = Err(failure.clone());
                    call.complete("failed", None, false, Some(failure), &at)?;
                }
                Err(failure) => {
                    let status = if failure.code == "cancelled" {
                        "cancelled"
                    } else {
                        "failed"
                    };
                    call.complete(status, None, false, Some(failure.clone()), &at)?;
                }
            }
            tx.save_batch_call(call)?;
            tx.write_batch_event(&run.event("call/finished",&at,Some(call),Some(json!({
                "tool":call.tool,"status":call.status,"truncated":call.truncated,"error":call.error
            })),json!({"usage":{"resultBytes":bytes}}))?)
        })?;
        Ok(result.map(|(raw, _)| raw))
    }

    fn mark_unresponsive(&self, execution: &Execution) {
        execution.unresponsive.store(true, Ordering::Release);
        self.blocked.store(true, Ordering::Release);
    }
}

struct Claim {
    run: BatchRun,
    steps: Vec<Step>,
    receipt: CommitReceipt,
    owner: ActiveClaim,
}

struct ActiveClaim {
    runtime: Arc<BatchRuntime>,
    id: String,
    token: CancellationToken,
    settled: bool,
}
impl Drop for ActiveClaim {
    fn drop(&mut self) {
        self.token.cancel();
        if !self.settled {
            self.runtime.blocked.store(true, Ordering::Release);
        }
        self.runtime
            .active
            .lock()
            .expect("批处理运行锁")
            .remove(&self.id);
    }
}

struct Verdict {
    status: &'static str,
    reason: &'static str,
    failure: Option<Failure>,
}
impl Verdict {
    fn new(status: &'static str, reason: &'static str) -> Self {
        Self {
            status,
            reason,
            failure: None,
        }
    }
    fn error(status: &'static str, reason: &'static str, message: &str) -> Self {
        Self {
            status,
            reason,
            failure: Some(Failure::new(reason, message)),
        }
    }
}

fn load_run(tx: &dyn Transaction, id: &str) -> io::Result<BatchRun> {
    tx.batch(id)?
        .map(|record| record.run)
        .ok_or_else(|| reject(404, "not-found", "运行记录不存在"))
}
fn cancelled() -> Failure {
    Failure::new("cancelled", "工具调用已取消")
}
fn call_timeout() -> Failure {
    Failure::new("call-timeout", "工具调用超过时间限制")
}
fn tool_failed() -> Failure {
    Failure::new("tool-failed", "工具执行失败，请检查对应域的可用性")
}
fn storage(_: UpdateError) -> Failure {
    Failure::new("storage-unavailable", "运行记录暂不可用")
}
