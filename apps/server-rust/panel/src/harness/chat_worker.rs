use super::{
    dispatch::runnable_chat_digest,
    model::Progress,
    model_runtime::{Error, ModelRuntime},
    sessionstore::{ReplicaError, SessionStore, WorkflowWork},
    state::{
        batch::BatchLimits,
        batch_execution::Failure,
        chat::WorkerExit,
        model_request::ModelFailure,
        tool_execution::{ExecutedTool, ToolRequest},
    },
};
use crate::tools::Catalogs;
use elysian_agent_worker::process::{
    AgentFailure, AgentOperation, AgentReply, Worker, WorkerError,
};
use std::{
    collections::{HashMap, hash_map::Entry},
    future::Future,
    io,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::time::{Instant, sleep};
use tokio_util::sync::CancellationToken;

pub(super) struct ChatWorker {
    runtime: ModelRuntime,
    catalogs: Catalogs,
    active: Arc<Mutex<HashMap<String, CancellationToken>>>,
}

pub(super) struct Pending {
    id: String,
    digest: String,
    driver: Driver,
}

enum Driver {
    Chat(i64),
    WorkflowAgent,
    WorkflowOperation(ToolRequest),
}

impl ChatWorker {
    pub(super) fn owns(&self, id: &str) -> bool {
        self.active.lock().expect("聊天 Worker 锁").contains_key(id)
    }

    pub(super) fn new(runtime: ModelRuntime, catalogs: Catalogs) -> Self {
        Self {
            runtime,
            catalogs,
            active: Arc::default(),
        }
    }

    pub(super) fn pending(&self, store: &dyn SessionStore) -> io::Result<Option<Pending>> {
        let active = self.active.lock().expect("聊天 Worker 锁");
        for workflow in [false, true] {
            let queued = if workflow {
                store.queued_workflow_models()?
            } else {
                store.queued_chats()?
            };
            if let Some(pending) = queued.into_iter().find_map(|chat| {
                if active.contains_key(&chat.id) {
                    return None;
                }
                let digest = runnable_chat_digest(&chat.snapshot, &chat.session)?;
                Some(Pending {
                    id: chat.id,
                    digest,
                    driver: if workflow {
                        Driver::WorkflowAgent
                    } else {
                        Driver::Chat(chat.driver_version)
                    },
                })
            }) {
                return Ok(Some(pending));
            }
        }
        Ok(store
            .queued_workflow_operations()?
            .into_iter()
            .find(|(request, _)| !active.contains_key(&request.run_id))
            .map(|(request, digest)| Pending {
                id: request.run_id.clone(),
                digest,
                driver: Driver::WorkflowOperation(request),
            }))
    }

    pub(super) fn control<T>(
        &self,
        id: &str,
        request: impl FnOnce(bool) -> Result<T, super::sessionstore::UpdateError>,
    ) -> Result<T, super::sessionstore::UpdateError> {
        let active = self.active.lock().expect("聊天 Worker 锁");
        let token = active.get(id);
        let result = request(token.is_some())?;
        if let Some(token) = token {
            token.cancel();
        }
        Ok(result)
    }

    pub(super) fn delete_session(
        &self,
        store: &dyn SessionStore,
        id: &str,
        cancel: &CancellationToken,
    ) -> Result<(), super::sessionstore::UpdateError> {
        let active = self.active.lock().expect("聊天 Worker 锁");
        let mut runs = Vec::new();
        store.update(cancel, &mut |tx| {
            runs = tx.delete_session(id)?;
            Ok(())
        })?;
        for run in runs {
            if let Some(token) = active.get(&run) {
                token.cancel();
            }
        }
        Ok(())
    }

    pub(super) async fn promote(
        &self,
        resources: bool,
        stop: &CancellationToken,
    ) -> Result<usize, Error> {
        let count = self.runtime.promote_continuous_waiters(stop).await?;
        if resources {
            return Ok(count + self.runtime.promote_tool_waiters(stop).await?);
        }
        Ok(count)
    }

    pub(super) async fn advance_workflow(
        &self,
        work: WorkflowWork,
        limits: BatchLimits,
        stop: &CancellationToken,
    ) -> Result<bool, Error> {
        self.runtime.advance_workflow(work, limits, stop).await
    }

    pub(super) async fn expire_approvals(&self, stop: &CancellationToken) -> Result<usize, Error> {
        self.runtime.expire_approvals(stop).await
    }

    pub(super) async fn close(&self) -> kardia::Result<()> {
        self.catalogs.close().await
    }

    pub(super) async fn run(
        &self,
        worker: &Worker,
        pending: Pending,
        stop: &CancellationToken,
    ) -> Result<bool, Error> {
        let token = stop.child_token();
        {
            let mut active = self.active.lock().expect("聊天 Worker 锁");
            let Entry::Vacant(slot) = active.entry(pending.id.clone()) else {
                return Ok(false);
            };
            slot.insert(token.clone());
        }
        let active = Arc::new(Active {
            runs: self.active.clone(),
            id: pending.id.clone(),
        });
        let id = &pending.id;
        match self.runtime.claim_chat(id, &pending.digest, &token).await {
            Ok(true) => {}
            Ok(false) => return Ok(false),
            Err(error) => {
                // An interrupted replica wait can follow a committed claim.
                if matches!(error, Error::Replica(_)) {
                    if !matches!(pending.driver, Driver::Chat(_)) {
                        self.runtime
                            .settle_workflow_operation(
                                id.clone(),
                                WorkerExit::Checkpoint,
                                Duration::ZERO,
                            )
                            .await?;
                    } else {
                        let exit = if token.is_cancelled() {
                            WorkerExit::Shutdown
                        } else {
                            settlement(&error)
                        };
                        self.runtime.settle_chat_worker(id.clone(), exit).await?;
                    }
                }
                return Err(error);
            }
        }
        match pending.driver {
            Driver::Chat(version) => self.drive(worker, id, &token, active, version, false).await,
            Driver::WorkflowAgent => {
                let work = self.drive(worker, id, &token, active, 2, true);
                self.drive_workflow(id, &token, work).await
            }
            Driver::WorkflowOperation(operation) => {
                let work = async {
                    self.runtime
                        .execute_tool(&self.catalogs, operation, &token)
                        .await?;
                    Ok(true)
                };
                self.drive_workflow(id, &token, work).await
            }
        }
    }

    async fn drive_workflow(
        &self,
        id: &str,
        token: &CancellationToken,
        work: impl Future<Output = Result<bool, Error>>,
    ) -> Result<bool, Error> {
        let started = Instant::now();
        let outcome = match self.runtime.workflow_operation_budget(id.into()).await {
            Err(error) => Err(error),
            Ok(budget) => {
                tokio::pin!(work);
                tokio::select! {
                    outcome = &mut work => outcome,
                    _ = sleep(budget.saturating_sub(started.elapsed())) => {
                        token.cancel();
                        work.await
                    }
                }
            }
        };
        let exit = outcome
            .as_ref()
            .err()
            .map_or(WorkerExit::Checkpoint, settlement);
        self.runtime
            .settle_workflow_operation(id.into(), exit, started.elapsed())
            .await?;
        outcome
    }

    async fn drive(
        &self,
        worker: &Worker,
        id: &str,
        token: &CancellationToken,
        active: Arc<Active>,
        version: i64,
        workflow: bool,
    ) -> Result<bool, Error> {
        #[derive(Default)]
        struct Exit {
            response: Option<String>,
            failure: Option<Error>,
        }
        let exit = Arc::new(Mutex::new(Exit::default()));
        let callback_exit = exit.clone();
        let runtime = self.runtime.clone();
        let catalogs = self.catalogs.clone();
        let run_id = id.to_owned();
        let callback_active = active.clone();
        let result = worker
            .run_agent(token, id, version, move |cancel, operation| {
                // A parent callback can outlive the Worker cancellation grace period.
                let active = callback_active.clone();
                let (runtime, catalogs, exit, run_id) = (
                    runtime.clone(),
                    catalogs.clone(),
                    callback_exit.clone(),
                    run_id.clone(),
                );
                async move {
                    let _active = active;
                    if let AgentOperation::Finalize { response_id } = operation {
                        exit.lock().expect("聊天 Worker 回执锁").response = Some(response_id);
                        return Ok(AgentReply::Confirmed);
                    }
                    match callback(&runtime, &catalogs, &run_id, operation, &cancel).await {
                        Ok(Some(reply)) => Ok(reply),
                        // The Go-compatible worker protocol uses this suspension frame
                        // for both approval and user input. The store owns the Run phase.
                        Ok(None) => Err(AgentFailure::WaitingApproval),
                        Err(error) => {
                            let message = error.to_string();
                            exit.lock().expect("聊天 Worker 回执锁").failure = Some(error);
                            Err(AgentFailure::Failed(message))
                        }
                    }
                }
            })
            .await;
        let Exit { response, failure } =
            std::mem::take(&mut *exit.lock().expect("聊天 Worker 回执锁"));
        if matches!(result, Err(WorkerError::WaitingApproval)) && failure.is_none() {
            if token.is_cancelled() {
                self.runtime
                    .settle_chat_worker(id.into(), WorkerExit::Shutdown)
                    .await?;
            }
            return Ok(true);
        }
        if let (Ok(()), Some(response)) = (&result, response) {
            let completion = if workflow {
                self.runtime
                    .complete_workflow_agent(id, &response, token)
                    .await
            } else {
                self.runtime
                    .complete_chat_from_worker(id, &response, token)
                    .await
            };
            match completion {
                Ok(_) => return Ok(true),
                Err(error) => {
                    let failure = if token.is_cancelled() {
                        WorkerExit::Shutdown
                    } else {
                        settlement(&error)
                    };
                    if !workflow && let WorkerExit::Failed(failure) = &failure {
                        self.runtime.summarize_failure(id, failure, token).await;
                    }
                    self.runtime.settle_chat_worker(id.into(), failure).await?;
                    return Err(error);
                }
            }
        }
        let terminal = if token.is_cancelled() {
            WorkerExit::Shutdown
        } else if matches!(result, Err(WorkerError::Interrupted(_))) {
            WorkerExit::WorkerLost
        } else if let Some(error) = &failure {
            settlement(error)
        } else if matches!(result, Err(WorkerError::Invalid(_))) {
            WorkerExit::Failed(Failure::new(
                "worker-protocol",
                "聊天 Worker 拒绝了运行协议",
            ))
        } else {
            WorkerExit::Checkpoint
        };
        if !workflow && let WorkerExit::Failed(failure) = &terminal {
            self.runtime.summarize_failure(id, failure, token).await;
        }
        self.runtime.settle_chat_worker(id.into(), terminal).await?;
        if let Some(error) = failure {
            return Err(error);
        }
        Ok(result.is_ok() || token.is_cancelled())
    }
}

struct Active {
    runs: Arc<Mutex<HashMap<String, CancellationToken>>>,
    id: String,
}

impl Drop for Active {
    fn drop(&mut self) {
        self.runs.lock().expect("聊天 Worker 锁").remove(&self.id);
    }
}

async fn callback(
    runtime: &ModelRuntime,
    catalogs: &Catalogs,
    id: &str,
    operation: AgentOperation,
    cancel: &CancellationToken,
) -> Result<Option<AgentReply>, Error> {
    match operation {
        AgentOperation::Model => loop {
            let response = runtime
                .next_chat_model(id, Progress::default(), cancel)
                .await?;
            if !response.final_result
                || runtime
                    .chat_completion_ready(id, &response.id, cancel)
                    .await?
            {
                break Ok(Some(AgentReply::Model(response)));
            }
        },
        AgentOperation::Tool {
            response_id,
            index,
            call_id,
            step,
        } => {
            let request = ToolRequest {
                run_id: id.into(),
                response_id,
                index,
                call_id,
                tool: step.tool,
                arguments: step.args.ok_or_else(|| {
                    Error::Model(super::model::Problem::new(
                        400,
                        "worker-protocol",
                        "工具调用缺少参数",
                    ))
                })?,
            };
            match runtime.execute_tool(catalogs, request, cancel).await? {
                ExecutedTool::Completed(_) => Ok(Some(AgentReply::Confirmed)),
                ExecutedTool::WaitingInput
                | ExecutedTool::WaitingApproval
                | ExecutedTool::WaitingTask
                | ExecutedTool::Waiting => Ok(None),
            }
        }
        AgentOperation::Finalize { .. } => {
            unreachable!("final response handled by the Worker owner")
        }
    }
}

fn settlement(error: &Error) -> WorkerExit {
    match error {
        Error::RecordedFailure(failure) => WorkerExit::Failed(failure.clone()),
        Error::Replica(ReplicaError::Unavailable(_) | ReplicaError::Integrity(_)) => {
            WorkerExit::WaitingStorage
        }
        Error::Model(problem) if problem.code == "record-storage-unavailable" => {
            WorkerExit::WaitingStorage
        }
        Error::Model(problem) if problem.code == super::sessionstore::ReadInterrupted::CODE => {
            WorkerExit::WaitingRead
        }
        Error::WaitingModel(problem) => WorkerExit::WaitingModel(ModelFailure {
            code: problem.code.into(),
            message: problem.message.to_string(),
            retryable: true,
            retry_after_seconds: i64::try_from(problem.retry_after_seconds).unwrap_or(i64::MAX),
            evidence: None,
        }),
        Error::Model(problem) => WorkerExit::Failed(Failure::new(problem.code, &problem.message)),
        Error::Admission(problem)
            if problem.status < 500 && problem.code != "maintenance-active" =>
        {
            WorkerExit::Failed(Failure::new(problem.code, problem.message))
        }
        _ => WorkerExit::Checkpoint,
    }
}
