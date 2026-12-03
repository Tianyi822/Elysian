use super::{
    AgentErrorKind, Container, Error, MAX_JSON, Response, Result, Service, encode_id,
    inventory::{array, compose, text, within_deadline},
    stats::integer,
    validate_object_id,
    views::{self, ContainerSummary},
};
use axum::http::StatusCode;
use serde::{Serialize, Serializer};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};

#[derive(Clone, Copy)]
pub(super) enum Target {
    User,
    Panel,
    Template,
    Database,
    Website,
    Execution,
    Internal,
    SelfContainer,
}

impl Target {
    pub(super) fn readable(self) -> bool {
        self.read_error().is_none()
    }

    fn read_error(self) -> Option<&'static str> {
        match self {
            Self::SelfContainer => Some("面板自身容器不可经 Agent 读取"),
            Self::Execution => Some("Agent 执行环境容器由运行时管理，不可经 Agent 读取"),
            Self::Internal => Some("面板内部容器不可经 Agent 读取"),
            _ => None,
        }
    }

    fn ownership(self) -> &'static str {
        match self {
            Self::User => "user",
            Self::Panel => "panel",
            Self::Template => "agent-template",
            Self::Database => "database",
            Self::Website => "website",
            Self::SelfContainer => "panel-self",
            Self::Execution | Self::Internal => "panel-internal",
        }
    }
}

pub(super) fn classify_labels(raw: &Value) -> Target {
    if raw.is_null() {
        return Target::User;
    }
    let Some(labels) = raw.as_object() else {
        return Target::Internal;
    };
    let (mut managed, mut database, mut website, mut template, mut internal) =
        (false, false, false, false, false);
    for (key, value) in labels.iter().filter(|(key, _)| key.starts_with("elysian.")) {
        match key.as_str() {
            key if key.starts_with("elysian.agent.execution") => return Target::Execution,
            "elysian.managed" if value == "true" => managed = true,
            "elysian.database"
            | "elysian.database.engine"
            | "elysian.database.version"
            | "elysian.database.volume"
            | "elysian.database.tier" => database = true,
            "elysian.website"
            | "elysian.website.project"
            | "elysian.website.kind"
            | "elysian.website.version" => website = true,
            "elysian.agent.template" | "elysian.agent.create-digest" => template = true,
            _ => internal = true,
        }
    }
    match (database, website, template, managed) {
        _ if internal => Target::Internal,
        (true, false, false, _) => Target::Database,
        (false, true, false, _) => Target::Website,
        (false, false, true, _) => Target::Template,
        (false, false, false, true) => Target::Panel,
        (false, false, false, false) => Target::User,
        _ => Target::Internal,
    }
}

impl Service {
    pub(super) fn is_panel_container(&self, inspect: &Value) -> bool {
        let id = text(&inspect["Id"]);
        !id.is_empty() && self.self_id().starts_with(id)
    }

    pub(super) async fn inspect_agent_container(&self, id: &str) -> Result<Response> {
        let response = self
            .engine
            .json(&format!("/containers/{}/json", encode_id(id)), MAX_JSON)
            .await?;
        if response.status == StatusCode::NOT_FOUND {
            return Err(Error::invalid_request("容器不存在"));
        }
        if !response.status.is_success() {
            return Err(Error::message(format!(
                "获取容器详情失败（HTTP {}）",
                response.status.as_u16()
            )));
        }
        Ok(response)
    }

    pub(super) async fn read_host_target(&self, id: &str) -> Result<(Response, Target)> {
        validate_object_id(id).map_err(Error::rejected)?;
        if self.panel_runtime() == "unknown" {
            return Err(Error::rejected("面板自身容器身份未确认，暂不能访问此容器"));
        }
        let response =
            self.inspect_agent_container(id)
                .await
                .map_err(|error| match error.business() {
                    Some((AgentErrorKind::InvalidRequest, message)) => Error::rejected(message),
                    _ => error,
                })?;
        let inspect = &response.value;
        if inspect["Id"] != id {
            return Err(Error::rejected("容器详情与请求 ID 不匹配"));
        }
        let config = &inspect["Config"];
        let target = if self.is_panel_container(inspect) {
            Target::SelfContainer
        } else if config.is_object() {
            classify_labels(&config["Labels"])
        } else {
            Target::Internal
        };
        if let Some(message) = target.read_error() {
            return Err(Error::rejected(message));
        }
        Ok((response, target))
    }

    pub(crate) async fn agent_target_notes(&self, id: &str) -> Result<TargetNotes> {
        let (response, target) = within_deadline(self.read_host_target(id)).await?;
        TargetNotes::for_inspect(&response.value, target)
    }

    pub(super) fn check_agent_lifecycle_target(
        &self,
        inspect: &Value,
        templates_only: bool,
    ) -> Result<()> {
        let config = &inspect["Config"];
        let host = &inspect["HostConfig"];
        let labels = &config["Labels"];
        if self.panel_runtime() == "unknown" || self.is_panel_container(inspect) {
            return Err(Error::rejected("面板自身容器不可经 Agent 操作"));
        }
        if !config.is_object() || !host.is_object() {
            return Err(Error::rejected("容器宿主配置无法核实"));
        }
        match classify_labels(labels) {
            Target::User | Target::Panel if !templates_only => return Ok(()),
            Target::Template if labels["elysian.managed"] == "true" => (),
            Target::Database | Target::Website => {
                return Err(Error::rejected("该容器必须通过所属领域操作"));
            }
            Target::Execution | Target::Internal | Target::SelfContainer => {
                return Err(Error::rejected("面板内部容器不可经 Agent 操作"));
            }
            _ => return Err(Error::rejected("Agent 只操作已纳管的安全容器")),
        }
        if host["Privileged"] == true {
            return Err(Error::rejected("Agent 不操作特权容器"));
        }
        if [
            "NetworkMode",
            "PidMode",
            "IpcMode",
            "UTSMode",
            "CgroupnsMode",
            "UsernsMode",
        ]
        .iter()
        .any(|key| host[key] == "host")
        {
            return Err(Error::rejected("Agent 不操作共享宿主命名空间的容器"));
        }
        if ["Devices", "DeviceRequests", "CapAdd"]
            .iter()
            .any(|key| !array(&host[key]).is_empty())
        {
            return Err(Error::rejected("Agent 不操作额外设备或权限容器"));
        }
        let mounts = array(&inspect["Mounts"]);
        match labels["elysian.agent.template"].as_str() {
            Some("restricted-v1") => {
                let user = text(&config["User"]);
                if matches!(user.split(':').next(), Some("" | "0" | "root")) {
                    return Err(Error::rejected("Agent 只操作已纳管的非 root 安全容器"));
                }
                if host["ReadonlyRootfs"] != true || host["NetworkMode"] != "none" {
                    return Err(Error::rejected("Agent 仅操作固定安全模板容器"));
                }
                if !array(&host["CapDrop"]).iter().any(|entry| entry == "ALL")
                    || !array(&host["SecurityOpt"])
                        .iter()
                        .any(|entry| entry == "no-new-privileges:true")
                {
                    return Err(Error::rejected("Agent 容器缺少强制权限隔离"));
                }
                if !mounts.is_empty() {
                    return Err(Error::rejected("通用容器工具不操作任何持久挂载"));
                }
            }
            Some("service-v1") => {
                if host["ReadonlyRootfs"] == true {
                    return Err(Error::rejected("服务模板容器不得为只读根"));
                }
                if mounts.iter().any(|mount| {
                    mount["Type"] != "volume" || !text(&mount["Name"]).starts_with("elysian-agent-")
                }) {
                    return Err(Error::rejected("Agent 仅操作面板托管的专属卷容器"));
                }
            }
            _ => return Err(Error::rejected("Agent 仅操作固定安全模板容器")),
        }
        Ok(())
    }

    pub(crate) async fn agent_container_inspect(
        &self,
        id: &str,
        legacy: bool,
        detail: bool,
    ) -> Result<AgentContainer> {
        within_deadline(async {
            let (response, target) = if legacy {
                validate_object_id(id).map_err(Error::invalid_request)?;
                (self.inspect_agent_container(id).await?, None)
            } else {
                let (response, target) = self.read_host_target(id).await?;
                (response, detail.then_some(target))
            };
            let container = views::container(&response.value, &response.body, self.self_id())?;
            if container.id != id {
                return Err(Error::message("容器详情与请求 ID 不匹配"));
            }
            Ok(AgentContainer {
                container,
                detail: target.map(|target| project_detail(&response.value, target)),
            })
        })
        .await
    }
}

pub(crate) struct TargetNotes {
    pub(crate) name: String,
    pub(crate) ownership: &'static str,
    pub(crate) exposure: Vec<&'static str>,
}

impl TargetNotes {
    pub(super) fn for_inspect(inspect: &Value, target: Target) -> Result<Self> {
        let name = text(&inspect["Name"]).trim_start_matches('/');
        if name.is_empty() {
            return Err(Error::rejected("容器名称不可核验"));
        }
        Ok(Self {
            name: name.to_owned(),
            ownership: target.ownership(),
            exposure: exposure(inspect),
        })
    }

    pub(crate) fn descriptions(&self) -> Vec<&'static str> {
        let owner = match self.ownership {
            "user" => "非面板创建的用户容器",
            "panel" => "面板创建的容器",
            "agent-template" => "Agent 模板容器",
            "database" => "面板受管数据库容器",
            "website" => "面板网站容器",
            "panel-internal" => "面板内部容器",
            "panel-self" => "面板自身容器",
            _ => "归属未知的容器",
        };
        std::iter::once(owner)
            .chain(
                [
                    ("privileged", "特权"),
                    ("host-network", "共享宿主网络命名空间"),
                    ("host-pid", "共享宿主进程命名空间"),
                    ("host-ipc", "共享宿主 IPC 命名空间"),
                    ("host-uts", "共享宿主 UTS 命名空间"),
                    ("host-user", "共享宿主用户命名空间"),
                    ("docker-socket", "挂载 Docker socket"),
                    ("cap-add", "额外 Linux 权限"),
                    ("devices", "挂载宿主设备"),
                    ("root-user", "容器内以 root 运行"),
                ]
                .into_iter()
                .filter_map(|(flag, label)| self.exposure.contains(&flag).then_some(label)),
            )
            .collect()
    }
}

pub(crate) struct AgentContainer {
    container: Container,
    detail: Option<Detail>,
}

impl Serialize for AgentContainer {
    fn serialize<S: Serializer>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error> {
        #[derive(Serialize)]
        struct View<'a> {
            #[serde(flatten)]
            summary: ContainerSummary<'a>,
            #[serde(flatten)]
            detail: Option<&'a Detail>,
        }
        View {
            summary: self.container.summary(),
            detail: self.detail.as_ref(),
        }
        .serialize(serializer)
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Detail {
    #[serde(skip_serializing_if = "String::is_empty")]
    health: String,
    exit_code: Option<i64>,
    oom_killed: Option<bool>,
    network_mode: String,
    networks: Vec<Network>,
    mounts: Vec<Mount>,
    env_keys: BTreeSet<String>,
    #[serde(skip_serializing_if = "String::is_empty")]
    program: String,
    argument_count: usize,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    compose: BTreeMap<&'static str, String>,
    memory_limit_bytes: Option<i64>,
    nano_cpus: Option<i64>,
    cpu_quota: Option<i64>,
    cpu_period: Option<i64>,
    pids_limit: Option<i64>,
    restart_max_retries: Option<i64>,
    ownership: &'static str,
    exposure: Vec<&'static str>,
}

#[derive(Serialize)]
struct Network {
    name: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    id: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    ipv4: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    ipv6: String,
}

#[derive(Serialize)]
struct Mount {
    #[serde(rename = "type")]
    kind: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    name: String,
    destination: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    source: String,
    writable: bool,
}

fn project_detail(inspect: &Value, target: Target) -> Detail {
    let state = &inspect["State"];
    let host = &inspect["HostConfig"];
    let config = &inspect["Config"];
    let mut networks: Vec<_> = inspect["NetworkSettings"]["Networks"]
        .as_object()
        .into_iter()
        .flatten()
        .map(|(name, endpoint)| Network {
            name: name.clone(),
            id: text(&endpoint["NetworkID"]).into(),
            ipv4: text(&endpoint["IPAddress"]).into(),
            ipv6: text(&endpoint["GlobalIPv6Address"]).into(),
        })
        .collect();
    networks.sort_unstable_by(|left, right| left.name.cmp(&right.name));
    let mounts = array(&inspect["Mounts"])
        .iter()
        .filter(|mount| mount.is_object())
        .map(|mount| Mount {
            kind: text(&mount["Type"]).into(),
            name: text(&mount["Name"]).into(),
            destination: text(&mount["Destination"]).into(),
            source: if matches!(target, Target::User | Target::Panel) {
                text(&mount["Source"]).into()
            } else {
                String::new()
            },
            writable: mount["RW"] == true,
        })
        .collect();
    let env_keys = array(&config["Env"])
        .iter()
        .filter_map(|entry| text(entry).split_once('='))
        .filter(|(key, _)| !key.is_empty())
        .map(|(key, _)| key.to_owned())
        .collect();
    Detail {
        health: text(&state["Health"]["Status"]).into(),
        exit_code: integer(&state["ExitCode"]),
        oom_killed: state["OOMKilled"].as_bool(),
        network_mode: text(&host["NetworkMode"]).into(),
        networks,
        mounts,
        env_keys,
        program: path_base(text(&inspect["Path"])).into(),
        argument_count: array(&inspect["Args"]).len(),
        compose: compose(&config["Labels"]),
        memory_limit_bytes: integer(&host["Memory"]),
        nano_cpus: integer(&host["NanoCpus"]),
        cpu_quota: integer(&host["CpuQuota"]),
        cpu_period: integer(&host["CpuPeriod"]),
        pids_limit: integer(&host["PidsLimit"]),
        restart_max_retries: integer(&host["RestartPolicy"]["MaximumRetryCount"]),
        ownership: target.ownership(),
        exposure: exposure(inspect),
    }
}

fn path_base(path: &str) -> &str {
    let location = path.trim_end_matches('/');
    if location.is_empty() && !path.is_empty() {
        "/"
    } else {
        location.rsplit('/').next().unwrap_or_default()
    }
}

fn exposure(inspect: &Value) -> Vec<&'static str> {
    let host = &inspect["HostConfig"];
    let mut flags = Vec::new();
    if host["Privileged"] == true {
        flags.push("privileged");
    }
    for (key, flag) in [
        ("NetworkMode", "host-network"),
        ("PidMode", "host-pid"),
        ("IpcMode", "host-ipc"),
        ("UTSMode", "host-uts"),
        ("UsernsMode", "host-user"),
    ] {
        if host[key] == "host" {
            flags.push(flag);
        }
    }
    if !array(&host["CapAdd"]).is_empty() {
        flags.push("cap-add");
    }
    if !array(&host["Devices"]).is_empty() || !array(&host["DeviceRequests"]).is_empty() {
        flags.push("devices");
    }
    if array(&inspect["Mounts"]).iter().any(|mount| {
        ["Source", "Destination"]
            .into_iter()
            .any(|key| matches!(path_base(text(&mount[key])), "docker.sock" | "podman.sock"))
    }) {
        flags.push("docker-socket");
    }
    let user = text(&inspect["Config"]["User"]);
    if user.is_empty() || matches!(user.split(':').next(), Some("0" | "root")) {
        flags.push("root-user");
    }
    flags
}
