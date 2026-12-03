use super::{DockerBatchTools, Result};
use crate::{
    container_apps::{self, Service as ContainerApps, TOOL_DOMAIN as BUILD_DOMAIN},
    database::{containers::Service as DatabaseService, legacy_tasks},
    docker::{Docker, container_operations},
    harness::{
        batch::pool::{BatchPool, DispatchGate, DispatchPermit},
        chat::ExtensionCatalogs,
        model::{CompletionClient, Store as ModelProfiles},
        model_runtime::ModelRuntime,
        reconciliation::{
            DomainFuture, DomainTasks, Intent, Reference, TaskObservation, TaskOutcome,
            TaskProgress,
        },
        sessionstore::{SessionStore, sqlite::SqliteStore},
        state::batch::{BatchLimits, BatchRejection},
        state::batch_execution::{ExecutionEvidence, Failure},
    },
    maintenance::{Error as MaintenanceError, Maintenance, workflow_fence},
    platform::{Platform, SystemSource, capacity::HostCapacity},
    task_records::{Resolution, State as TaskState},
    tools::{
        Catalogs, ContentTools, DatabaseTools, FileTools, HostTools, Registry, SecurityTools,
        container_apps::Apps,
        docker::{ReadTools, lifecycle},
    },
    websites::Websites,
};
use elysian_agent_worker::process::Options;
use nix::fcntl::OFlag;
use serde::Deserialize;
use serde_json::value::{RawValue, to_raw_value};
use std::{
    fs::OpenOptions,
    io::{self, Read},
    os::unix::fs::OpenOptionsExt,
    path::{Path, PathBuf},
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
            ..Default::default()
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
        _: &'a str,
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
    pub legacy_database_state: PathBuf,
    pub websites: Option<Arc<Websites>>,
    pub apps: Arc<ContainerApps>,
    pub docker: Docker,
}

impl TaskDomains {
    fn legacy_database(&self, reference: &Reference) -> io::Result<Option<TaskObservation>> {
        let Some(task) = legacy_tasks::read(&self.legacy_database_state, reference)? else {
            return Ok(None);
        };
        let outcome = if task.state == TaskState::Succeeded {
            TaskOutcome::Succeeded
        } else {
            let message = if task.message.is_empty() {
                "任务结果未确认，须核实实际状态，禁止自动重投"
            } else {
                &task.message
            };
            TaskOutcome::Unknown(Failure::new("database-task-unknown", message))
        };
        Ok(Some(TaskObservation {
            reference: task.reference(reference),
            outcome,
            receipt: Some(to_raw_value(&task)?),
            progress: None,
        }))
    }

    fn databases(&self) -> io::Result<&Arc<DatabaseService>> {
        self.databases.as_ref().ok_or_else(task_unavailable)
    }

    fn websites(&self) -> io::Result<&Arc<Websites>> {
        self.websites.as_ref().ok_or_else(task_unavailable)
    }

    fn image_pull(&self, reference: &Reference) -> io::Result<Option<TaskObservation>> {
        let Some(task) = self
            .docker
            .pull_task(reference, false, || Ok(()))
            .map_err(io::Error::other)?
        else {
            return Ok(None);
        };
        let mut progress = TaskProgress {
            state: "running",
            message: "正在准备镜像拉取".into(),
            updated_at: task.updated_at.clone(),
            ..Default::default()
        };
        if let Some(source) = &task.progress {
            progress.message = source.message.clone().unwrap_or_else(|| {
                match source.phase.as_str() {
                    "preparing" => "正在准备镜像层",
                    "downloading" => "正在下载镜像层",
                    "extracting" => "正在解压镜像层",
                    "finalizing" => "正在确认镜像拉取结果",
                    _ => "正在准备镜像拉取",
                }
                .into()
            });
            if matches!(source.phase.as_str(), "downloading" | "extracting") {
                progress.layer_id.clone_from(&source.layer_id);
                if !source.layer_id.is_empty()
                    && let Some((current, total)) = source.current_bytes.zip(source.total_bytes)
                    && current >= 0.0
                    && total > 0.0
                    && current <= total
                    && total <= 9_007_199_254_740_991.0
                {
                    progress.current_bytes = Some(current);
                    progress.total_bytes = Some(total);
                }
            }
        }
        let outcome = match task.state {
            TaskState::Running => TaskOutcome::Running,
            TaskState::Succeeded => TaskOutcome::Succeeded,
            TaskState::Failed => TaskOutcome::Failed(Failure::new(
                "docker-image-pull-failed",
                &task.error_message,
            )),
            TaskState::Unknown => TaskOutcome::Unknown(Failure::new(
                "docker-image-pull-unknown",
                &task.error_message,
            )),
        };
        Ok(Some(TaskObservation {
            reference: task.reference(),
            receipt: Some(to_raw_value(&task)?),
            progress: (task.state == TaskState::Running).then_some(progress),
            outcome,
        }))
    }

    fn build(&self, reference: &Reference) -> io::Result<Option<TaskObservation>> {
        let Some(row) = self
            .apps
            .find_agent_build(reference)
            .map_err(io::Error::other)?
        else {
            return Ok(None);
        };
        let reference = container_apps::build_reference(&row);
        let active = container_apps::build_active(&row);
        let progress = active.then(|| TaskProgress {
            state: "running",
            message: row["stage"]
                .as_str()
                .filter(|stage| !stage.is_empty())
                .unwrap_or("正在构建容器镜像")
                .into(),
            updated_at: row["updatedAt"].as_str().unwrap_or_default().into(),
            ..Default::default()
        });
        let outcome = if active {
            TaskOutcome::Running
        } else if container_apps::build_unconfirmed(&row) {
            TaskOutcome::Unknown(Failure::new(
                "container-app-build-unknown",
                "镜像构建结束状态尚未确认",
            ))
        } else if row["state"] == "succeeded" {
            TaskOutcome::Succeeded
        } else {
            TaskOutcome::Failed(Failure::new(
                "container-app-build-failed",
                "镜像构建任务未成功完成，请在容器应用页查看详情",
            ))
        };
        Ok(Some(TaskObservation {
            reference,
            outcome,
            receipt: Some(to_raw_value(&container_apps::build_summary(&row))?),
            progress,
        }))
    }

    fn container_operation(&self, reference: &Reference) -> io::Result<Option<TaskObservation>> {
        let Some(mut task) = self.docker.observe_container_operation(reference)? else {
            return Ok(None);
        };
        let receipt = if task.recreate.is_some() && task.state == TaskState::Unknown {
            let service = self.docker.service().ok_or_else(task_unavailable)?;
            let raw = tokio::runtime::Handle::try_current()
                .map_err(io::Error::other)?
                .block_on(service.observe_recreate(&reference.request_id))
                .map_err(io::Error::other)?;
            if raw.reference() != task.reference() {
                return Err(io::Error::other("容器重建回读身份不匹配"));
            }
            let receipt = to_raw_value(&raw)?;
            task = serde_json::from_str(receipt.get())?;
            receipt
        } else {
            if task.state == TaskState::Unknown {
                task = self.docker.observe_container_exec(task)?;
            }
            to_raw_value(&task.clone().public())?
        };
        let progress = (task.state == TaskState::Running).then(|| TaskProgress {
            state: "running",
            message: "正在执行容器操作".into(),
            updated_at: task.updated_at.clone(),
            ..Default::default()
        });
        let failure = |fallback_code, fallback_message| {
            Failure::new(
                if task.error_code.is_empty() {
                    fallback_code
                } else {
                    &task.error_code
                },
                if task.message.is_empty() {
                    fallback_message
                } else {
                    &task.message
                },
            )
        };
        let outcome = if let Some(observation) = &task.observation {
            let evidence = Box::new(ExecutionEvidence {
                execution: "finished".into(),
                changes: "unknown".into(),
                recovery: "verify".into(),
                stage: "exec-observed".into(),
                suggestion: "已核实命令退出状态；原输出无法恢复，请回读目标状态核对业务结果".into(),
            });
            if observation.exit_code == 0 {
                TaskOutcome::SucceededWithEvidence(evidence)
            } else {
                let mut failure = Failure::new(
                    "docker-exec-observed-failed",
                    "已核实容器命令以非零状态退出；已有变更须回读，原输出无法恢复",
                );
                failure.evidence = Some(evidence);
                TaskOutcome::Unknown(failure)
            }
        } else {
            match task.state {
                TaskState::Running => TaskOutcome::Running,
                TaskState::Succeeded => TaskOutcome::Succeeded,
                TaskState::Unknown => TaskOutcome::Unknown(failure(
                    "docker-container-operation-unknown",
                    "容器操作结果未确认",
                )),
                TaskState::Failed => {
                    let mut failure = failure("docker-container-operation-failed", "容器操作失败");
                    let preflight =
                        matches!(task.stage.as_str(), "preflight-rejected" | "not-accepted");
                    let rolled_back = task.error_code == "docker-recreate-rolled-back";
                    failure.evidence = Some(Box::new(ExecutionEvidence {
                        execution: if preflight { "not-started" } else { "finished" }.into(),
                        changes: if rolled_back { "confirmed" } else { "none" }.into(),
                        recovery: "correct".into(),
                        stage: if rolled_back {
                            "rolled-back"
                        } else if preflight {
                            "preflight"
                        } else {
                            &task.stage
                        }
                        .into(),
                        ..Default::default()
                    }));
                    TaskOutcome::Failed(failure)
                }
            }
        };
        Ok(Some(TaskObservation {
            reference: task.reference(),
            receipt: Some(receipt),
            progress,
            outcome,
        }))
    }
}

impl DomainTasks for TaskDomains {
    fn inspect(&self, reference: &Reference) -> io::Result<Option<TaskObservation>> {
        match reference.domain.as_str() {
            "database-provision" => self.databases()?.inspect(reference),
            legacy_tasks::DOMAIN => self.legacy_database(reference),
            "website" => self.websites()?.observe_agent_task(reference),
            BUILD_DOMAIN => self.build(reference),
            crate::docker::image_tasks::DOMAIN => self.image_pull(reference),
            container_operations::DOMAIN => self.container_operation(reference),
            _ => Err(task_unavailable()),
        }
    }

    fn cancel<'a>(&'a self, reference: &'a Reference) -> DomainFuture<'a, ()> {
        Box::pin(async move {
            match reference.domain.as_str() {
                "database-provision" => self.databases()?.cancel(reference).await,
                legacy_tasks::DOMAIN => {
                    if reference.id.is_empty() || reference.request_id.is_empty() {
                        return Err(task_unavailable());
                    }
                    let (path, reference) = (self.legacy_database_state.clone(), reference.clone());
                    tokio::task::spawn_blocking(move || {
                        legacy_tasks::read(&path, &reference)?.ok_or_else(task_unavailable)?;
                        Ok(())
                    })
                    .await
                    .map_err(io::Error::other)?
                }
                "website" => self.websites()?.cancel_agent_task(reference).await,
                container_operations::DOMAIN => {
                    let (docker, reference) = (self.docker.clone(), reference.clone());
                    tokio::task::spawn_blocking(move || {
                        docker.cancel_container_operation(&reference)
                    })
                    .await
                    .map_err(io::Error::other)?
                }
                crate::docker::image_tasks::DOMAIN => {
                    if reference.id.is_empty() || reference.request_id.is_empty() {
                        return Err(task_unavailable());
                    }
                    let (docker, reference) = (self.docker.clone(), reference.clone());
                    tokio::task::spawn_blocking(move || {
                        docker
                            .pull_task(&reference, true, || Ok(()))
                            .map_err(io::Error::other)?
                            .ok_or_else(task_unavailable)?;
                        Ok(())
                    })
                    .await
                    .map_err(io::Error::other)?
                }
                BUILD_DOMAIN => {
                    let (apps, reference) = (self.apps.clone(), reference.clone());
                    tokio::task::spawn_blocking(move || apps.cancel_agent_build(&reference))
                        .await
                        .map_err(io::Error::other)?
                        .map_err(io::Error::other)
                }
                _ => Err(task_unavailable()),
            }
        })
    }

    fn seal<'a>(
        &'a self,
        tool: &'a str,
        reference: &'a Reference,
        arguments: &'a RawValue,
        cancel: &'a CancellationToken,
    ) -> DomainFuture<'a, Reference> {
        Box::pin(async move {
            match reference.domain.as_str() {
                "database-provision" => {
                    self.databases()?
                        .seal(tool, reference, arguments, cancel)
                        .await
                }
                container_operations::DOMAIN => {
                    if !reference.id.is_empty() {
                        return Err(task_unavailable());
                    }
                    let reference = lifecycle::verify_bound_task(tool, arguments.get(), reference)
                        .ok_or_else(task_unavailable)?;
                    let (docker, cancel) = (self.docker.clone(), cancel.clone());
                    tokio::task::spawn_blocking(move || {
                        docker.seal_container_operation(&reference, &cancel)
                    })
                    .await
                    .map_err(io::Error::other)?
                }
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
                container_operations::DOMAIN => {
                    if lifecycle::verify_bound_task(&intent.tool, arguments.get(), &intent.task)
                        .as_ref()
                        != Some(&intent.task)
                    {
                        return Err(task_unavailable());
                    }
                    tokio::task::spawn_blocking(move || {
                        self.docker.resolve_container_operation(
                            Resolution {
                                id: intent.id,
                                task_id: intent.task.id,
                                request_id: intent.task.request_id,
                                target: intent.task.target,
                                digest: intent.task.digest,
                                decision: intent.decision,
                                evidence: intent.evidence,
                                effect: String::new(),
                            },
                            match intent.tool.as_str() {
                                lifecycle::EXEC => container_operations::OperationKind::Exec,
                                lifecycle::RECREATE => container_operations::OperationKind::Rebuild,
                                lifecycle::CREATE_SERVICE => {
                                    container_operations::OperationKind::CreateService
                                }
                                _ => container_operations::OperationKind::Update,
                            },
                        )
                    })
                    .await
                    .map_err(io::Error::other)?
                }
                "website"
                | BUILD_DOMAIN
                | crate::docker::image_tasks::DOMAIN
                | legacy_tasks::DOMAIN => tokio::task::spawn_blocking(move || {
                    let task = self.inspect(&intent.task)?;
                    if task.is_some_and(|task| {
                        matches!(
                            task.outcome,
                            TaskOutcome::Succeeded
                                | TaskOutcome::SucceededWithEvidence(_)
                                | TaskOutcome::Failed(_)
                        )
                    }) {
                        Ok(())
                    } else {
                        Err(io::Error::other("域任务尚无可核实的结束回执"))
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
    pub firewall: Option<crate::firewall::Service>,
    pub databases: Option<Arc<DatabaseService>>,
    pub websites: Option<Arc<Websites>>,
    pub apps: Arc<ContainerApps>,
    pub host_tools: HostTools,
    pub skills: Option<Arc<crate::skills::Store>>,
    pub mcp: Option<Arc<crate::mcp::Store>>,
    pub execution_socket: std::path::PathBuf,
    pub execution_engine: Option<elysian_execution::engine::Engine>,
    pub execution_config: Option<Arc<crate::execution_config::Store>>,
}

pub(super) async fn assemble(
    root: &Path,
    docker: Docker,
    maintenance: Option<Maintenance>,
    limits: BatchLimits,
    profiles: Option<ModelProfiles>,
    services: DomainServices,
) -> Result<(
    BatchPool,
    Option<ModelRuntime>,
    ExtensionCatalogs,
    Option<io::Error>,
)> {
    let database = root.join("data/harness.sqlite");
    let fence_path = root
        .join("state/panel-maintenance")
        .join(workflow_fence::FILENAME);
    let (store, fence) = tokio::task::spawn_blocking(move || -> Result<_> {
        let store = SqliteStore::open(&database)?;
        Ok((store, workflow_fence::Pending::read(&fence_path)?))
    })
    .await??;
    // Keep the Harness process lock during the Docker sweep so a second
    // instance using the same state cannot reap the current instance's work.
    let execution_recovery =
        crate::agent_execution::recover_startup(root, &services.execution_socket)
            .await
            .err();
    let store = recover_harness(store, fence).await?;
    let tools = Arc::new(DockerBatchTools::new(docker.clone(), maintenance.clone()));
    let startup_block = execution_recovery.as_ref().map(|_| BatchRejection {
        status: 503,
        code: "execution-recovery",
        message: "受管执行容器恢复尚未确认，派发已暂停",
    });
    let gate = dispatch_gate(maintenance.clone(), startup_block);
    let options = Options::current()?;
    let engine = services
        .execution_engine
        .filter(|_| startup_block.is_none());
    let extensions = ExtensionCatalogs::new(
        store.clone(),
        services.skills.clone(),
        services.mcp.clone(),
        engine.is_some(),
        services.execution_config.clone(),
    );
    if let Some(profiles) = profiles {
        let runtime = ModelRuntime::new(
            store.clone(),
            profiles,
            CompletionClient::default(),
            gate.clone(),
        )
        .with_extensions(
            services.skills,
            services.mcp,
            engine,
            services.execution_config,
        );
        let runtime = if services.files.is_some() {
            tokio::task::spawn_blocking(move || runtime.with_configured_file_roots()).await?
        } else {
            runtime
        };
        let host_capacity = HostCapacity::new(Arc::new(SystemSource));
        let docker_lifecycle =
            docker
                .service()
                .is_some()
                .then(|| crate::tools::docker::lifecycle::Lifecycle {
                    docker: docker.clone(),
                    databases: services.databases.clone(),
                    websites: services.websites.clone(),
                    maintenance: maintenance.clone(),
                    capacity: host_capacity.clone(),
                    firewall: services.firewall.clone(),
                });
        let databases = services
            .databases
            .map(|service| DatabaseTools::new(service, host_capacity.clone()));
        let catalogs = Catalogs::new_with_host_services(
            Registry::new(runtime.dispatch_authorizer().authority(), Vec::new()),
            Platform::new(Arc::new(SystemSource), root.into()),
            services.files,
            ReadTools::new(docker.clone()).with_capacity(host_capacity),
            services.security,
            databases,
            ContentTools {
                websites: services.websites,
                docker_images: docker.service().is_some().then(|| {
                    crate::tools::docker::images::Images {
                        docker: docker.clone(),
                        maintenance,
                    }
                }),
                apps: Some(Apps {
                    service: services.apps,
                    docker,
                }),
                host_tools: services.host_tools,
                docker_lifecycle,
            },
        );
        let pool = BatchPool::open_managed(
            store,
            tools,
            options,
            limits,
            gate,
            startup_block,
            Some((runtime.clone(), catalogs)),
        )?;
        Ok((pool, Some(runtime), extensions, execution_recovery))
    } else {
        Ok((
            BatchPool::open_managed(store, tools, options, limits, gate, startup_block, None)?,
            None,
            extensions,
            execution_recovery,
        ))
    }
}

async fn recover_harness(
    store: SqliteStore,
    fence: Option<workflow_fence::Pending>,
) -> Result<Arc<SqliteStore>> {
    let (store, receipt, fence) = tokio::task::spawn_blocking(move || -> Result<_> {
        let receipt = ModelRuntime::recover_at_start(&store, fence.is_some())?;
        Ok((Arc::new(store), receipt, fence))
    })
    .await??;
    if let Some(fence) = fence {
        tokio::time::timeout(
            std::time::Duration::from_secs(30),
            store.await_replicated(receipt.watermark, &CancellationToken::new()),
        )
        .await??;
        tokio::task::spawn_blocking(move || fence.consume()).await??;
    }
    Ok(store)
}

fn dispatch_gate(
    maintenance: Option<Maintenance>,
    startup_block: Option<BatchRejection>,
) -> DispatchGate {
    Arc::new(move || {
        let maintenance = maintenance.clone();
        Box::pin(async move {
            if let Some(error) = startup_block {
                return Err(error);
            }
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::harness::state::Session;
    use std::{fs, io::Write, path::PathBuf};

    struct Scratch(PathBuf);

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[tokio::test]
    async fn maintenance_fence_survives_replica_failure_and_is_consumed_after_retry() {
        let scratch = Scratch(
            nix::unistd::mkdtemp(&std::env::temp_dir().join("ely-start.XXXXXXXX")).unwrap(),
        );
        let root = &scratch.0;
        let database = root.join("harness.sqlite");
        let fence_path = root.join(workflow_fence::FILENAME);
        let mut marker = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&fence_path)
            .unwrap();
        marker
            .write_all(
                br#"{"version":1,"reason":"panel-rollback","createdAt":"2026-12-02T00:00:00Z"}"#,
            )
            .unwrap();
        drop(marker);
        let cancel = CancellationToken::new();
        let mut session = Session {
            id: "seed-session".into(),
            last_seq: "0".into(),
            last_activity_at: "2026-12-02T00:00:00Z".into(),
            ..Session::default()
        };
        let store = SqliteStore::open(&database).unwrap();
        let receipt = store
            .update(&cancel, &mut |tx| tx.save_session(&session))
            .unwrap();
        store
            .await_replicated(receipt.watermark, &cancel)
            .await
            .unwrap();
        drop(store);
        let blocked = root.join("agent-records/sessions");
        let saved = root.join("original-sessions");
        fs::rename(&blocked, &saved).unwrap();
        fs::write(&blocked, "replica path occupied").unwrap();
        let store = SqliteStore::open(&database).unwrap();
        session.title = "pending JSONL fact".into();
        store
            .update(&cancel, &mut |tx| tx.save_session(&session))
            .unwrap();
        let fence = workflow_fence::Pending::read(&fence_path).unwrap();
        assert!(recover_harness(store, fence).await.is_err());
        let fence = workflow_fence::Pending::read(&fence_path).unwrap();
        assert!(fence.is_some());
        fs::remove_file(&blocked).unwrap();
        fs::rename(&saved, &blocked).unwrap();
        let store = SqliteStore::open(&database).unwrap();
        recover_harness(store, fence).await.unwrap();
        assert!(
            workflow_fence::Pending::read(&fence_path)
                .unwrap()
                .is_none()
        );
        assert_eq!(fs::read_dir(blocked).unwrap().count(), 1);
    }
}
