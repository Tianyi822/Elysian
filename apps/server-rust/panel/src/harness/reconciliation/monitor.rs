use super::{
    DomainTasks, Operation, Reference, TaskObservation, TaskOutcome, TaskProgress,
    recovery::{
        admit, commit, join_error, not_committed, reconcile, unavailable, verify_unaccepted,
    },
};
use crate::harness::{batch::pool::BatchService, sessionstore::UpdateError, state::stamp};
use serde_json::value::RawValue;
use std::{collections::HashMap, sync::Arc, time::Duration};
use tokio::time::{MissedTickBehavior, interval, timeout};
use tokio_util::sync::CancellationToken;

pub(crate) type ObservedProgress = HashMap<String, (Reference, TaskProgress)>;

pub(crate) async fn watch(service: BatchService, domain: Arc<dyn DomainTasks>) {
    tokio::join!(
        monitor(&service, &domain),
        retry_reviews(&service, &domain),
        cancel_deleted_tasks(&service, &domain),
    );
}

async fn cancel_deleted_tasks(service: &BatchService, domain: &Arc<dyn DomainTasks>) {
    use time::{Duration as TimeDuration, OffsetDateTime, format_description::well_known::Rfc3339};

    let stop = service.shutdown();
    let mut tick = interval(Duration::from_secs(5));
    tick.set_missed_tick_behavior(MissedTickBehavior::Delay);
    loop {
        tokio::select! {
            biased;
            _ = stop.cancelled() => return,
            _ = tick.tick() => (),
        }
        if service.store().write_faulted() {
            continue;
        }
        let now = OffsetDateTime::now_utc();
        let (Ok(at), Ok(retry_at)) = (
            now.format(&Rfc3339),
            (now + TimeDuration::seconds(30)).format(&Rfc3339),
        ) else {
            continue;
        };
        let retry = retry_at.clone();
        let Ok((pending, _)) = commit(service, stop, move |tx| {
            tx.claim_session_task_cleanup(&at, &retry)
        })
        .await
        else {
            continue;
        };
        for (id, original) in pending {
            let handled = async {
                let reference = if original.id.is_empty() || original.request_id.is_empty() {
                    let Some(task) = inspect(domain, &original, stop).await.ok().flatten() else {
                        return false;
                    };
                    task.reference
                } else {
                    original.clone()
                };
                if reference.domain != original.domain
                    || reference.id.is_empty()
                    || reference.request_id.is_empty()
                    || (!original.id.is_empty() && original.id != reference.id)
                    || (!original.request_id.is_empty()
                        && original.request_id != reference.request_id)
                    || (!original.target.is_empty() && original.target != reference.target)
                    || (!original.digest.is_empty() && original.digest != reference.digest)
                {
                    return false;
                }
                matches!(
                    timeout(Duration::from_secs(5), domain.cancel(&reference)).await,
                    Ok(Ok(()))
                )
            };
            let success = tokio::select! {
                biased;
                _ = stop.cancelled() => return,
                result = handled => result,
            };
            if success {
                let retry = retry_at.clone();
                let _ = commit(service, stop, move |tx| {
                    tx.complete_session_task_cleanup(&id, &retry)
                })
                .await;
            }
        }
    }
}

async fn monitor(service: &BatchService, domain: &Arc<dyn DomainTasks>) {
    let mut tick = interval(Duration::from_secs(1));
    tick.set_missed_tick_behavior(MissedTickBehavior::Delay);
    let cancel = service.shutdown();
    loop {
        tokio::select! {
            biased;
            _ = cancel.cancelled() => return,
            _ = tick.tick() => (),
        }
        if service.store().write_faulted() {
            service.set_task_progress(ObservedProgress::new());
            continue;
        }
        let queried = service.clone();
        let Ok(Ok(rows)) =
            tokio::task::spawn_blocking(move || queried.store().monitored_tasks(&stamp()?)).await
        else {
            continue;
        };
        let mut progress = ObservedProgress::new();
        for raw in rows {
            if cancel.is_cancelled() {
                return;
            }
            let Ok(operation) = serde_json::from_str::<Operation>(raw.get()) else {
                continue;
            };
            let id = operation.id.clone();
            if let Ok(Some(observed)) =
                observe(service, domain, raw, operation, cancel, false).await
            {
                progress.insert(id, observed);
            }
        }
        service.set_task_progress(progress);
    }
}

async fn retry_reviews(service: &BatchService, domain: &Arc<dyn DomainTasks>) {
    let mut tick = interval(Duration::from_secs(5));
    tick.set_missed_tick_behavior(MissedTickBehavior::Delay);
    loop {
        tokio::select! {
            biased;
            _ = service.shutdown().cancelled() => return,
            _ = tick.tick() => (),
        }
        let queried = service.clone();
        let Ok(Ok(pending)) =
            tokio::task::spawn_blocking(move || queried.store().pending_reconciliations()).await
        else {
            continue;
        };
        for intent in pending {
            tokio::select! {
                biased;
                _ = service.shutdown().cancelled() => return,
                _ = reconcile(service.clone(), Some(domain.clone()), intent.id, intent.decision, intent.evidence) => (),
            }
        }
    }
}

pub(super) async fn observe(
    service: &BatchService,
    domain: &Arc<dyn DomainTasks>,
    raw: Box<RawValue>,
    operation: Operation,
    cancel: &CancellationToken,
    manual: bool,
) -> Result<Option<(Reference, TaskProgress)>, UpdateError> {
    let reference = operation.domain_task().ok_or_else(unavailable)?;
    let mut inspected = inspect(domain, &reference, cancel).await;
    if matches!(inspected, Ok(None))
        && operation.sealable_task().is_some()
        && reference.id.is_empty()
        && (manual || operation.recovery.is_some())
    {
        // Background sealing uses the same maintenance gate as manual verification.
        let _permit = if manual {
            None
        } else {
            Some(admit(service).await?)
        };
        let bound = verify_unaccepted(service, domain.as_ref(), operation, cancel).await?;
        inspected = inspect(domain, &bound, cancel).await;
        return record(service, raw, inspected, manual).await;
    }
    if let Ok(Some(task)) = &inspected {
        if !operation.matches_observation(&task.reference) {
            return Err(unavailable());
        }
        // An unchanged running task only needs a volatile display update.
        if operation.status == "waiting-task"
            && operation.task_observation_failed_at.is_empty()
            && reference == task.reference
            && matches!(task.outcome, TaskOutcome::Running)
        {
            return Ok(task
                .progress
                .clone()
                .map(|progress| (task.reference.clone(), progress)));
        }
    }
    record(service, raw, inspected, manual).await
}

async fn record(
    service: &BatchService,
    raw: Box<RawValue>,
    inspected: Result<Option<TaskObservation>, UpdateError>,
    manual: bool,
) -> Result<Option<(Reference, TaskProgress)>, UpdateError> {
    let observation = match inspected {
        Ok(Some(task)) => Some(task),
        _ if manual => return Err(unavailable()),
        _ => None,
    };
    if service.store().write_faulted() {
        return Err(unavailable());
    }
    let at = stamp().map_err(not_committed)?;
    let ((queued, progress), _) = commit(service, service.shutdown(), move |tx| {
        let queued = tx.record_task_observation(&raw, observation.as_ref(), &at)?;
        let progress = observation.and_then(|task| task.progress.map(|p| (task.reference, p)));
        Ok((queued, progress))
    })
    .await?;
    if queued {
        service.wake();
    }
    Ok(progress)
}

async fn inspect(
    domain: &Arc<dyn DomainTasks>,
    reference: &Reference,
    cancel: &CancellationToken,
) -> Result<Option<TaskObservation>, UpdateError> {
    let (domain, reference) = (domain.clone(), reference.clone());
    tokio::select! {
        biased;
        _ = cancel.cancelled() => Err(unavailable()),
        result = timeout(Duration::from_secs(5), tokio::task::spawn_blocking(move || domain.inspect(&reference))) => {
            result.map_err(|_| unavailable())?.map_err(join_error)?.map_err(|_| unavailable())
        }
    }
}
