use super::{
    CommitReceipt, Error, ExecutionEvidence, Failure, ModelRuntime, Operation, Problem, RawValue,
    ToolOutcome, blocking, cancelled, classify_not_committed, skill_script,
};
use crate::{
    harness::{
        mcp_tool::ContainerAccess,
        state::chat::encode,
        workspace::{Error as WorkspaceError, script},
    },
    tools::{Ticket, digest},
};
use elysian_execution::engine::FailureKind;
use std::{io, time::Duration};
use tokio_util::sync::CancellationToken;

impl ModelRuntime {
    pub(super) async fn prepare_script_access(
        &self,
        capability: Box<RawValue>,
        arguments: Box<RawValue>,
        task: String,
        revision: i64,
        configured: bool,
        cancel: &CancellationToken,
    ) -> Result<skill_script::Prepared, Error> {
        let tool = (if configured {
            skill_script::Tool::read(&capability)
        } else {
            skill_script::Tool::frozen(&capability)
        })
        .ok_or_else(|| Error::Model(Problem::new(409, "execution-script", "技能脚本快照无效")))?;
        let args = tool.arguments(&arguments).map_err(Error::Model)?;
        let packages = self.skills.clone();
        let facts = self.store.clone();
        let config = self.execution_config.clone();
        let directories = args.directories().to_vec();
        let script_digest = blocking({
            let directories = directories.clone();
            let path = args.path.clone();
            let cancel = cancel.clone();
            move || {
                let digest = if tool.is_skill() {
                    if facts
                        .skill_revoked(&tool.reference.id, tool.reference.revision)
                        .map_err(classify_not_committed)?
                    {
                        return Err(Error::Model(revoked()));
                    }
                    let packages = packages
                        .as_ref()
                        .ok_or_else(|| Error::Model(unavailable()))?;
                    tool.package(packages, &path).map_err(Error::Model)?.1
                } else if path.is_empty() {
                    String::new()
                } else {
                    let base = current_workspace(&*facts, &task, revision).map_err(Error::Model)?;
                    workspace_script_digest(&*facts, &task, base.as_ref(), &path, &cancel)
                        .map_err(Error::Model)?
                };
                if !directories.is_empty() {
                    let config = config.ok_or_else(|| Error::Model(unavailable()))?;
                    for directory in &directories {
                        config
                            .validate_agent_directory(&directory.path)
                            .map_err(|error| {
                                Error::Model(Problem::new(error.status, error.code, error.message))
                            })?;
                    }
                }
                Ok(digest)
            }
        })
        .await?;
        let container = if configured {
            None
        } else {
            let engine = self
                .mcp_engine
                .as_ref()
                .ok_or_else(|| Error::Model(unavailable()))?;
            let environment = tokio::select! {
                biased;
                () = cancel.cancelled() => return Err(Error::Model(cancelled())),
                result = tokio::time::timeout(Duration::from_secs(30), async {
                    engine.validate_directories(&directories).await.map_err(|_| {
                        Error::Model(Problem::new(400, "execution_invalid_directory", "授权目录无效"))
                    })?;
                    engine.resolve_runtime(&args.runtime).await.map_err(|_| {
                        Error::Model(Problem::new(409, "execution-runtime-image", "无法核实脚本运行镜像摘要和架构"))
                    })
                }) => result.map_err(|_| Error::Model(unavailable()))??,
            };
            Some(ContainerAccess {
                environment,
                directories,
                network: args.network().map_err(Error::Model)?,
            })
        };
        let arguments = elysian_go_compat::json::parse(arguments.get().as_bytes())
            .map_err(|_| Error::Model(Problem::new(400, "invalid-arguments", "技能脚本参数无效")))?
            .encode();
        Ok(skill_script::Prepared {
            capability,
            arguments,
            container,
            script_digest,
            workspace_revision: revision,
        })
    }

    pub(super) async fn call_script(
        &self,
        raw: Box<RawValue>,
        receipt: CommitReceipt,
        cancel: &CancellationToken,
    ) -> Result<(ToolOutcome, Option<Ticket>), Error> {
        let denied = || {
            before(
                "tool-not-dispatched",
                "派发前无法确认技能脚本授权，操作未提交",
            )
        };
        let record: Operation = serde_json::from_str(raw.get())
            .map_err(|error| classify_not_committed(error.into()))?;
        let Some(tool) = skill_script::Tool::read(&record.capability) else {
            return Ok((denied(), None));
        };
        let args = RawValue::from_string(record.arguments_json.clone())
            .map_err(|error| classify_not_committed(error.into()))?;
        let args = match tool.arguments(&args) {
            Ok(args) => args,
            Err(problem) => return Ok((before(problem.code, &problem.message), None)),
        };
        let (profile, directories, network, interpreter, script_digest, configured) =
            if record.access.is_some() {
                let Ok((container, script_digest)) = skill_script::plan(&record, &args) else {
                    return Ok((denied(), None));
                };
                (
                    container.environment.limits(),
                    container.directories,
                    container.network,
                    container.environment.profile.command,
                    script_digest,
                    None,
                )
            } else {
                let Ok(plan) = skill_script::ConfiguredPlan::from_operation(&record, &args) else {
                    return Ok((denied(), None));
                };
                let directories = match plan.directories() {
                    Ok(directories) => directories,
                    Err(problem) => return Ok((before(problem.code, &problem.message), None)),
                };
                let network = match plan.network() {
                    Ok(network) => network,
                    Err(problem) => return Ok((before(problem.code, &problem.message), None)),
                };
                (
                    plan.limits(),
                    directories,
                    network,
                    plan.command(),
                    plan.script_digest.clone(),
                    Some(plan),
                )
            };
        let Some(engine) = self.mcp_engine.as_ref() else {
            return Ok((before(unavailable().code, &unavailable().message), None));
        };
        let packages = self.skills.clone();
        let issued = match self.dispatch.issue(raw, receipt, cancel).await {
            Ok(issued) => issued,
            Err(_) => return Ok((denied(), None)),
        };
        let command = args.command(&tool, interpreter);
        let bash = !tool.is_skill();
        let identity = issued.ticket.binding().dispatch.clone();
        let tool = std::sync::Arc::new(tool);
        let task = record.task_id.clone();
        let ticket = issued.ticket.clone();
        let config = self.execution_config.clone();
        let check = {
            let facts = self.store.clone();
            let packages = packages.clone();
            let directories = directories.clone();
            let tool = tool.clone();
            let task = task.clone();
            let cancel = cancel.clone();
            let run = record.run_id;
            let workspace_revision = record.workspace_revision;
            move || {
                if cancel.is_cancelled() {
                    return Err(cancelled());
                }
                if tool.is_skill()
                    && facts
                        .skill_revoked(&tool.reference.id, tool.reference.revision)
                        .map_err(|_| unavailable())?
                {
                    return Err(revoked());
                }
                if tool.is_skill()
                    && !tool.loaded(&facts.skill_loads(&run).map_err(|_| unavailable())?)
                {
                    return Err(Problem::new(
                        400,
                        "skill-not-loaded",
                        "执行脚本前必须加载该修订的 SKILL.md",
                    ));
                }
                let base = current_workspace(&*facts, &task, workspace_revision)?;
                if let Some(plan) = &configured {
                    plan.verify(config.as_deref().ok_or_else(unavailable)?)?;
                } else if !directories.is_empty() {
                    let config = config.as_ref().ok_or_else(unavailable)?;
                    for directory in &directories {
                        config
                            .validate_agent_directory(&directory.path)
                            .map_err(|error| {
                                Problem::new(error.status, error.code, error.message)
                            })?;
                    }
                }
                let package = if tool.is_skill() {
                    let packages = packages.as_ref().ok_or_else(unavailable)?;
                    let (package, digest) = tool.package(packages, &args.path)?;
                    if digest != script_digest {
                        return Err(Problem::new(409, "skill-changed", "脚本摘要发生变化"));
                    }
                    Some(package)
                } else {
                    if !args.path.is_empty()
                        && workspace_script_digest(
                            &*facts,
                            &task,
                            base.as_ref(),
                            &args.path,
                            &cancel,
                        )? != script_digest
                    {
                        return Err(workspace_issue(WorkspaceError::conflict()));
                    }
                    None
                };
                Ok((base, package))
            }
        };
        let prepared = blocking({
            let authority = self.dispatch.authority();
            let facts = self.store.clone();
            let cancel = cancel.clone();
            move || {
                let result: Result<_, Problem> = (|| {
                    let permit_error = || {
                        Problem::new(
                            409,
                            "tool-not-dispatched",
                            "派发前无法确认技能脚本授权，操作未提交",
                        )
                    };
                    authority
                        .admit(
                            &issued.ticket,
                            &issued.catalog,
                            &tool.name,
                            &digest(issued.arguments_json.get().as_bytes()),
                        )
                        .map_err(|_| permit_error())?;
                    let (base, package) = check()?;
                    let skill = if let Some(package) = package {
                        let packages = packages.as_ref().ok_or_else(unavailable)?;
                        let output = facts
                            .workspace_files()
                            .temporary(&cancel)
                            .map_err(|_| unavailable())?;
                        Some(skill_script::write_package(
                            packages, &package, output, &cancel,
                        )?)
                    } else {
                        None
                    };
                    issued
                        .ticket
                        .consume_backend(&cancel)
                        .map_err(|_| permit_error())?;
                    Ok((base, skill, check))
                })();
                Ok(result)
            }
        })
        .await?;
        let (base, skill, check) = match prepared {
            Ok(prepared) => prepared,
            Err(problem) => return Ok((before(problem.code, &problem.message), Some(ticket))),
        };
        let result = self
            .store
            .workspace_files()
            .run_script_after(
                engine,
                script::Invocation {
                    identity,
                    task,
                    base,
                    profile,
                    command,
                    skill,
                    directories,
                    network,
                },
                cancel,
                {
                    let ticket = ticket.clone();
                    let cancel = cancel.clone();
                    move || {
                        ticket.recheck_backend(&cancel).map_err(io::Error::other)?;
                        check().map_err(|error| io::Error::other(error.message))?;
                        Ok(())
                    }
                },
            )
            .await;
        Ok((settle_result(result, bash)?, Some(ticket)))
    }
}

fn settle_result(
    result: Result<script::Completion, script::Failure>,
    bash: bool,
) -> Result<ToolOutcome, Error> {
    let encoded = |receipt: &script::Result| {
        RawValue::from_string(encode(receipt).map_err(classify_not_committed)?)
            .map_err(|error| classify_not_committed(error.into()))
    };
    let unresolved = |code, message, stage: &str, executed: &str| {
        let mut failure = Failure::new(code, message);
        failure.evidence = Some(Box::new(ExecutionEvidence {
            execution: executed.into(),
            changes: "unknown".into(),
            recovery: "verify".into(),
            stage: stage.into(),
            suggestion: "先核实受管容器、工作区和授权目录的状态".into(),
        }));
        failure
    };
    Ok(match result {
        Ok(done) => ToolOutcome::Script {
            value: Some(encoded(&done.receipt)?),
            version: Some(done.version),
            failure: (done.receipt.exit_code != 0).then(|| {
                if bash {
                    Failure::new("bash-exit", "Bash 以非零退出码结束，已确认的文件变化仍保存")
                } else {
                    Failure::new(
                        "script-exit",
                        "脚本以非零退出码结束，已确认的文件变化仍保存",
                    )
                }
            }),
            uncertain: false,
        },
        Err(script::Failure::Prepare(error)) => {
            let error = WorkspaceError::storage(error);
            before(error.code, error.message)
        }
        Err(script::Failure::Execution(error))
            if !error.may_have_run && error.kind != FailureKind::StopUnconfirmed =>
        {
            before(
                "execution-not-started",
                "脚本尚未启动，请检查批准镜像和执行环境",
            )
        }
        Err(script::Failure::Execution(error)) if error.kind == FailureKind::NetworkLimit => {
            ToolOutcome::Script {
                value: None,
                version: None,
                uncertain: true,
                failure: Some(unresolved(
                    "execution-network-limit",
                    "代理传输超过总量上限",
                    "execution",
                    "unknown",
                )),
            }
        }
        Err(script::Failure::Execution(_)) | Err(script::Failure::Receive(_)) => {
            ToolOutcome::Script {
                value: None,
                version: None,
                uncertain: true,
                failure: Some(unresolved(
                    "execution-outcome-unknown",
                    "执行已派发但未获得完整结果",
                    "execution",
                    "unknown",
                )),
            }
        }
        Err(script::Failure::Import { receipt, error }) => {
            let error = WorkspaceError::storage(error);
            ToolOutcome::Script {
                value: Some(encoded(&receipt)?),
                version: None,
                uncertain: true,
                failure: Some(unresolved(
                    error.code,
                    error.message,
                    "workspace-import",
                    "finished",
                )),
            }
        }
    })
}

pub(super) fn current_workspace(
    facts: &dyn crate::harness::sessionstore::SessionStore,
    task: &str,
    revision: i64,
) -> Result<Option<crate::harness::workspace::Version>, Problem> {
    let (base, quarantined) = facts
        .workspace_current(task, false)
        .map_err(|_| unavailable())?;
    if quarantined || base.as_ref().map_or(0, |base| base.revision) != revision {
        return Err(workspace_issue(WorkspaceError::conflict()));
    }
    Ok(base)
}

pub(super) fn workspace_script_digest(
    facts: &dyn crate::harness::sessionstore::SessionStore,
    task: &str,
    version: Option<&crate::harness::workspace::Version>,
    path: &str,
    cancel: &CancellationToken,
) -> Result<String, Problem> {
    facts
        .workspace_files()
        .script_digest(task, version, path, cancel)
        .map_err(|error| workspace_issue(WorkspaceError::storage(error)))?
        .ok_or_else(|| {
            Problem::new(
                400,
                "script-not-found",
                "脚本不在固定工作区或已加载技能包中",
            )
        })
}

fn workspace_issue(error: WorkspaceError) -> Problem {
    Problem::new(error.status, error.code, error.message)
}

fn before(code: &str, message: &str) -> ToolOutcome {
    ToolOutcome::Failed(Failure::new(code, message).not_dispatched())
}

fn unavailable() -> Problem {
    Problem::new(503, "execution-unavailable", "技能脚本执行环境或存储不可用")
}

fn revoked() -> Problem {
    Problem::new(409, "capability-revoked", "技能修订已撤销")
}
