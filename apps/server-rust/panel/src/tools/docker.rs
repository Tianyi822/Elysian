pub(crate) mod images;
pub(crate) mod lifecycle;

use super::{
    Ticket, digest,
    events::{Outcome, ToolError},
};
use crate::{
    docker::{AgentErrorKind, Docker, Error, registry_presets},
    platform::capacity::{HostCapacity, Report as CapacityReport},
};
use serde::Serialize;
use serde_json::{
    Value, json,
    value::{RawValue, to_raw_value},
};
use std::io;
use tokio_util::sync::CancellationToken;

#[derive(Default)]
pub(super) struct DockerArguments {
    id: String,
    detail: bool,
    tail: i64,
    legacy: bool,
    argument: String,
    registry: String,
}

#[derive(Clone, Copy)]
pub(super) struct DockerRead {
    pub(super) name: &'static str,
    description: &'static str,
    action: &'static str,
    version: &'static str,
}

impl DockerRead {
    const ALL: [Self; 22] = [
        Self {
            name: "docker_containers_list",
            description: "列出容器摘要，最多 200 条；超限时标记截断",
            action: "docker_containers_list",
            version: "1",
        },
        Self {
            name: "docker_images_list",
            description: "列出镜像摘要，最多 200 条；超限时标记截断",
            action: "docker_images_list",
            version: "1",
        },
        Self {
            name: "docker_context_view",
            description: "返回面板 Docker 运行上下文事实：挂载根、保留端口与面板自身所在容器 ID（未识别时 identified 为 false）",
            action: "docker_context_view",
            version: "1",
        },
        Self {
            name: "docker_policy_view",
            description: "返回挂载根与保留端口这两条策略事实",
            action: "docker_policy_view",
            version: "1",
        },
        Self {
            name: "docker_self_container",
            description: "返回面板自身所在容器的 ID，未识别时 identified 为 false",
            action: "docker_self_container",
            version: "1",
        },
        Self {
            name: "docker_networks_list",
            description: "只读列出本机网络、网段和关联容器，结果有界",
            action: "networks_list",
            version: "1",
        },
        Self {
            name: "docker_volumes_list",
            description: "只读列出本机卷及引用容器，结果有界",
            action: "volumes_list",
            version: "1",
        },
        Self {
            name: "docker_host_capacity",
            description: "只读核对创建容器前的宿主容量：返回可用内存、系统保留量与 small/medium/large 各档位当前能否容纳，读数不可得时明确说明。不创建任何资源；提交创建时会按同一口径再核对一次",
            action: "host_capacity",
            version: "1",
        },
        Self {
            name: "docker_container_stats",
            description: "只读采样指定本机容器的 CPU、内存、PID、网络和磁盘 IO。需要完整容器 ID；面板自身和内部容器拒绝",
            action: "stats",
            version: "1",
        },
        Self {
            name: "docker_image_inspect",
            description: "只读查看本机已安装镜像的完整 ID、名称、标签、摘要、大小和时间；不查询远程镜像库，不返回镜像构建历史或配置",
            action: "inspect",
            version: "1",
        },
        Self {
            name: "docker_registry_list",
            description: "只读列出镜像源预设，供查询或拉取失败后逐次选择其他源；不代表源当前可达。已知镜像名可直接查标签，每源失败后避免重复尝试，受本轮预算约束",
            action: "registry_list",
            version: "1",
        },
        Self {
            name: "docker_registry_probe",
            description: "只读按需探测单个镜像源：10 秒内下载最多 1 MiB Alpine 样本；只代表当次样本，不保证 MySQL 可用，不启动镜像拉取；无需预先测试全部源",
            action: "registry_probe",
            version: "1",
        },
        Self {
            name: "registry_host_check",
            description: "校验镜像源主机名是否合法并解析为公网地址；会发起一次 DNS 解析",
            action: "registry_host_check",
            version: "1",
        },
        Self {
            name: "docker_image_search",
            description: "按关键词搜索 Docker 镜像名称，可指定镜像源；只读，不拉取镜像。searchable=false 表示搜索不可用而非镜像不存在；已知名称可直接查版本，失败可用 docker_registry_list 选择其他源，每源逐次尝试，勿重复失败查询",
            action: "search",
            version: "1",
        },
        Self {
            name: "docker_image_tags",
            description: "查询 Docker 镜像仓库的可用版本标签，可指定镜像源；只读，不拉取镜像。searchable=false 不表示镜像不存在；查询失败可用 docker_registry_list 换源，不重复已失败的源",
            action: "tags",
            version: "1",
        },
        Self {
            name: "docker_container_inspect",
            description: "只读查看指定本机容器，含用户自装容器；detail=true 返回健康、资源、网络、挂载及风险摘要。面板自身与内部容器拒绝",
            action: "inspect",
            version: "5",
        },
        Self::legacy_inspect("4"),
        Self::legacy_inspect("3"),
        Self::legacy_inspect("2"),
        Self::legacy_inspect("1"),
        Self {
            name: "docker_container_logs",
            description: "只读读取指定本机容器的最近日志，含用户自装容器；面板自身与内部容器拒绝。日志可能含应用打印的凭据；缺省 100 行，最多 500 行及 64 KiB，需完整容器 ID",
            action: "logs",
            version: "2",
        },
        Self {
            name: "docker_container_logs",
            description: "只读读取面板纳管容器的最近日志（stdout 与 stderr 合并、带时间戳）；缺省 100 行最多 500 行、结果上限 64 KiB 保最新；需完整 64 位容器 ID，未纳管容器拒绝",
            action: "logs",
            version: "1",
        },
    ];

    const fn legacy_inspect(version: &'static str) -> Self {
        Self {
            name: "docker_container_inspect",
            description: "只读查看本机指定完整 ID 容器的状态、镜像、端口、启动时间与重启策略；不返回环境变量、启动命令或挂载内容",
            action: "inspect",
            version,
        }
    }

    pub(super) fn current_descriptors() -> Vec<Box<RawValue>> {
        let mut seen = std::collections::HashSet::new();
        Self::ALL
            .into_iter()
            .filter(|tool| {
                !matches!(
                    tool.name,
                    "docker_policy_view" | "docker_self_container" | "registry_host_check"
                ) && seen.insert(tool.name)
            })
            .map(Self::descriptor)
            .collect()
    }

    pub(super) fn for_digest(expected: &str) -> Option<(Self, Box<RawValue>)> {
        Self::ALL.into_iter().find_map(|tool| {
            let raw = tool.descriptor();
            (digest(raw.get().as_bytes()) == expected).then_some((tool, raw))
        })
    }

    fn descriptor(self) -> Box<RawValue> {
        #[derive(Serialize)]
        struct Descriptor {
            name: &'static str,
            description: &'static str,
            parameters: serde_json::Value,
            metadata: Metadata,
        }

        // Field order is part of the frozen Go PublicSchema digest.
        #[derive(Serialize)]
        #[serde(rename_all = "camelCase")]
        struct Metadata {
            domain: &'static str,
            action: &'static str,
            effect: &'static str,
            exposure: &'static str,
            #[serde(skip_serializing_if = "Option::is_none")]
            resource_type: Option<&'static str>,
            #[serde(skip_serializing_if = "Option::is_none")]
            resource_key_argument: Option<&'static str>,
            backend: &'static str,
            version: &'static str,
            read_only: bool,
            default: bool,
        }
        to_raw_value(&Descriptor {
            name: self.name,
            description: self.description,
            parameters: self.parameters(),
            metadata: Metadata {
                domain: "docker",
                action: self.action,
                effect: "read",
                exposure: "agent",
                resource_type: self.resource_type(),
                resource_key_argument: self.resource_type().map(|_| "id"),
                backend: "domain",
                version: self.version,
                read_only: true,
                default: true,
            },
        })
        .expect("serializable Docker descriptor")
    }

    pub(super) fn resource_type(self) -> Option<&'static str> {
        match self.name {
            "docker_container_stats" | "docker_container_inspect" | "docker_container_logs" => {
                Some("docker-container")
            }
            "docker_image_inspect" => Some("docker-image"),
            _ => None,
        }
    }

    fn required_argument(self) -> Option<&'static str> {
        match self.name {
            "docker_registry_probe" => Some("registry"),
            "registry_host_check" => Some("host"),
            "docker_image_search" => Some("term"),
            "docker_image_tags" => Some("name"),
            _ => None,
        }
    }

    fn parameters(self) -> Value {
        let mut properties = json!({});
        if self.resource_type().is_some() {
            properties["id"] = json!({"type":"string"});
        }
        match self.name {
            "docker_image_inspect" | "docker_container_inspect" => {
                properties["id"]["description"] = "本地列表返回的完整对象 ID".into();
            }
            "docker_container_logs" => {
                properties["tail"] =
                    json!({"description":"读取行数，1 至 500，缺省 100","type":"integer"});
            }
            "registry_host_check" => {
                properties["host"] =
                    json!({"description":"镜像源主机名，可含端口","type":"string"});
            }
            "docker_registry_probe" => {
                properties["registry"] = json!({"type":"string"});
            }
            "docker_image_search" | "docker_image_tags" => {
                properties[self.required_argument().expect("image query argument")] =
                    json!({"type":"string"});
                properties["registry"] = json!({"type":"string"});
            }
            _ => (),
        }
        if self.name == "docker_container_inspect" {
            match self.version {
                "5" => properties["detail"] = json!({"type":"boolean"}),
                "2" | "3" => {
                    let mut query = json!({"additionalProperties":false,"properties":{
                        "id":{"type":"string"},"metadata":{"type":"boolean"},"metrics":{"type":"boolean"}
                    },"required":["id"],"type":"object"});
                    if self.version == "3" {
                        query["description"] = "首次检查省略此项，先取得登记摘要和 revision；仅按需读取某个登记的元数据或指标".into();
                        query["properties"]["id"]["description"] =
                            "基础检查结果 database.databases[].id 中的数据库登记 ID，不是容器 ID"
                                .into();
                    }
                    properties["database"] = query;
                }
                _ => (),
            }
        }
        let mut parameters =
            json!({"additionalProperties":false,"properties":properties,"type":"object"});
        if self.resource_type().is_some() {
            parameters["required"] = json!(["id"]);
        }
        if let Some(name) = self.required_argument() {
            parameters["required"] = json!([name]);
        }
        parameters
    }

    pub(super) fn args(self, value: &Value, raw: &RawValue) -> kardia::Result<DockerArguments> {
        const INVALID: &str = "tool-arguments-rejected: 参数不符合 Docker 工具描述符";
        let fields = value.as_object().ok_or(INVALID)?;
        let mut args = DockerArguments::default();
        if self.resource_type().is_some() {
            args.id = value["id"].as_str().ok_or(INVALID)?.into();
        }
        let required = self.required_argument();
        if let Some(name) = required {
            args.argument = value[name].as_str().ok_or(INVALID)?.into();
        }
        for (name, field) in fields {
            match (self.name, self.version, name.as_str()) {
                (_, _, "id") if self.resource_type().is_some() => (),
                (_, _, name) if required == Some(name) => (),
                ("docker_image_search" | "docker_image_tags", _, "registry") => {
                    args.registry = field.as_str().ok_or(INVALID)?.into();
                }
                ("docker_container_inspect", "5", "detail") => {
                    args.detail = field.as_bool().ok_or(INVALID)?;
                }
                ("docker_container_inspect", "2" | "3", "database") => {
                    let query = field.as_object().ok_or(INVALID)?;
                    if !field["id"].is_string()
                        || !query.iter().all(|(name, field)| match name.as_str() {
                            "id" => field.is_string(),
                            "metadata" | "metrics" => field.is_boolean(),
                            _ => false,
                        })
                    {
                        return Err(INVALID.into());
                    }
                }
                ("docker_container_logs", _, "tail") => {
                    let number = elysian_go_compat::json::raw_field(raw.get().as_bytes(), |key| {
                        key == "tail"
                    })?
                    .ok_or(INVALID)?;
                    args.tail = crate::json_number::exact_integer(number.get()).ok_or(INVALID)?;
                }
                _ => return Err(INVALID.into()),
            }
        }
        args.legacy = match self.name {
            "docker_container_inspect" => self.version != "5",
            "docker_container_logs" => self.version == "1",
            _ => false,
        };
        Ok(args)
    }
}

#[derive(Clone)]
pub struct ReadTools {
    docker: Docker,
    capacity: Option<HostCapacity>,
}

impl ReadTools {
    pub fn new(docker: Docker) -> Self {
        Self {
            docker,
            capacity: None,
        }
    }
    pub(crate) fn with_capacity(mut self, capacity: HostCapacity) -> Self {
        self.capacity = Some(capacity);
        self
    }
    pub fn available(&self) -> bool {
        self.docker.service().is_some()
    }

    pub(super) async fn invoke(
        &self,
        tool: DockerRead,
        args: DockerArguments,
        ticket: Ticket,
        cancel: CancellationToken,
    ) -> Outcome {
        let check = ticket.clone();
        let token = cancel.clone();
        tokio::task::spawn_blocking(move || check.consume_backend(&token))
            .await
            .map_err(|_| "Docker 工具授权检查异常退出")??;
        tokio::select! {
            biased;
            _ = cancel.cancelled() => Err("调用已取消".into()),
            result = self.read_args(tool.name, &args) => {
                let raw = result.map_err(|error| {
                    if let Some((kind, message)) = error.get_ref()
                        .and_then(|cause| cause.downcast_ref::<crate::docker::Error>())
                        .and_then(crate::docker::Error::business)
                    {
                        let (code, not_dispatched) = match kind {
                            AgentErrorKind::Observation => ("docker-observation-failed", false),
                            AgentErrorKind::Rejected => ("docker-operation-rejected", true),
                            AgentErrorKind::InvalidRequest => ("docker-invalid-request", false),
                            AgentErrorKind::Logs => ("docker-logs-failed", false),
                            AgentErrorKind::RegistryQuery => ("docker-registry-query-failed", false),
                        };
                        return ToolError::Business {code, message: message.into(), not_dispatched};
                    }
                    ToolError::Internal("Docker 工具执行失败，请检查引擎状态与调用参数".into())
                })?;
                serde_json::from_str(raw.get()).map_err(|error| ToolError::Internal(error.to_string()))
            }
        }
    }

    pub async fn read(&self, tool: &str) -> io::Result<Box<RawValue>> {
        self.read_args(tool, &DockerArguments::default()).await
    }

    async fn read_args(&self, tool: &str, args: &DockerArguments) -> io::Result<Box<RawValue>> {
        let service = self
            .docker
            .service()
            .ok_or_else(|| io::Error::other("只读工具依赖不可用"))?;
        match tool {
            "docker_registry_list" => Ok(registry_presets().to_owned()),
            "docker_registry_probe" => encode(
                &service
                    .probe_registry(&args.argument)
                    .await
                    .map_err(Error::registry_query)
                    .map_err(io::Error::other)?,
            ),
            "registry_host_check" => {
                service
                    .check_registry_host(&args.argument)
                    .await
                    .map_err(|error| io::Error::other(error.to_string()))?;
                encode(&json!({"host":args.argument,"allowed":true}))
            }
            "docker_image_search" => encode(
                &service
                    .search_images(&args.argument, &args.registry)
                    .await
                    .map_err(Error::registry_query)
                    .map_err(io::Error::other)?,
            ),
            "docker_image_tags" => encode(
                &service
                    .image_tags(&args.argument, &args.registry)
                    .await
                    .map_err(Error::registry_query)
                    .map_err(io::Error::other)?,
            ),
            "docker_container_inspect" => encode(
                &service
                    .agent_container_inspect(&args.id, args.legacy, args.detail)
                    .await
                    .map_err(io::Error::other)?,
            ),
            "docker_container_logs" => encode(
                &service
                    .agent_logs(&args.id, args.tail, args.legacy)
                    .await
                    .map_err(io::Error::other)?,
            ),
            "docker_image_inspect" => encode(
                &service
                    .agent_image_inspect(&args.id)
                    .await
                    .map_err(io::Error::other)?,
            ),
            "docker_containers_list" => {
                let rows = service.containers().await.map_err(io::Error::other)?;
                encode(
                    &rows
                        .iter()
                        .take(200)
                        .map(crate::docker::Container::summary)
                        .collect::<Vec<_>>(),
                )
            }
            "docker_images_list" => {
                let mut rows = service.images().await.map_err(io::Error::other)?;
                rows.truncate(200);
                encode(&rows)
            }
            "docker_networks_list" => encode(&service.networks().await.map_err(io::Error::other)?),
            "docker_volumes_list" => encode(&service.volumes().await.map_err(io::Error::other)?),
            "docker_container_stats" => encode(
                &service
                    .agent_stats(&args.id)
                    .await
                    .map_err(io::Error::other)?,
            ),
            "docker_host_capacity" => {
                let capacity = self.capacity.clone();
                let report = tokio::task::spawn_blocking(move || {
                    capacity.map_or_else(CapacityReport::unavailable, |capacity| capacity.sample())
                })
                .await
                .map_err(io::Error::other)?;
                encode(&report)
            }
            "docker_policy_view" => encode(&json!({
                "mount_root":service.policy().mount_root,"reserved_ports":service.policy().reserved_ports
            })),
            "docker_self_container" => encode(&json!({
                "id":service.self_id(),"identified":!service.self_id().is_empty()
            })),
            "docker_context_view" => {
                let runtime = service.panel_runtime();
                let note = match runtime {
                    "host" => "面板直接运行在宿主机，没有自身容器 ID",
                    "container" => "已识别面板自身容器",
                    _ => "面板运行位置未能确认，扩展容器路径暂不可用",
                };
                encode(&json!({
                    "mount_root":service.policy().mount_root,"reserved_ports":service.policy().reserved_ports,
                    "self_container_id":service.self_id(),"identified":!service.self_id().is_empty(),
                    "panel_runtime":runtime,"runtime_note":note
                }))
            }
            _ => Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "工具调用被策略拒绝",
            )),
        }
    }
}
fn encode(value: &impl Serialize) -> io::Result<Box<RawValue>> {
    to_raw_value(value).map_err(io::Error::other)
}
