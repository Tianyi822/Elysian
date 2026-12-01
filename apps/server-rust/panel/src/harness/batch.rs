//! Durable admission for the frozen read-only tool-batch driver.
pub mod pool;
pub mod runtime;

use super::{
    sessionstore::{AcceptedRequest, CommitReceipt, SessionStore, UpdateError},
    state::batch::{BatchInput, BatchLimits, BatchRejection, QueuedBatch, reject},
};
use std::io;
use time::{OffsetDateTime, format_description::well_known::Rfc3339};
use tokio_util::sync::CancellationToken;

#[derive(Debug)]
pub struct Submission {
    pub accepted: AcceptedRequest,
    pub duplicate: bool,
    pub receipt: CommitReceipt,
}

/// The caller owns runtime readiness. A retry of an accepted request returns its
/// current facts even if the worker or tool service is temporarily unavailable.
pub fn submit(
    store: &dyn SessionStore,
    cancel: &CancellationToken,
    mut input: BatchInput,
    limits: BatchLimits,
    readiness: Result<(), BatchRejection>,
) -> Result<Submission, UpdateError> {
    let canonical = input.normalize(limits).map_err(UpdateError::NotCommitted)?;
    let mut submission = None;
    let receipt = store.update(cancel, &mut |tx| {
        if let Some(previous) = tx.accepted_request(&input.request_id)? {
            if previous.canonical != canonical {
                return Err(reject(
                    409,
                    "request-conflict",
                    "请求标识已用于不同的任务输入",
                ));
            }
            submission = Some((previous, true));
            return Ok(());
        }
        input.validate_tools()?;
        readiness
            .as_ref()
            .map_err(|error| reject(error.status, error.code, error.message))?;
        if store.write_faulted() {
            return Err(reject(
                503,
                "record-storage-unavailable",
                "运行状态写入失败，已停止派发任务",
            ));
        }
        if tx.queued_count()? >= limits.queue_capacity {
            return Err(reject(429, "queue-full", "任务队列已满，请稍后重试"));
        }

        let mut entropy = [0; 32];
        getrandom::fill(&mut entropy).map_err(|err| io::Error::other(err.to_string()))?;
        let task_id = format!(
            "{:032x}",
            u128::from_be_bytes(entropy[..16].try_into().unwrap())
        );
        let run_id = format!(
            "{:032x}",
            u128::from_be_bytes(entropy[16..].try_into().unwrap())
        );
        let at = OffsetDateTime::now_utc()
            .format(&Rfc3339)
            .map_err(io::Error::other)?;
        let run = QueuedBatch::new(&input, &canonical, &task_id, &run_id, &at, limits);
        submission = Some((tx.insert_batch(&run)?, false));
        Ok(())
    })?;
    let (accepted, duplicate) = submission.expect("successful admission returns committed facts");
    Ok(Submission {
        accepted,
        duplicate,
        receipt,
    })
}
