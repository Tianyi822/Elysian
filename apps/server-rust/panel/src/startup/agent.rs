use super::{DockerBatchTools, Result};
use crate::{
    docker::Docker,
    harness::{
        batch::pool::{BatchPool, DispatchGate, DispatchPermit},
        model::{CompletionClient, Store as ModelProfiles},
        model_runtime::ModelRuntime,
        sessionstore::sqlite::SqliteStore,
        state::batch::{BatchLimits, BatchRejection},
    },
    maintenance::{Error as MaintenanceError, Maintenance},
    platform::{Platform, SystemSource},
    tools::{Catalogs, Registry, docker::ReadTools},
};
use elysian_agent_worker::process::Options;
use nix::fcntl::OFlag;
use serde::Deserialize;
use std::{
    fs::OpenOptions,
    io::{self, Read},
    os::unix::fs::OpenOptionsExt,
    path::Path,
    sync::Arc,
};

pub(super) fn limits(root: &Path) -> io::Result<BatchLimits> {
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Config {
        version: u32,
        concurrency: usize,
    }
    let path = root.join("config/agent/runtime.json");
    let invalid = |message: &'static str| io::Error::new(io::ErrorKind::InvalidData, message);
    let file = match OpenOptions::new()
        .read(true)
        .custom_flags((OFlag::O_NOFOLLOW | OFlag::O_NONBLOCK).bits())
        .open(&path)
    {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(BatchLimits::default()),
        Err(error) if error.raw_os_error() == Some(nix::errno::Errno::ELOOP as i32) => {
            return Err(invalid("Agent 运行配置必须为不超过 4 KiB 的普通文件"));
        }
        Err(error) => {
            return Err(io::Error::other(format!(
                "读取 Agent 运行配置失败：{error}"
            )));
        }
    };
    let meta = file.metadata()?;
    if !meta.is_file() || meta.len() > 4096 {
        return Err(invalid("Agent 运行配置必须为不超过 4 KiB 的普通文件"));
    }
    let mut body = Vec::new();
    file.take(4097).read_to_end(&mut body)?;
    if body.len() > 4096 {
        return Err(invalid("Agent 运行配置不得超过 4 KiB"));
    }
    let config: Config = serde_json::from_slice(&body).map_err(|error| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("Agent 运行配置格式无效：{error}"),
        )
    })?;
    if config.version != 1 || !(1..=4).contains(&config.concurrency) {
        return Err(invalid(
            "Agent 运行配置 version 必须为 1，concurrency 必须为 1 至 4 的整数",
        ));
    }
    Ok(BatchLimits {
        concurrency: config.concurrency,
        ..Default::default()
    })
}

pub(super) async fn assemble(
    root: &Path,
    docker: Docker,
    maintenance: Option<Maintenance>,
    limits: BatchLimits,
    profiles: Option<ModelProfiles>,
) -> Result<(BatchPool, Option<ModelRuntime>)> {
    let database = root.join("data/harness.sqlite");
    let store = tokio::task::spawn_blocking(move || -> Result<_> {
        let store = SqliteStore::open(&database)?;
        ModelRuntime::recover_at_start(&store)?;
        Ok(Arc::new(store))
    })
    .await??;
    let tools = Arc::new(DockerBatchTools::new(docker.clone(), maintenance.clone()));
    let gate = dispatch_gate(maintenance);
    let options = Options::current()?;
    if let Some(profiles) = profiles {
        let runtime = ModelRuntime::new(
            store.clone(),
            profiles,
            CompletionClient::default(),
            gate.clone(),
        );
        let catalogs = Catalogs::new_with_docker(
            Registry::new(runtime.dispatch_authorizer().authority(), Vec::new()),
            Platform::new(Arc::new(SystemSource), root.into()),
            ReadTools::new(docker),
        );
        let pool = BatchPool::open_with_chat(
            store,
            tools,
            options,
            limits,
            gate,
            runtime.clone(),
            catalogs,
        )?;
        Ok((pool, Some(runtime)))
    } else {
        Ok((BatchPool::open(store, tools, options, limits, gate)?, None))
    }
}

fn dispatch_gate(maintenance: Option<Maintenance>) -> DispatchGate {
    Arc::new(move || {
        let maintenance = maintenance.clone();
        Box::pin(async move {
            let Some(maintenance) = maintenance else {
                return Ok(Box::new(()) as DispatchPermit);
            };
            let guard = maintenance.try_admit().await.map_err(|error| match error {
                MaintenanceError::Active | MaintenanceError::Busy => BatchRejection {
                    status: 409,
                    code: "maintenance-active",
                    message: "面板正在维护，任务派发和审批恢复已冻结",
                },
                MaintenanceError::State(_) => BatchRejection {
                    status: 503,
                    code: "maintenance-unavailable",
                    message: "面板维护状态暂不可用",
                },
            })?;
            Ok(Box::new(guard) as DispatchPermit)
        })
    })
}
