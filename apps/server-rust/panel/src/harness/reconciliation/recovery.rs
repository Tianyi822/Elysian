use super::{DOMAIN, DomainTasks, Intent, Operation, Reference, monitor::observe};
use crate::harness::{
    batch::pool::{BatchService, DispatchPermit},
    sessionstore::{CommitReceipt, Transaction, UpdateError},
    state::{batch::reject, stamp},
};
use serde_json::{Value, value::RawValue};
use std::{io, sync::Arc};
use time::{Duration, OffsetDateTime, format_description::well_known::Rfc3339};
use tokio_util::sync::CancellationToken;

pub(crate) async fn reconcile(
    service: BatchService,
    domain: Option<Arc<dyn DomainTasks>>,
    id: String,
    decision: String,
    evidence: String,
) -> Result<Box<RawValue>, UpdateError> {
    let cancel = service.shutdown().child_token();
    let _cancel_on_disconnect = cancel.clone().drop_guard();
    let permit = admit(&service).await?;
    let run = tokio::task::spawn_blocking({
        let (service, id) = (service.clone(), id.clone());
        move || service.store().barrier_run(&id)
    })
    .await
    .map_err(join_error)?
    .map_err(not_committed)?;
    let worker_active = run
        .as_deref()
        .is_some_and(|run| service.run_worker_active(run));
    let (review, receipt) = commit(&service, &cancel, move |tx| {
        tx.begin_reconciliation(&id, &decision, &evidence, run.as_deref(), worker_active)
    })
    .await?;
    let Some((intent, arguments)) = review.action else {
        service.wake();
        return Ok(review.barrier);
    };
    service
        .store()
        .await_replicated(receipt.watermark, &cancel)
        .await
        .map_err(|_| rejected(503, "storage-unavailable", "核实决定已保存，等待记录同步"))?;
    let domain = domain.ok_or_else(|| {
        rejected(
            503,
            "task-reconciliation-unavailable",
            "域任务核实暂不可用，核实决定已保存，资源保护保留",
        )
    })?;
    let args = RawValue::from_string(arguments)
        .map_err(io::Error::other)
        .map_err(not_committed)?;
    // A lost HTTP connection can be retried with the identical committed
    // intent. Hold the maintenance permit through domain and Harness writes.
    tokio::spawn(async move {
        let _permit = permit;
        complete(&service, domain, intent, args).await
    })
    .await
    .map_err(join_error)?
}

async fn complete(
    service: &BatchService,
    domain: Arc<dyn DomainTasks>,
    intent: Intent,
    arguments: Box<RawValue>,
) -> Result<Box<RawValue>, UpdateError> {
    domain
        .reconcile(intent.clone(), arguments)
        .await
        .map_err(|_| {
            rejected(
                409,
                "task-reconciliation-pending",
                "域任务尚未完成核实，核实决定已保存，资源保护保留",
            )
        })?;
    let at = stamp().map_err(not_committed)?;
    let (document, _) = commit(service, service.shutdown(), move |tx| {
        tx.finish_reconciliation(&intent, &at)
    })
    .await?;
    service.wake();
    Ok(document)
}

pub(crate) async fn verify(
    service: BatchService,
    domain: Option<Arc<dyn DomainTasks>>,
    run: String,
) -> Result<(), UpdateError> {
    let operations = tokio::task::spawn_blocking({
        let (service, run) = (service.clone(), run.clone());
        move || service.store().unverified_operations(&run)
    })
    .await
    .map_err(join_error)?
    .map_err(not_committed)?;
    let mut planned = Vec::new();
    for raw in operations {
        let operation: Operation = serde_json::from_str(raw.get()).map_err(|_| unavailable())?;
        if operation.run_id != run
            || operation.status != "unknown"
            || operation.domain_task().is_none()
        {
            return Err(unavailable());
        }
        planned.push((raw, operation));
    }
    if planned.is_empty() {
        return Ok(());
    }
    let domain = domain.ok_or_else(unavailable)?;
    let _permit = admit(&service).await?;
    let cancel = service.shutdown().child_token();
    let _cancel_on_disconnect = cancel.clone().drop_guard();
    for (raw, operation) in planned {
        observe(&service, &domain, raw, operation, &cancel, true).await?;
    }
    Ok(())
}

pub(super) async fn verify_unaccepted(
    service: &BatchService,
    domain: &dyn DomainTasks,
    operation: Operation,
    cancel: &CancellationToken,
) -> Result<Reference, UpdateError> {
    if service.run_worker_active(&operation.run_id) {
        return Err(verification_running());
    }
    let now = OffsetDateTime::now_utc();
    let at = now
        .format(&Rfc3339)
        .map_err(io::Error::other)
        .map_err(not_committed)?;
    let deadline = (now + Duration::minutes(2))
        .format(&Rfc3339)
        .map_err(io::Error::other)
        .map_err(not_committed)?;
    let (expected, receipt) = commit(service, cancel, move |tx| {
        tx.begin_task_verification(&operation.run_id, &operation.id, &at, &deadline)
    })
    .await?;
    service
        .store()
        .await_replicated(receipt.watermark, cancel)
        .await
        .map_err(|_| unavailable())?;
    let operation: Operation = serde_json::from_str(expected.get())
        .map_err(io::Error::other)
        .map_err(not_committed)?;
    if service.run_worker_active(&operation.run_id) {
        return Err(verification_running());
    }
    let reference = operation.sealable_task().ok_or_else(unavailable)?;
    let tool = operation.tool().to_owned();
    let arguments = RawValue::from_string(operation.arguments_json)
        .map_err(io::Error::other)
        .map_err(not_committed)?;
    let bound = domain
        .seal(&tool, &reference, &arguments, cancel)
        .await
        .map_err(|_| unavailable())?;
    commit(service, service.shutdown(), move |tx| {
        tx.bind_verified_task(&expected, &bound)?;
        Ok(bound)
    })
    .await
    .map(|(bound, _)| bound)
}

pub(crate) async fn cancel(
    service: BatchService,
    domain: Option<Arc<dyn DomainTasks>>,
    run: String,
) -> Result<Box<RawValue>, UpdateError> {
    tokio::spawn(async move {
        let (result, operations, domain, run) = tokio::task::spawn_blocking(move || {
            let result = service.cancel(&run)?;
            let operations = if domain.is_some() {
                service
                    .store()
                    .run_operations(&run)
                    .map_err(not_committed)?
            } else {
                Vec::new()
            };
            Ok::<_, UpdateError>((result, operations, domain, run))
        })
        .await
        .map_err(join_error)??;
        if let Some(domain) = domain {
            request_domain_cancellation(&domain, &run, operations)
                .await
                .map_err(|_| {
                    rejected(
                        503,
                        "task-cancellation-pending",
                        "运行停止请求已保存，域任务停止尚未确认",
                    )
                })?;
        }
        Ok(result)
    })
    .await
    .map_err(join_error)?
}

async fn request_domain_cancellation(
    domain: &Arc<dyn DomainTasks>,
    run: &str,
    operations: Vec<Box<RawValue>>,
) -> io::Result<()> {
    for raw in operations {
        let fact: Value = serde_json::from_str(raw.get())?;
        if !matches!(
            fact["task"]["domain"].as_str(),
            Some(
                DOMAIN
                    | "website"
                    | crate::container_apps::TOOL_DOMAIN
                    | crate::docker::container_operations::DOMAIN
                    | crate::docker::image_tasks::DOMAIN
            )
        ) || !matches!(
            fact["status"].as_str(),
            Some("unknown" | "waiting-task" | "dispatched")
        ) {
            continue;
        }
        let operation: Operation = serde_json::from_str(raw.get())?;
        // Cancelling a Run that is requesting cancellation of another Run's task
        // does not confer ownership of the latter task.
        if matches!(
            operation.tool(),
            "website_deployment_cancel" | "build_cancel" | crate::tools::docker::images::CANCEL
        ) {
            continue;
        }
        let reference = operation
            .domain_task()
            .filter(|_| operation.run_id == run)
            .ok_or_else(|| io::Error::other("域任务取消身份无效"))?;
        let inspected_domain = domain.clone();
        let target = reference.clone();
        if let Some(known) = tokio::task::spawn_blocking(move || inspected_domain.inspect(&target))
            .await
            .map_err(io::Error::other)??
        {
            if !operation.matches_observation(&known.reference) {
                return Err(io::Error::other("已受理的域任务取消身份不匹配"));
            }
            domain.cancel(&known.reference).await?;
        } else if !reference.id.is_empty() {
            return Err(io::Error::other("已受理的域任务记录缺失"));
        }
    }
    Ok(())
}

pub(crate) async fn commit<T: Send + 'static>(
    service: &BatchService,
    cancel: &CancellationToken,
    update: impl FnOnce(&mut dyn Transaction) -> io::Result<T> + Send + 'static,
) -> Result<(T, CommitReceipt), UpdateError> {
    let (service, cancel) = (service.clone(), cancel.clone());
    tokio::task::spawn_blocking(move || {
        let mut update = Some(update);
        let mut output = None;
        let receipt = service.store().update(&cancel, &mut |tx| {
            output = Some(update.take().expect("transaction callback runs once")(tx)?);
            Ok(())
        })?;
        Ok((output.expect("committed transaction output"), receipt))
    })
    .await
    .map_err(join_error)?
}

pub(super) async fn admit(service: &BatchService) -> Result<DispatchPermit, UpdateError> {
    service
        .admit_chat_write()
        .await
        .map_err(|error| rejected(error.status, error.code, error.message))
}

fn rejected(status: u16, code: &'static str, message: &'static str) -> UpdateError {
    not_committed(reject(status, code, message))
}

pub(super) fn unavailable() -> UpdateError {
    rejected(
        409,
        "verification-unavailable",
        "核实通道暂不可用，资源保护保留",
    )
}

fn verification_running() -> UpdateError {
    rejected(409, "verification-running", "原提交尚未确认退出")
}

pub(super) fn join_error(error: tokio::task::JoinError) -> UpdateError {
    not_committed(io::Error::other(error))
}

pub(super) fn not_committed(error: io::Error) -> UpdateError {
    UpdateError::NotCommitted(error)
}
