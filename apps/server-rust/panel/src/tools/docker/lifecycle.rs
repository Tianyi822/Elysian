use crate::{
    database::containers::Service as Database,
    docker::{
        AgentErrorKind, ContainerMutation, Docker, Error, LifecycleFailure, MutationAccess,
        MutationReply, agent_creation::RestrictedInput, agent_service, container_exec,
        container_operations, container_update, recreate,
    },
    firewall::Service as Firewall,
    maintenance::Maintenance,
    platform::capacity::HostCapacity,
    task_records::Reference,
    tools::{
        Ticket, digest,
        events::{Outcome, ToolError},
    },
    websites::Websites,
};
use serde::Deserialize;
use serde_json::{Value, json, value::RawValue};
use std::sync::{Arc, LazyLock};
use tokio_util::sync::CancellationToken;

#[derive(Deserialize)]
struct Descriptor<'a> {
    name: &'a str,
    parameters: &'a RawValue,
    metadata: Metadata<'a>,
}

#[derive(Deserialize)]
struct Metadata<'a> {
    version: &'a str,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Scope {
    Host,
    Managed,
    Templates,
}

pub(in crate::tools) struct Tool {
    pub(in crate::tools) name: &'static str,
    pub(in crate::tools) descriptor: &'static RawValue,
    parameters: &'static RawValue,
    digest: String,
    scope: Scope,
    version: &'static str,
}

static CATALOG: LazyLock<Vec<Tool>> = LazyLock::new(|| {
    serde_json::from_str::<Vec<&RawValue>>(include_str!("../docker-lifecycle-catalog.json"))
        .expect("valid frozen Docker lifecycle catalog")
        .into_iter()
        .map(|raw| {
            let descriptor: Descriptor<'_> =
                serde_json::from_str(raw.get()).expect("valid Docker lifecycle descriptor");
            let digest = digest(raw.get().as_bytes());
            let scope = match (descriptor.name, descriptor.metadata.version) {
                (POWER, "2")
                | (REMOVE | EXEC, "4")
                | (UPDATE | RECREATE | PREVIEW | RESTRICTED, "1") => Scope::Host,
                (CREATE_SERVICE, "4") if digest == SERVICE_CURRENT_DIGEST => Scope::Host,
                (EXEC, "1" | "2" | "3") | (CREATE_SERVICE, "1" | "2" | "3" | "4") => {
                    Scope::Templates
                }
                (POWER, "1") | (REMOVE, "2" | "3") | (_, "2") => Scope::Managed,
                (_, "1") => Scope::Templates,
                _ => unreachable!("unknown Docker lifecycle catalog version"),
            };
            Tool {
                name: descriptor.name,
                descriptor: raw,
                parameters: descriptor.parameters,
                digest,
                scope,
                version: descriptor.metadata.version,
            }
        })
        .collect()
});

const POWER: &str = "docker_container_power";
const REMOVE: &str = "docker_container_remove";
pub(crate) const UPDATE: &str = "docker_container_update";
pub(crate) const RECREATE: &str = "docker_container_recreate";
pub(crate) const EXEC: &str = "docker_container_exec";
pub(crate) const CREATE_SERVICE: &str = "docker_container_create_service";
const SERVICE_CURRENT_DIGEST: &str =
    "f4f024ebe7c5beec4fae8bf0d9a28e32a599d1ed3d3584e360b825715dbdc7d2";
const PREVIEW: &str = "docker_container_recreate_preview";
const RESTRICTED: &str = "docker_container_create_restricted";

pub(in crate::tools) fn by_digest(expected: &str) -> Option<&'static Tool> {
    CATALOG.iter().find(|tool| tool.digest == expected)
}

pub(in crate::tools) fn current_descriptors() -> impl Iterator<Item = Box<RawValue>> {
    CATALOG
        .iter()
        .filter(|tool| tool.scope == Scope::Host)
        .map(|tool| tool.descriptor.to_owned())
}

pub(crate) fn write_tool(name: &str) -> bool {
    matches!(
        name,
        POWER
            | REMOVE
            | UPDATE
            | RECREATE
            | EXEC
            | CREATE_SERVICE
            | RESTRICTED
            | "docker_container_start"
            | "docker_container_stop"
            | "docker_container_restart"
    )
}

pub(crate) fn asynchronous(name: &str, version: &str) -> bool {
    matches!(name, UPDATE | RECREATE | EXEC)
        || matches!((name, version), (CREATE_SERVICE, "2" | "3" | "4"))
}

pub(crate) fn frozen_async(name: &str, version: &str, digest: &str) -> bool {
    asynchronous(name, version)
        && by_digest(digest).is_some_and(|tool| tool.name == name && tool.version == version)
}

pub(crate) fn operation_reference(
    name: &str,
    version: &str,
    raw: &str,
) -> Result<Reference, &'static str> {
    match (name, version) {
        (UPDATE, "1") => container_update::Input::parse(raw).map(|input| input.reference()),
        (RECREATE, "1") => recreate::Submission::parse(raw).map(|input| input.reference()),
        (CREATE_SERVICE, "2" | "3" | "4") => {
            agent_service::Input::parse(raw).map(|input| input.reference())
        }
        (EXEC, "1" | "2" | "3" | "4") => {
            container_exec::Input::parse(raw).map(|input| input.reference(version == "4", false))
        }
        _ => Err("没有可核实的容器操作身份"),
    }
}

pub(crate) fn bind_task(
    name: &str,
    version: &str,
    raw: &str,
    task: &Reference,
) -> Option<Reference> {
    if name == EXEC && matches!(version, "1" | "2") {
        let historical = container_exec::Input::parse(raw)
            .ok()?
            .reference(false, true);
        if let Some(bound) = container_operations::bind_task(historical, task) {
            return Some(bound);
        }
    }
    container_operations::bind_task(operation_reference(name, version, raw).ok()?, task)
}

// Domain callbacks receive an identity already bound to the frozen descriptor by the Harness.
pub(crate) fn verify_bound_task(name: &str, raw: &str, task: &Reference) -> Option<Reference> {
    if task.digest.is_empty() {
        return None;
    }
    if name == EXEC {
        bind_task(name, "4", raw, task).or_else(|| bind_task(name, "2", raw, task))
    } else if name == CREATE_SERVICE {
        bind_task(name, "4", raw, task)
    } else {
        bind_task(name, "1", raw, task)
    }
}

pub(crate) fn retired_replacement(name: &str) -> Option<&'static str> {
    matches!(
        name,
        "docker_container_start" | "docker_container_stop" | "docker_container_restart"
    )
    .then_some(POWER)
}

pub(crate) fn search_names(name: &str) -> &'static [&'static str] {
    if name == UPDATE {
        &[
            "调整容器资源",
            "修改重启策略",
            "更新容器配置",
            "docker update",
        ]
    } else if name == RECREATE {
        &["确认重建容器", "应用容器配置"]
    } else if name == PREVIEW {
        &[
            "预览容器重建",
            "修改端口映射",
            "修改容器环境变量",
            "容器挂载",
            "更换容器镜像",
        ]
    } else if name == EXEC {
        &["执行容器命令", "容器内命令", "容器exec"]
    } else if name == CREATE_SERVICE {
        &["部署服务", "新建服务容器", "创建容器", "service container"]
    } else if name == POWER {
        &[
            "启动容器",
            "停止容器",
            "重启容器",
            "容器启停",
            "start container",
            "stop container",
            "restart container",
        ]
    } else {
        &[]
    }
}

pub(in crate::tools) enum Arguments {
    Lifecycle {
        id: String,
        action: ContainerMutation,
    },
    Update(container_update::Input),
    Recreate(recreate::Submission),
    Exec(container_exec::Input),
    Restricted(RestrictedInput),
    Service(agent_service::Input),
    Preview {
        id: String,
        patch: recreate::Patch,
    },
}

impl Tool {
    pub(in crate::tools) fn arguments(
        &self,
        value: &Value,
        raw: &RawValue,
    ) -> kardia::Result<Arguments> {
        crate::harness::schema::check(self.parameters, raw)
            .map_err(|error| format!("tool-arguments-rejected: {error}"))?;
        if self.name == UPDATE {
            return container_update::Input::parse(raw.get())
                .map(Arguments::Update)
                .map_err(|error| format!("tool-arguments-rejected: {error}"));
        }
        if self.name == PREVIEW {
            let id = value["id"].as_str().unwrap_or_default().to_owned();
            let patch = serde_json::from_value(value["patch"].clone())
                .map_err(|_| "tool-arguments-rejected: 重建参数无效")?;
            return Ok(Arguments::Preview { id, patch });
        }
        if self.name == RECREATE {
            return recreate::Submission::parse(raw.get())
                .map(Arguments::Recreate)
                .map_err(|error| format!("tool-arguments-rejected: {error}"));
        }
        if self.name == EXEC {
            return container_exec::Input::parse(raw.get())
                .map(Arguments::Exec)
                .map_err(|error| format!("tool-arguments-rejected: {error}"));
        }
        if self.name == RESTRICTED {
            return RestrictedInput::parse(raw.get())
                .map(Arguments::Restricted)
                .map_err(|error| format!("tool-arguments-rejected: {error}"));
        }
        if self.name == CREATE_SERVICE {
            return agent_service::Input::parse(raw.get())
                .map(Arguments::Service)
                .map_err(|error| format!("tool-arguments-rejected: {error}"));
        }
        let action = match self.name {
            POWER => value["action"].as_str().unwrap_or_default(),
            REMOVE => "remove",
            name => name.trim_start_matches("docker_container_"),
        };
        let action = match action {
            "start" => ContainerMutation::Start,
            "stop" => ContainerMutation::Stop,
            "restart" => ContainerMutation::Restart,
            "remove" => ContainerMutation::Delete,
            _ => return Err("tool-arguments-rejected: 容器动作无效".into()),
        };
        Ok(Arguments::Lifecycle {
            id: value["id"].as_str().unwrap_or_default().into(),
            action,
        })
    }
}

#[derive(Clone)]
pub(crate) struct Lifecycle {
    pub(crate) docker: Docker,
    pub(crate) databases: Option<Arc<Database>>,
    pub(crate) websites: Option<Arc<Websites>>,
    pub(crate) maintenance: Option<Maintenance>,
    pub(crate) capacity: HostCapacity,
    pub(crate) firewall: Option<Firewall>,
}

fn failure(code: &'static str, note: LifecycleFailure) -> ToolError {
    ToolError::Business {
        code,
        message: note.message,
        not_dispatched: !note.dispatched,
    }
}

fn rejected(error: impl ToString) -> ToolError {
    failure(
        "docker-operation-rejected",
        LifecycleFailure::new(error, false),
    )
}

impl Lifecycle {
    pub(in crate::tools) async fn invoke(
        self,
        tool: &'static Tool,
        args: Arguments,
        ticket: Ticket,
        cancel: CancellationToken,
    ) -> Outcome {
        let check = ticket.clone();
        let token = cancel.clone();
        tokio::task::spawn_blocking(move || check.consume_backend(&token))
            .await
            .map_err(|_| rejected("Docker 工具授权检查异常退出"))?
            .map_err(rejected)?;
        let args = match args {
            Arguments::Preview { id, patch } => {
                let run = &ticket.binding().run;
                if run.is_empty() {
                    return Err(rejected("重建参数或运行身份无效"));
                }
                let service = self
                    .docker
                    .service()
                    .ok_or_else(|| rejected("Docker 服务未就绪"))?;
                let preview = service
                    .preview_agent_recreate(&id, patch, run)
                    .await
                    .map_err(rejected)?;
                return serde_json::to_value(preview)
                    .map_err(|error| ToolError::Internal(error.to_string()));
            }
            args => args,
        };
        let permit = if let Some(maintenance) = &self.maintenance {
            Some(
                maintenance
                    .try_admit()
                    .await
                    .map_err(|_| rejected("维护期间暂停容器操作"))?,
            )
        } else {
            None
        };
        let (id, action) = match args {
            Arguments::Service(input) => {
                return self
                    .docker
                    .create_agent_service(
                        input,
                        agent_service::CreationPolicy {
                            capacity: self.capacity,
                            firewall: self.firewall,
                            background: asynchronous(tool.name, tool.version),
                        },
                        permit,
                        async move {
                            tokio::task::spawn_blocking(move || ticket.recheck_backend(&cancel))
                                .await
                                .map_err(|_| Error::rejected("Docker 工具授权检查异常退出"))?
                                .map_err(Error::rejected)
                        },
                    )
                    .await
                    .map_err(|error| match error.business() {
                        Some((AgentErrorKind::Rejected, _)) => rejected(error),
                        _ => ToolError::Internal(error.to_string()),
                    });
            }
            Arguments::Restricted(input) => {
                let container = self
                    .docker
                    .create_restricted(input, self.capacity, permit, async move {
                        tokio::task::spawn_blocking(move || ticket.recheck_backend(&cancel))
                            .await
                            .map_err(|_| Error::rejected("Docker 工具授权检查异常退出"))?
                            .map_err(Error::rejected)
                    })
                    .await
                    .map_err(|error| match error.business() {
                        Some((AgentErrorKind::Rejected, _)) => rejected(error),
                        _ => ToolError::Internal(error.to_string()),
                    })?;
                return serde_json::to_value(container.summary())
                    .map_err(|error| ToolError::Internal(error.to_string()));
            }
            Arguments::Exec(input) => {
                let docker = self.docker.clone();
                let host = tool.version == "4";
                let task = docker
                    .submit_container_exec(
                        input,
                        host,
                        permit,
                        move |id| {
                            let lifecycle = self.clone();
                            async move { lifecycle.verify_exec_target(&id, host).await }
                        },
                        async move {
                            tokio::task::spawn_blocking(move || ticket.recheck_backend(&cancel))
                                .await
                                .map_err(|_| Error::rejected("Docker 工具授权检查异常退出"))?
                                .map_err(Error::rejected)
                        },
                    )
                    .await
                    .map_err(|error| match error.business() {
                        Some((AgentErrorKind::Rejected, _)) => rejected(error),
                        _ => ToolError::Internal(error.to_string()),
                    })?;
                return Ok(json!({"value":task,"task":task.reference()}));
            }
            Arguments::Recreate(input) => {
                let run = ticket.binding().run.clone();
                if run.is_empty() {
                    return Err(rejected("重建参数或运行身份无效"));
                }
                let id = input.id.clone();
                let docker = self.docker.clone();
                let task = docker
                    .submit_agent_recreate(input, &run, permit, async move {
                        self.verify_standalone_target(&id).await?;
                        tokio::task::spawn_blocking(move || ticket.recheck_backend(&cancel))
                            .await
                            .map_err(|_| Error::rejected("Docker 工具授权检查异常退出"))?
                            .map_err(Error::rejected)
                    })
                    .await
                    .map_err(|error| {
                        if error.status().is_client_error() {
                            rejected(error)
                        } else {
                            ToolError::Internal(error.to_string())
                        }
                    })?;
                return Ok(json!({"value":task,"task":task.reference()}));
            }
            Arguments::Update(input) => {
                let docker = self.docker.clone();
                let task = docker
                    .update_agent_container(
                        input,
                        permit,
                        move |id: String| {
                            let lifecycle = self.clone();
                            async move { lifecycle.verify_standalone_target(&id).await }
                        },
                        async move {
                            tokio::task::spawn_blocking(move || ticket.recheck_backend(&cancel))
                                .await
                                .map_err(|_| Error::rejected("Docker 工具授权检查异常退出"))?
                                .map_err(Error::rejected)
                        },
                    )
                    .await
                    .map_err(|error| match error.business() {
                        Some((AgentErrorKind::Rejected, _)) => rejected(error),
                        _ => ToolError::Internal(error.to_string()),
                    })?;
                return Ok(json!({"value":task,"task":task.reference()}));
            }
            Arguments::Lifecycle { id, action } => (id, action),
            Arguments::Preview { .. } => unreachable!("preview is handled before write admission"),
        };
        let docker = self.docker.clone();
        docker
            .start_mutation(permit, self.run(tool, (id, action), ticket, cancel))
            .map_err(rejected)?
            .await
            .map_err(|_| ToolError::Internal("容器操作结果未确认".into()))?
    }

    async fn verify_standalone_target(&self, id: &str) -> Result<(), Error> {
        if let Some(databases) = &self.databases
            && databases
                .agent_registered(id)
                .await
                .map_err(|error| Error::rejected(error.1))?
        {
            return Err(Error::rejected("数据库容器配置须通过所属领域处理"));
        }
        if let Some(websites) = &self.websites
            && websites
                .agent_container_registered(id)
                .await
                .map_err(|error| Error::rejected(error.to_string()))?
        {
            return Err(Error::rejected("网站容器的配置与命令须通过所属领域处理"));
        }
        Ok(())
    }

    async fn verify_exec_target(&self, id: &str, host: bool) -> Result<(), Error> {
        if let Some(databases) = &self.databases
            && databases
                .agent_registered(id)
                .await
                .map_err(|error| Error::rejected(error.1))?
        {
            return Err(Error::rejected(
                "数据库容器不支持执行任意命令；接管的容器需要任意命令时请先在数据库页解除接管",
            ));
        }
        if host
            && let Some(websites) = &self.websites
            && websites
                .agent_container_registered(id)
                .await
                .map_err(|error| Error::rejected(error.to_string()))?
        {
            return Err(Error::rejected("网站容器的配置与命令须通过所属领域处理"));
        }
        Ok(())
    }

    async fn run(
        self,
        tool: &'static Tool,
        args: (String, ContainerMutation),
        ticket: Ticket,
        cancel: CancellationToken,
    ) -> Outcome {
        let (id, action) = args;
        let service = self
            .docker
            .service()
            .ok_or_else(|| rejected("Docker 能力未配置"))?;
        let notes = service.agent_target_notes(&id).await.map_err(rejected)?;
        let authorize = async || {
            let check = ticket.clone();
            let token = cancel.clone();
            tokio::task::spawn_blocking(move || check.recheck_backend(&token))
                .await
                .map_err(|_| "Docker 工具授权检查异常退出".to_owned())?
        };
        let mut routed = false;
        if tool.scope != Scope::Templates
            && let Some(databases) = &self.databases
        {
            routed = databases
                .agent_container_lifecycle(&id, action, authorize)
                .await
                .map_err(|error| failure("database-container-operation-failed", error))?;
        }
        if !routed
            && tool.scope != Scope::Templates
            && let Some(websites) = &self.websites
        {
            routed = websites
                .agent_container_power(&id, action, authorize)
                .await
                .map_err(|error| failure("website-container-operation-failed", error))?;
        }
        let result = if routed {
            if action == ContainerMutation::Delete {
                return Ok(json!({"removed": true}));
            }
            let after = service
                .agent_container_inspect(&id, true, false)
                .await
                .map_err(|_| ToolError::Internal("容器启停结果尚未确认".into()))?;
            serde_json::to_value(after)
        } else {
            let access = MutationAccess::Agent {
                templates_only: tool.scope != Scope::Host,
            };
            let reply = service
                .run_mutation(&id, action, access, async || {
                    if let Some(databases) = &self.databases
                        && databases
                            .agent_registered(&id)
                            .await
                            .map_err(|error| Error::rejected(error.1))?
                    {
                        return Err(Error::rejected("数据库容器登记已变更，请回读实际状态"));
                    }
                    authorize().await.map_err(Error::rejected)
                })
                .await
                .map_err(|error| match error.business() {
                    Some((AgentErrorKind::Rejected, _)) => rejected(error),
                    _ => ToolError::Internal("容器操作结果未确认，请回读实际状态".into()),
                })?;
            match reply {
                MutationReply::Updated(container) => serde_json::to_value(container.summary()),
                MutationReply::Removed => return Ok(json!({"removed": true})),
            }
        };
        let mut value = result.map_err(|error| ToolError::Internal(error.to_string()))?;
        if tool.name == POWER && tool.scope == Scope::Host {
            value["ownership"] = json!(notes.ownership);
            value["exposure"] = json!(notes.exposure);
        }
        Ok(value)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::harness::dispatch::{frozen_builtin, snapshot_digest};
    use serde_json::value::to_raw_value;

    #[test]
    fn current_and_historical_catalogs_keep_their_frozen_permissions() {
        let inventory: Value =
            serde_json::from_str(include_str!("../../../../compat/go-inventory.json")).unwrap();
        let mut digest_set = std::collections::HashSet::new();
        for tool in CATALOG.iter() {
            assert!(digest_set.insert(&tool.digest));
            let mut entry: Value = serde_json::from_str(tool.descriptor.get()).unwrap();
            let version = entry["metadata"]["version"].as_str().unwrap();
            let row = inventory["tools"]
                .as_array()
                .unwrap()
                .iter()
                .find(|row| row["name"] == tool.name)
                .unwrap();
            if version == row["version"]
                && (tool.name != CREATE_SERVICE || tool.scope == Scope::Host)
            {
                assert_eq!(row["registryDigest"], tool.digest);
                assert_eq!(row["agentDigest"], tool.digest);
            }
            assert_eq!(by_digest(&tool.digest).unwrap().name, tool.name);
            entry["catalogDigest"] = json!(tool.digest);
            entry["source"] = json!("builtin");
            let read_only = tool.name == PREVIEW;
            entry["readOnly"] = json!(read_only);
            entry["ref"] = json!({"id":""});
            let mut snapshot = json!({"digest":"","authorizationMode":"on-demand","permissionMode":"ask",
                "environment":{"sessionId":"session"},"tools":[entry]});
            snapshot["digest"] = json!(snapshot_digest(&to_raw_value(&snapshot).unwrap()).unwrap());
            let frozen =
                frozen_builtin(&to_raw_value(&snapshot).unwrap(), "session", tool.name).unwrap();
            assert_eq!(
                frozen.write_decision(),
                (!read_only).then_some("human-approval")
            );
            assert_eq!(frozen.direct_read(), read_only);
        }
        let current: Vec<Value> = current_descriptors()
            .map(|raw| serde_json::from_str(raw.get()).unwrap())
            .collect();
        assert_eq!(
            current
                .iter()
                .map(|row| row["name"].as_str().unwrap())
                .collect::<Vec<_>>(),
            [
                POWER,
                REMOVE,
                UPDATE,
                PREVIEW,
                RECREATE,
                EXEC,
                RESTRICTED,
                CREATE_SERVICE
            ]
        );
    }
}
