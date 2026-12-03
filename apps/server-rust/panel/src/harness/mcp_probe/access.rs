use super::{
    BatchService, Store, UpdateError, blocking, commit, failed, from_mcp, not_committed, stamp,
    valid_request,
};
use crate::{
    execution_config,
    harness::sessionstore::ProbeUpdate,
    mcp::{ProbeCommand, Server, probe_container},
};
use elysian_execution::{
    engine::{
        DirectoryGrant, Engine, Mode, Request,
        runtime::{Environment, Error, Progress},
    },
    network::{Endpoint, Scope},
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, value::RawValue};
use sha2::{Digest, Sha256};
use std::{
    io,
    sync::{
        Arc,
        atomic::{AtomicI64, Ordering},
    },
    time::Duration,
};
use tokio::{
    sync::oneshot,
    time::{Instant, sleep, timeout},
};
use tokio_util::sync::CancellationToken;

const REASON: &str = "仅允许这次目录探测；完成后关闭 MCP 容器";
const INVALID_AUTHORITY: &str = "MCP 探测执行缺少匹配的确认事实";

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct Decision {
    #[serde(default)]
    request_id: String,
    #[serde(default)]
    expected_version: i32,
    #[serde(default)]
    expected_digest: String,
    #[serde(default)]
    decision: String,
}

pub(crate) async fn request(
    service: BatchService,
    store: Arc<Store>,
    engine: Engine,
    execution: Option<Arc<execution_config::Store>>,
    id: String,
    revision: i32,
    request_id: String,
) -> Result<Box<RawValue>, UpdateError> {
    if !valid_request(&request_id) {
        return Err(failed(
            400,
            "invalid-request-id",
            "探测申请需要有效请求编号",
        ));
    }
    let _permit = service
        .admit_chat_write()
        .await
        .map_err(|e| failed(e.status, e.code, e.message))?;
    let (server, previous) = blocking({
        let (service, store, id, request_id) = (
            service.clone(),
            store.clone(),
            id.clone(),
            request_id.clone(),
        );
        move || {
            let server = store.active_revision(&id, revision).map_err(from_mcp)?;
            if server.transport != "stdio" {
                return Err(from_mcp(crate::mcp::Error::new(
                    400,
                    "probe-runtime-unavailable",
                    "容器探测或受管执行器不可用",
                )));
            }
            if service.store().mcp_revoked(&id, revision.into())? {
                return Err(from_mcp(crate::mcp::Error::new(
                    400,
                    "capability-revoked",
                    "该 MCP 服务修订已显式撤销",
                )));
            }
            let previous = service
                .store()
                .find_mcp_probe_request(&id, revision, &request_id)?;
            Ok((server, previous))
        }
    })
    .await?;
    if let Some(previous) = previous {
        return Ok(previous);
    }
    let spec = blocking(move || {
        store
            .probe_command(&id, revision, execution.as_deref())
            .map_err(from_mcp)
    })
    .await?;
    validate_directories(&engine, &spec.directories).await?;
    let cancel = service.shutdown().child_token();
    let mut environment = tokio::select! {
        biased;
        () = cancel.cancelled() => Err(Error::Cancelled),
        result = timeout(Duration::from_secs(30), engine.resolve_mcp_runtime(&spec.image)) => {
            result.unwrap_or(Err(Error::Engine))
        }
    }
    .map_err(runtime_problem)?;
    environment.profile.timeout_seconds = 60;
    environment.profile.command = spec.command;
    let id = format!(
        "probe-{}",
        crate::random_id::uuid_v4()
            .map_err(io::Error::other)
            .map_err(not_committed)?
    );
    let created = stamp().map_err(not_committed)?;
    let proposal = proposal(
        &server,
        &id,
        &request_id,
        &created,
        &environment,
        &spec.directories,
        &spec.network,
    )
    .map_err(not_committed)?;
    let (record, _) = commit(&service, &cancel, move |tx| {
        tx.create_mcp_probe_request(proposal)
    })
    .await?;
    Ok(record)
}

pub(crate) async fn decide(
    service: BatchService,
    store: Arc<Store>,
    engine: Engine,
    execution: Option<Arc<execution_config::Store>>,
    id: String,
    input: Decision,
) -> Result<(Box<RawValue>, bool), UpdateError> {
    if !valid_request(&input.request_id)
        || !matches!(input.decision.as_str(), "allow-once" | "deny")
    {
        return Err(failed(
            400,
            "invalid-probe-decision",
            "探测只能仅本次允许或拒绝，并须提供请求编号",
        ));
    }
    let permit = service
        .admit_chat_write()
        .await
        .map_err(|e| failed(e.status, e.code, e.message))?;
    let prior = blocking({
        let (service, id) = (service.clone(), id.clone());
        move || {
            service
                .store()
                .mcp_probe_request(&id)
                .and_then(|raw| decode(&raw))
        }
    })
    .await?;
    let (server, revision) = identity(&prior).map_err(not_committed)?;
    let server = server.to_owned();
    blocking({
        let (service, store, server) = (service.clone(), store.clone(), server.clone());
        move || {
            store.active_revision(&server, revision).map_err(from_mcp)?;
            if service.store().mcp_revoked(&server, revision.into())? {
                return Err(from_mcp(crate::mcp::Error::new(
                    400,
                    "capability-revoked",
                    "该 MCP 服务修订已显式撤销",
                )));
            }
            Ok(())
        }
    })
    .await?;
    if input.decision == "allow-once"
        && prior["state"] == "waiting"
        && prior["digest"] == input.expected_digest
        && prior["version"] == input.expected_version
    {
        let spec = blocking({
            let (store, server, execution) = (store.clone(), server.clone(), execution.clone());
            move || {
                store
                    .probe_command(&server, revision, execution.as_deref())
                    .map_err(from_mcp)
            }
        })
        .await?;
        approved(&prior, &spec).map_err(not_committed)?;
        validate_directories(&engine, &spec.directories).await?;
    }
    let (send, receive) = oneshot::channel();
    let worker = service.clone();
    service
        .spawn_probe(async move {
            let _permit = permit;
            let cancel = worker.shutdown().child_token();
            let update = ProbeUpdate::Decision {
                request: input.request_id,
                version: input.expected_version,
                digest: input.expected_digest,
                decision: input.decision,
            };
            let decision = commit(&worker, &cancel, {
                let id = id.clone();
                move |tx| tx.update_mcp_probe_request(&id, update, &stamp()?)
            })
            .await;
            let (record, start, watermark) = match decision {
                Ok(((record, start), receipt)) => (record, start, receipt.watermark),
                Err(error) => {
                    let _ = send.send(Err(error));
                    return;
                }
            };
            let document = decode(&record);
            let active = document.as_ref().is_ok_and(|probe| {
                matches!(probe["state"].as_str(), Some("preparing" | "running"))
            });
            let _ = send.send(Ok((record, active)));
            if start {
                let work = AuthorizedProbe {
                    service: worker,
                    store,
                    engine,
                    execution,
                    id,
                    server,
                    revision,
                    cancel,
                };
                work.run(watermark, document).await;
            }
        })
        .map_err(|e| failed(e.status, e.code, e.message))?;
    receive
        .await
        .map_err(|e| not_committed(io::Error::other(e)))?
}

struct AuthorizedProbe {
    service: BatchService,
    store: Arc<Store>,
    engine: Engine,
    execution: Option<Arc<execution_config::Store>>,
    id: String,
    server: String,
    revision: i32,
    cancel: CancellationToken,
}

impl AuthorizedProbe {
    async fn run(self, watermark: i64, document: io::Result<Value>) {
        let result = async {
            self.replicated(watermark).await?;
            let document = document.map_err(|_| ExecutionError::Probe)?;
            let work = self.execute(&document);
            tokio::pin!(work);
            tokio::select! {
                result = &mut work => result,
                () = self.monitor(&document["digest"]) => {
                    self.cancel.cancel();
                    work.await
                }
            }
        }
        .await;
        let action = match result {
            Ok(catalog) => ProbeUpdate::Finished {
                unknown: false,
                cancelled: false,
                error: None,
                catalog: Some(catalog),
            },
            Err(error) => ProbeUpdate::Finished {
                unknown: matches!(error, ExecutionError::Unknown),
                cancelled: self.cancel.is_cancelled(),
                error: match error {
                    ExecutionError::Runtime => Some("MCP 运行镜像准备失败"),
                    ExecutionError::Storage => Some("运行记录尚未确认，MCP 探测已停止"),
                    _ => None,
                },
                catalog: None,
            },
        };
        let id = self.id;
        if let Err(error) = commit(&self.service, &CancellationToken::new(), move |tx| {
            tx.update_mcp_probe_request(&id, action, &stamp()?)
        })
        .await
        {
            eprintln!("MCP 探测结算失败：{error}");
        }
        self.service.wake();
    }

    async fn execute(&self, document: &Value) -> Result<Value, ExecutionError> {
        let work = self.probe_spec().await?;
        let environment = approved(document, &work).map_err(|_| ExecutionError::Probe)?;
        let digest = &document["digest"];
        self.verify(digest).await?;

        let mut reported = None;
        let ready = AtomicI64::new(-1);
        self.engine
            .ensure_runtime(&environment, &self.cancel, |progress| {
                let now = Instant::now();
                let publish = progress.state == "ready"
                    || reported
                        .is_none_or(|at| now.duration_since(at) >= Duration::from_millis(250));
                if publish {
                    reported = Some(now);
                }
                let ready = &ready;
                async move {
                    if publish {
                        let receipt = self.progress(progress).await?;
                        if progress.state == "ready" {
                            ready.store(receipt, Ordering::Relaxed);
                        }
                    }
                    Ok(())
                }
            })
            .await
            .map_err(|error| match error {
                Error::PullUnknown => ExecutionError::Unknown,
                _ => ExecutionError::Runtime,
            })?;
        let ready = ready.load(Ordering::Relaxed);
        if ready < 0 {
            return Err(ExecutionError::Storage);
        }
        self.replicated(ready).await?;
        self.verify(digest).await?;
        let work = self.probe_spec().await?;
        approved(document, &work).map_err(|_| ExecutionError::Probe)?;
        let request = Request {
            identity: self.id.clone(),
            server_revision: Some((self.server.clone(), self.revision)),
            profile: environment.limits(),
            mode: Mode::Stdio,
            command: work.command,
            environment: work.environment,
            directories: work.directories,
            network: work.network,
        };
        let catalog = probe_container(&self.engine, request, &self.cancel)
            .await
            .map_err(|error| {
                if error.code == "mcp-close-unconfirmed" {
                    ExecutionError::Unknown
                } else {
                    ExecutionError::Probe
                }
            })?;
        self.verify(digest).await?;
        blocking({
            let (store, server, revision) =
                (self.store.clone(), self.server.clone(), self.revision);
            move || {
                let catalog = store
                    .save_catalog(&server, revision, catalog)
                    .map_err(from_mcp)?;
                serde_json::to_value(catalog.public(&server)).map_err(io::Error::other)
            }
        })
        .await
        .map_err(|_| ExecutionError::Storage)
    }

    async fn probe_spec(&self) -> Result<ProbeCommand, ExecutionError> {
        let (store, server, revision, execution) = (
            self.store.clone(),
            self.server.clone(),
            self.revision,
            self.execution.clone(),
        );
        blocking(move || {
            store
                .probe_command(&server, revision, execution.as_deref())
                .map_err(from_mcp)
        })
        .await
        .map_err(|_| ExecutionError::Probe)
    }

    async fn replicated(&self, watermark: i64) -> Result<(), ExecutionError> {
        timeout(
            Duration::from_secs(60),
            self.service
                .store()
                .await_replicated(watermark, &self.cancel),
        )
        .await
        .map_err(|_| ExecutionError::Storage)?
        .map_err(|_| ExecutionError::Storage)
    }

    async fn verify(&self, digest: &Value) -> Result<(), ExecutionError> {
        if self.cancel.is_cancelled() || !self.service.storage_ready() {
            return Err(ExecutionError::Storage);
        }
        let (service, store) = (self.service.clone(), self.store.clone());
        let (id, server, revision, digest) = (
            self.id.clone(),
            self.server.clone(),
            self.revision,
            digest.clone(),
        );
        blocking(move || {
            service.store().verify_mcp_probe(&id, &server, revision)?;
            let record = decode(&service.store().mcp_probe_request(&id)?)?;
            if record["digest"] != digest
                || record["decision"] != "allow-once"
                || !matches!(record["state"].as_str(), Some("preparing" | "running"))
            {
                return Err(io::Error::other(INVALID_AUTHORITY));
            }
            store.active_revision(&server, revision).map_err(from_mcp)?;
            Ok(())
        })
        .await
        .map_err(|_| ExecutionError::Probe)
    }

    async fn monitor(&self, digest: &Value) {
        loop {
            sleep(Duration::from_millis(250)).await;
            if self.verify(digest).await.is_err() {
                return;
            }
        }
    }

    async fn progress(&self, progress: Progress) -> Result<i64, Error> {
        let id = self.id.clone();
        let (_, receipt) = commit(&self.service, &self.cancel, move |tx| {
            tx.update_mcp_probe_request(
                &id,
                ProbeUpdate::Progress(serde_json::to_value(progress)?),
                &stamp()?,
            )
        })
        .await
        .map_err(|_| Error::Progress)?;
        Ok(receipt.watermark)
    }
}

enum ExecutionError {
    Probe,
    Runtime,
    Storage,
    Unknown,
}

fn decode(raw: &RawValue) -> io::Result<Value> {
    serde_json::from_str(raw.get()).map_err(io::Error::other)
}

fn identity(value: &Value) -> io::Result<(&str, i32)> {
    value["serverId"]
        .as_str()
        .zip(
            value["serverRevision"]
                .as_i64()
                .and_then(|revision| i32::try_from(revision).ok()),
        )
        .ok_or_else(|| io::Error::other(INVALID_AUTHORITY))
}

fn approved(value: &Value, spec: &ProbeCommand) -> io::Result<Environment> {
    let env: Environment = serde_json::from_value(value["environment"].clone())?;
    let access = &value["access"];
    let profile = &env.profile;
    if value["command"] != serde_json::to_value(&spec.command)?
        || profile.command != spec.command
        || profile.image != spec.image
        || profile.id != "runtime-mcp"
        || profile.revision != 1
        || profile.runtime != "bash"
        || !profile.enabled
        || profile.timeout_seconds != 60
        || profile.cpu_millis != 500
        || profile.memory_bytes != 256 << 20
        || profile.pids != 64
        || env.version != "configured"
        || !matches!(env.platform.as_str(), "linux/amd64" | "linux/arm64")
        || access["kind"] != "mcp"
        || access["revision"] != 1
        || access["sessionAllowed"] != false
        || access["digest"] != value["digest"]
        || access["scopeKey"] != value["digest"]
        || access["runtime"] != serde_json::to_value(approval_runtime(&env))?
        || serde_json::from_value::<Option<Vec<DirectoryGrant>>>(access["directories"].clone())?
            .unwrap_or_default()
            != spec.directories
        || serde_json::from_value::<Option<Vec<Endpoint>>>(access["network"].clone())?
            .unwrap_or_default()
            != spec.network.endpoints()
        || serde_json::from_value::<Option<Vec<String>>>(access["privateCidrs"].clone())?
            .unwrap_or_default()
            != spec.network.private_cidrs()
        || !(access["resources"].is_null()
            || access["resources"].as_array().is_some_and(Vec::is_empty))
    {
        return Err(io::Error::other(INVALID_AUTHORITY));
    }
    Ok(env)
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ApprovalRuntime<'a> {
    name: &'a str,
    image: &'a str,
    platform: &'a str,
    requires_download: bool,
}

fn approval_runtime(env: &Environment) -> ApprovalRuntime<'_> {
    ApprovalRuntime {
        name: &env.profile.name,
        image: &env.profile.image,
        platform: &env.platform,
        requires_download: env.requires_download,
    }
}

fn proposal(
    server: &Server,
    id: &str,
    request: &str,
    created: &str,
    environment: &Environment,
    directories: &[DirectoryGrant],
    network: &Scope,
) -> io::Result<Value> {
    // Match the Go structs' field order for the immutable approval digest.
    #[derive(Serialize)]
    #[serde(rename_all = "camelCase")]
    struct Access<'a> {
        revision: i32,
        digest: &'a str,
        scope_key: &'a str,
        kind: &'a str,
        directories: &'a [DirectoryGrant],
        network: &'a [Endpoint],
        private_cidrs: &'a [String],
        resources: [(); 0],
        runtime: ApprovalRuntime<'a>,
        session_allowed: bool,
        reason: &'a str,
    }
    #[derive(Serialize)]
    #[serde(rename_all = "camelCase")]
    struct Proposal<'a> {
        id: &'a str,
        version: i32,
        request_id: &'a str,
        server_id: &'a str,
        server_revision: i32,
        server_name: &'a str,
        state: &'a str,
        digest: &'a str,
        created_at: &'a str,
        access: Access<'a>,
        command: &'a [String],
        environment: &'a Environment,
    }
    #[derive(Serialize)]
    #[serde(rename_all = "PascalCase")]
    struct Fingerprint<'a> {
        server: &'a Server,
        request: &'a Proposal<'a>,
    }
    let mut proposal = Proposal {
        id,
        version: 1,
        request_id: request,
        server_id: &server.id,
        server_revision: server.revision,
        server_name: &server.name,
        state: "waiting",
        digest: "",
        created_at: created,
        access: Access {
            revision: 1,
            digest: "",
            scope_key: "",
            kind: "mcp",
            directories,
            network: network.endpoints(),
            private_cidrs: network.private_cidrs(),
            resources: [],
            runtime: approval_runtime(environment),
            session_allowed: false,
            reason: REASON,
        },
        command: &environment.profile.command,
        environment,
    };
    let encoded = serde_json::to_string(&Fingerprint {
        server,
        request: &proposal,
    })?;
    let digest = format!(
        "{:x}",
        Sha256::digest(elysian_go_compat::escape_json_for_go(&encoded).as_bytes())
    );
    proposal.digest = &digest;
    proposal.access.digest = &digest;
    proposal.access.scope_key = &digest;
    serde_json::to_value(&proposal).map_err(io::Error::other)
}

async fn validate_directories(
    engine: &Engine,
    directories: &[DirectoryGrant],
) -> Result<(), UpdateError> {
    engine.validate_directories(directories).await.map_err(|_| {
        failed(
            400,
            "execution-directory",
            "授权目录不在受信业务挂载根下，或包含不安全的条目",
        )
    })
}

fn runtime_problem(error: Error) -> UpdateError {
    match error {
        Error::InvalidImage => failed(
            400,
            "execution-runtime-image",
            "MCP 容器镜像必须固定仓库名和完整摘要",
        ),
        Error::ImageMismatch => failed(
            409,
            "execution-runtime-image",
            "MCP 镜像仓库返回的摘要与申请不符",
        ),
        Error::Platform => failed(
            400,
            "execution-runtime-platform",
            "官方运行环境仅支持 Linux amd64 或 arm64",
        ),
        Error::Cancelled => not_committed(from_mcp(crate::mcp::CANCELLED)),
        _ => failed(503, "execution-unavailable", "无法核验 MCP 镜像运行环境"),
    }
}
