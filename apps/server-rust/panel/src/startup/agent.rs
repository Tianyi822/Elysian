use super::{DockerBatchTools, Result};
use crate::{
    database::containers::Service as DatabaseService,
    docker::Docker,
    harness::{
        batch::pool::{BatchPool, DispatchGate, DispatchPermit},
        model::{CompletionClient, Store as ModelProfiles},
        model_runtime::ModelRuntime,
        reconciliation::{
            DomainFuture, DomainTasks, Intent, Reference, TaskObservation, TaskOutcome,
            TaskProgress,
        },
        sessionstore::sqlite::SqliteStore,
        state::batch::{BatchLimits, BatchRejection},
        state::batch_execution::{ExecutionEvidence, Failure},
    },
    maintenance::{Error as MaintenanceError, Maintenance},
    platform::{Platform, SystemSource, capacity::HostCapacity},
    task_records::State as TaskState,
    tools::{Catalogs, DatabaseTools, FileTools, Registry, SecurityTools, docker::ReadTools},
    websites::Websites,
};
use elysian_agent_worker::process::Options;
use nix::fcntl::OFlag;
use serde::Deserialize;
use serde_json::value::RawValue;
use std::{
    fs::OpenOptions,
    io::{self, Read},
    os::unix::fs::OpenOptionsExt,
    path::Path,
    sync::Arc,
};
use tokio_util::sync::CancellationToken;

impl DomainTasks for DatabaseService {
    fn inspect(&self, reference: &Reference) -> io::Result<Option<TaskObservation>> {
        let Some(task) = self
            .observe_provision(reference)
            .map_err(database_task_error)?
        else {
            return Ok(None);
        };
        let progress = (task.state == TaskState::Running).then(|| TaskProgress {
            state: "running",
            message: if task.message.is_empty() {
                "正在部署数据库".into()
            } else {
                task.message.clone()
            },
            updated_at: task.updated_at,
        });
        let outcome = match task.state {
            TaskState::Running => TaskOutcome::Running,
            TaskState::Succeeded => TaskOutcome::Succeeded,
            TaskState::Failed => {
                let fallback = ("domain-task-failed", "域任务执行失败，请检查任务日志");
                let (code, message) = if task.code.is_empty() || task.message.is_empty() {
                    fallback
                } else {
                    (task.code.as_str(), task.message.as_str())
                };
                let mut failure = Failure::new(code, message);
                let proof = match task.effect.as_str() {
                    "not-dispatched" => Some(("not-started", "none", "preflight")),
                    "no-change" => Some(("finished", "none", "")),
                    "partial" => Some(("finished", "confirmed", task.stage.as_str())),
                    _ => None,
                };
                failure.evidence = proof.map(|(execution, changes, stage)| {
                    Box::new(ExecutionEvidence {
                        execution: execution.into(),
                        changes: changes.into(),
                        recovery: "correct".into(),
                        stage: stage.into(),
                        ..Default::default()
                    })
                });
                TaskOutcome::Failed(failure)
            }
            TaskState::Unknown => TaskOutcome::Unknown(Failure::new(
                if task.code.is_empty() {
                    "domain-task-unknown"
                } else {
                    &task.code
                },
                if task.message.is_empty() {
                    "任务结果未确认，须核实实际状态，禁止自动重投"
                } else {
                    &task.message
                },
            )),
        };
        Ok(Some(TaskObservation {
            reference: task.reference,
            outcome,
            receipt: task.receipt,
            progress,
        }))
    }

    fn cancel<'a>(&'a self, reference: &'a Reference) -> DomainFuture<'a, ()> {
        Box::pin(async move {
            self.cancel_provision(reference)
                .map_err(database_task_error)
        })
    }

    fn seal<'a>(
        &'a self,
        reference: &'a Reference,
        arguments: &'a RawValue,
        cancel: &'a CancellationToken,
    ) -> DomainFuture<'a, Reference> {
        Box::pin(async move {
            self.seal_unaccepted_provision(reference, arguments, cancel)
                .await
                .map_err(database_task_error)
        })
    }

    fn reconcile(
        self: Arc<Self>,
        intent: Intent,
        arguments: Box<RawValue>,
    ) -> DomainFuture<'static, ()> {
        Box::pin(async move {
            let domain = self.clone();
            self.track_write(None, async move {
                domain
                    .reconcile_provision(
                        intent.id,
                        &intent.task,
                        &arguments,
                        intent.decision,
                        intent.evidence,
                    )
                    .await
            })
            .await
            .map_err(database_task_error)?
            .map_err(database_task_error)
        })
    }
}

fn database_task_error(error: crate::database::containers::Error) -> io::Error {
    io::Error::other(error.1)
}

pub(super) struct TaskDomains {
    pub databases: Option<Arc<DatabaseService>>,
    pub websites: Option<Arc<Websites>>,
}

impl TaskDomains {
    fn databases(&self) -> io::Result<&Arc<DatabaseService>> {
        self.databases.as_ref().ok_or_else(task_unavailable)
    }

    fn websites(&self) -> io::Result<&Arc<Websites>> {
        self.websites.as_ref().ok_or_else(task_unavailable)
    }
}

impl DomainTasks for TaskDomains {
    fn inspect(&self, reference: &Reference) -> io::Result<Option<TaskObservation>> {
        match reference.domain.as_str() {
            "database-provision" => self.databases()?.inspect(reference),
            "website" => self.websites()?.observe_agent_task(reference),
            _ => Err(task_unavailable()),
        }
    }

    fn cancel<'a>(&'a self, reference: &'a Reference) -> DomainFuture<'a, ()> {
        Box::pin(async move {
            match reference.domain.as_str() {
                "database-provision" => self.databases()?.cancel(reference).await,
                "website" => self.websites()?.cancel_agent_task(reference).await,
                _ => Err(task_unavailable()),
            }
        })
    }

    fn seal<'a>(
        &'a self,
        reference: &'a Reference,
        arguments: &'a RawValue,
        cancel: &'a CancellationToken,
    ) -> DomainFuture<'a, Reference> {
        Box::pin(async move {
            match reference.domain.as_str() {
                "database-provision" => self.databases()?.seal(reference, arguments, cancel).await,
                _ => Err(task_unavailable()),
            }
        })
    }

    fn reconcile(
        self: Arc<Self>,
        intent: Intent,
        arguments: Box<RawValue>,
    ) -> DomainFuture<'static, ()> {
        Box::pin(async move {
            match intent.task.domain.as_str() {
                "database-provision" => {
                    self.databases()?.clone().reconcile(intent, arguments).await
                }
                "website" => tokio::task::spawn_blocking(move || {
                    let task = self.websites()?.observe_agent_task(&intent.task)?;
                    if task.is_some_and(|task| {
                        matches!(
                            task.outcome,
                            TaskOutcome::Succeeded | TaskOutcome::Failed(_)
                        )
                    }) {
                        Ok(())
                    } else {
                        Err(io::Error::other("网站任务尚无可核实的结束回执"))
                    }
                })
                .await
                .map_err(io::Error::other)?,
                _ => Err(task_unavailable()),
            }
        })
    }
}

fn task_unavailable() -> io::Error {
    io::Error::other("域任务核实暂不可用，资源保护保留")
}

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

pub(super) struct DomainServices {
    pub files: Option<FileTools>,
    pub security: Option<SecurityTools>,
    pub databases: Option<Arc<DatabaseService>>,
    pub websites: Option<Arc<Websites>>,
}

pub(super) async fn assemble(
    root: &Path,
    docker: Docker,
    maintenance: Option<Maintenance>,
    limits: BatchLimits,
    profiles: Option<ModelProfiles>,
    services: DomainServices,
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
        let host_capacity = HostCapacity::new(Arc::new(SystemSource));
        let databases = services
            .databases
            .map(|service| DatabaseTools::new(service, host_capacity.clone()));
        let catalogs = Catalogs::new_with_host_services(
            Registry::new(runtime.dispatch_authorizer().authority(), Vec::new()),
            Platform::new(Arc::new(SystemSource), root.into()),
            services.files,
            ReadTools::new(docker).with_capacity(host_capacity),
            services.security,
            databases,
            services.websites,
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
