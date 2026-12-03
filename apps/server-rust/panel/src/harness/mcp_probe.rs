use super::{
    batch::pool::BatchService,
    reconciliation::commit,
    sessionstore::UpdateError,
    state::{batch::reject, stamp},
};
use crate::mcp::{self, Catalog, Store};
use serde_json::value::RawValue;
use std::{io, sync::Arc, time::Duration};
use tokio::time::{Instant, timeout_at};
use tokio_util::sync::CancellationToken;

pub(crate) use access::{Decision, decide, request};

mod access;

#[cfg(test)]
mod tests;

pub(crate) async fn probe(
    service: BatchService,
    store: Arc<Store>,
    id: String,
    revision: i32,
) -> Result<Catalog, UpdateError> {
    let cancel = service.shutdown().child_token();
    let _cancel_on_disconnect = cancel.clone().drop_guard();
    let task = service
        .spawn_probe({
            let service = service.clone();
            async move { run(&service, store, id, revision, cancel).await }
        })
        .map_err(|e| failed(e.status, e.code, e.message))?;
    task.await
        .map_err(|error| not_committed(io::Error::other(error)))?
}

async fn run(
    service: &BatchService,
    store: Arc<Store>,
    id: String,
    revision: i32,
    cancel: CancellationToken,
) -> Result<Catalog, UpdateError> {
    blocking({
        let (store, id) = (store.clone(), id.clone());
        move || store.check_probe(&id, revision).map_err(from_mcp)
    })
    .await?;
    let _permit = service
        .admit_chat_write()
        .await
        .map_err(|e| failed(e.status, e.code, e.message))?;
    let lease = format!(
        "probe-{}",
        crate::random_id::uuid_v4()
            .map_err(io::Error::other)
            .map_err(not_committed)?
    );
    let (_, receipt) = commit(service, &cancel, {
        let (id, lease) = (id.clone(), lease.clone());
        move |tx| tx.begin_mcp_probe(&lease, &id, revision, &stamp()?)
    })
    .await?;

    let deadline = Instant::now() + Duration::from_secs(60);
    let result = async {
        timeout_at(
            deadline,
            service.store().await_replicated(receipt.watermark, &cancel),
        )
        .await
        .ok()
        .and_then(Result::ok)
        .ok_or_else(|| {
            failed(
                503,
                "record-storage-unavailable",
                "记录存储不可用，派发已暂停",
            )
        })?;
        if !service.storage_ready() {
            return Err(failed(
                503,
                "record-storage-unavailable",
                "记录存储不可用，派发已暂停",
            ));
        }
        blocking({
            let (service, lease, id) = (service.clone(), lease.clone(), id.clone());
            move || service.store().verify_mcp_probe(&lease, &id, revision)
        })
        .await?;
        Ok(store
            .clone()
            .probe(id.clone(), revision, &cancel, deadline)
            .await)
    }
    .await;
    let unknown = matches!(&result, Ok(Err(error)) if error.code == "mcp-close-unconfirmed");
    let (allowed, _) = commit(service, &CancellationToken::new(), {
        let id = id.clone();
        move |tx| tx.finish_mcp_probe(&lease, &id, revision, unknown, &stamp()?)
    })
    .await?;
    service.wake();
    if unknown {
        return Err(failed(
            503,
            "mcp-probe-stop-unconfirmed",
            "MCP 探测停止结果未确认，资源租约保持未知",
        ));
    }
    let catalog = result?.map_err(from_mcp).map_err(not_committed)?;
    if cancel.is_cancelled() {
        return Err(not_committed(from_mcp(mcp::CANCELLED)));
    }
    if !allowed {
        return Err(failed(
            400,
            "capability-revoked",
            "该 MCP 服务修订已显式撤销",
        ));
    }
    blocking(move || store.save_catalog(&id, revision, catalog).map_err(from_mcp)).await
}

pub(crate) async fn reconcile(
    service: BatchService,
    lease: String,
    evidence: String,
    decision: String,
) -> Result<Box<RawValue>, UpdateError> {
    if evidence.trim().is_empty() || evidence.len() > 8192 || decision != "confirmed-stopped" {
        return Err(failed(
            400,
            "invalid-reconciliation",
            "探测租约核实必须提供外部停止证据与 confirmed-stopped 决定",
        ));
    }
    let cancel = service.shutdown().child_token();
    let _cancel_on_disconnect = cancel.clone().drop_guard();
    let permit = service
        .admit_chat_write()
        .await
        .map_err(|e| failed(e.status, e.code, e.message))?;
    let task = service
        .spawn_probe({
            let service = service.clone();
            async move {
                let _permit = permit;
                let (document, _) = commit(&service, &cancel, move |tx| {
                    tx.reconcile_probe_lease(&lease, &evidence, &decision, &stamp()?)
                })
                .await?;
                service.wake();
                Ok(document)
            }
        })
        .map_err(|e| failed(e.status, e.code, e.message))?;
    task.await
        .map_err(|error| not_committed(io::Error::other(error)))?
}

pub(crate) async fn cancel_request(
    service: BatchService,
    id: String,
    request_id: String,
) -> Result<Box<RawValue>, UpdateError> {
    if !valid_request(&request_id) {
        return Err(failed(
            400,
            "invalid-request-id",
            "取消探测需要有效请求编号",
        ));
    }
    let cancel = service.shutdown().child_token();
    let _cancel_on_disconnect = cancel.clone().drop_guard();
    let _permit = service
        .admit_chat_write()
        .await
        .map_err(|e| failed(e.status, e.code, e.message))?;
    let (document, _) = commit(&service, &cancel, move |tx| {
        tx.cancel_mcp_probe_request(&id, &request_id, &stamp()?)
    })
    .await?;
    service.wake();
    Ok(document)
}

fn valid_request(id: &str) -> bool {
    !id.is_empty() && id.len() <= 128 && id.trim() == id && !id.contains(['\0', '\r', '\n'])
}

async fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> io::Result<T> + Send + 'static,
) -> Result<T, UpdateError> {
    tokio::task::spawn_blocking(work)
        .await
        .map_err(io::Error::other)
        .and_then(|result| result)
        .map_err(not_committed)
}

fn from_mcp(error: mcp::Error) -> io::Error {
    reject(error.status, error.code, error.message)
}

fn failed(status: u16, code: &'static str, message: &'static str) -> UpdateError {
    not_committed(reject(status, code, message))
}

fn not_committed(error: io::Error) -> UpdateError {
    UpdateError::NotCommitted(error)
}
