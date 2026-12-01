use super::{Ticket, digest, events::{Outcome, ToolError}};
use crate::docker::Docker;
use serde::Serialize;
use serde_json::{
    json,
    value::{RawValue, to_raw_value},
};
use std::io;
use tokio_util::sync::CancellationToken;

#[derive(Clone, Copy)]
pub(super) struct DockerRead {
    pub(super) name: &'static str,
    description: &'static str,
    action: &'static str,
}

impl DockerRead {
    const ALL: [Self; 7] = [
        Self {
            name: "docker_containers_list",
            description: "列出容器摘要，最多 200 条；超限时标记截断",
            action: "docker_containers_list",
        },
        Self {
            name: "docker_images_list",
            description: "列出镜像摘要，最多 200 条；超限时标记截断",
            action: "docker_images_list",
        },
        Self {
            name: "docker_context_view",
            description: "返回面板 Docker 运行上下文事实：挂载根、保留端口与面板自身所在容器 ID（未识别时 identified 为 false）",
            action: "docker_context_view",
        },
        Self {
            name: "docker_policy_view",
            description: "返回挂载根与保留端口这两条策略事实",
            action: "docker_policy_view",
        },
        Self {
            name: "docker_self_container",
            description: "返回面板自身所在容器的 ID，未识别时 identified 为 false",
            action: "docker_self_container",
        },
        Self {
            name: "docker_networks_list",
            description: "只读列出本机网络、网段和关联容器，结果有界",
            action: "networks_list",
        },
        Self {
            name: "docker_volumes_list",
            description: "只读列出本机卷及引用容器，结果有界",
            action: "volumes_list",
        },
    ];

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
            backend: &'static str,
            version: &'static str,
            read_only: bool,
            default: bool,
        }
        to_raw_value(&Descriptor {
            name: self.name,
            description: self.description,
            parameters: json!({"additionalProperties":false,"properties":{},"type":"object"}),
            metadata: Metadata {
                domain: "docker",
                action: self.action,
                effect: "read",
                exposure: "agent",
                backend: "domain",
                version: "1",
                read_only: true,
                default: true,
            },
        })
        .expect("serializable Docker descriptor")
    }
}

#[derive(Clone)]
pub struct ReadTools(Docker);

impl ReadTools {
    pub fn new(docker: Docker) -> Self {
        Self(docker)
    }
    pub fn available(&self) -> bool {
        self.0.service().is_some()
    }

    pub(super) async fn invoke(
        &self,
        tool: DockerRead,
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
            result = self.read(tool.name) => {
                let raw = result.map_err(|error| {
                    if let Some(message) = error.get_ref()
                        .and_then(|cause| cause.downcast_ref::<crate::docker::Error>())
                        .and_then(crate::docker::Error::observation_message)
                    {
                        return ToolError::Business {code: "docker-observation-failed", message: message.into()};
                    }
                    ToolError::Internal("Docker 工具执行失败，请检查引擎状态与调用参数".into())
                })?;
                serde_json::from_str(raw.get()).map_err(|error| ToolError::Internal(error.to_string()))
            }
        }
    }

    pub async fn read(&self, tool: &str) -> io::Result<Box<RawValue>> {
        let service = self
            .0
            .service()
            .ok_or_else(|| io::Error::other("只读工具依赖不可用"))?;
        match tool {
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
