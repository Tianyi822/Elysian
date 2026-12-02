pub(super) mod input;
pub(super) mod mounts;
#[cfg(test)]
mod tests;

use super::{
    Container, Docker, Error, Image, MAX_JSON, Policy, Result, Service, encode_id,
    image_mutations::engine_message, inventory::text, published_ports, query, valid_web_id, views,
};
use crate::maintenance::Permit;
use axum::http::{Method, StatusCode};
use hyper::body::Bytes;
use input::{Binding, Input};
use mounts::Mount;
use serde::Serialize;
use serde_json::Value;
use std::{
    collections::{BTreeMap, HashSet},
    time::Duration,
};
use tokio::time::timeout;

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Created {
    #[serde(flatten)]
    container: Container,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    firewall_results: Vec<FirewallResult>,
}

#[derive(Serialize)]
struct FirewallResult {
    port: u16,
    protocol: &'static str,
    state: &'static str,
    #[serde(skip_serializing_if = "String::is_empty")]
    detail: String,
}

struct Spec {
    name: String,
    body: Bytes,
    mounts: Vec<Mount>,
    ports: Vec<Binding>,
}

#[derive(Serialize)]
#[serde(rename_all = "PascalCase")]
struct EngineCreate<'a> {
    image: &'a str,
    labels: BTreeMap<&'static str, &'static str>,
    host_config: HostConfig<'a>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    cmd: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    env: Vec<String>,
}

#[derive(Serialize)]
#[serde(rename_all = "PascalCase")]
struct HostConfig<'a> {
    restart_policy: Restart<'a>,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    port_bindings: BTreeMap<String, Vec<EngineBinding<'a>>>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    mounts: Vec<EngineMount<'a>>,
}

#[derive(Serialize)]
#[serde(rename_all = "PascalCase")]
struct Restart<'a> {
    name: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    maximum_retry_count: Option<u8>,
}

#[derive(Serialize)]
#[serde(rename_all = "PascalCase")]
struct EngineBinding<'a> {
    host_port: String,
    host_ip: &'a str,
}

#[derive(Serialize)]
#[serde(rename_all = "PascalCase")]
struct EngineMount<'a> {
    r#type: &'static str,
    source: &'a str,
    target: &'a str,
}

impl Docker {
    pub(crate) async fn create_container(
        &self,
        body: Value,
        permit: Option<Permit>,
    ) -> Result<Created> {
        let docker = self.clone();
        self.track_mutation(permit, async move {
            docker
                .service()
                .expect("Docker readiness is fixed")
                .create(body)
                .await
        })
        .await
    }
}

impl Service {
    async fn create(&self, body: Value) -> Result<Created> {
        let mutations = self
            .mutations
            .as_ref()
            .expect("container creation state configured");
        let _create = mutations.creation.lock().await;
        if self.stop.is_cancelled() {
            return Err(Error::http(
                StatusCode::SERVICE_UNAVAILABLE,
                "容器操作服务已停止",
            ));
        }
        let containers = self.containers().await?;
        let images = self.images().await?;
        let policy = Policy {
            mount_root: self.policy.mount_root.clone(),
            reserved_ports: self.policy.reserved_ports,
        };
        let mut spec =
            tokio::task::spawn_blocking(move || build_spec(&body, &containers, &images, &policy))
                .await
                .map_err(|_| Error::message("容器创建配置校验失败"))??;
        let _name = mutations.reserve(&spec.name)?;
        let _database = mutations.reserve_database("", &spec.name)?;
        mutations.verify("", &spec.name).await?;
        let mounts = std::mem::take(&mut spec.mounts);
        tokio::task::spawn_blocking(move || {
            for mount in mounts {
                mount.prepare()?;
            }
            Ok::<_, Error>(())
        })
        .await
        .map_err(|_| Error::message("容器挂载目录准备失败"))??;

        let query = query(&[("name", &spec.name)]);
        let reply = timeout(
            Duration::from_secs(30),
            self.engine.json_request_body(
                Method::POST,
                &format!("/containers/create?{query}"),
                MAX_JSON,
                Some(spec.body),
            ),
        )
        .await
        .map_err(|_| Error::message("Docker 请求超时"))??;
        if !reply.status.is_success() {
            return Err(Error::message(format!(
                "创建容器失败（HTTP {}）：{}",
                reply.status.as_u16(),
                engine_message(&reply.value, "未知错误")
            )));
        }
        let id = text(&reply.value["Id"]);
        if id.is_empty() {
            return Err(Error::message("创建容器响应缺少 Id"));
        }
        let route = format!("/containers/{}", encode_id(id));
        let started = self
            .write_request(Method::POST, &format!("{route}/start"))
            .await?;
        if !matches!(
            started.status,
            StatusCode::OK | StatusCode::NO_CONTENT | StatusCode::NOT_MODIFIED
        ) {
            let fallback = format!("HTTP {}", started.status.as_u16());
            let reason = engine_message(&started.value, &fallback);
            let deleted = self
                .write_request(Method::DELETE, &route)
                .await
                .is_ok_and(|reply| {
                    matches!(
                        reply.status,
                        StatusCode::OK | StatusCode::NO_CONTENT | StatusCode::NOT_FOUND
                    )
                });
            let suffix = if deleted {
                String::new()
            } else {
                format!("且撤销失败，容器 ID 为 {id}")
            };
            return Err(Error::invalid_request(format!(
                "容器启动失败，已撤销创建：{reason}{suffix}"
            )));
        }
        let readback = self.inspect_for_mutation(id).await?;
        if text(&readback.value["Id"]) != id {
            return Err(Error::message("容器详情与请求 ID 不匹配"));
        }
        let mut container = views::container(&readback.value, &readback.body, self.self_id())?;
        container.remove_blocked_reason = "";
        let live = if self.firewall.is_some() && spec.ports.iter().any(|port| port.allow) {
            published_ports::inspect(id, &readback.value, false)
        } else {
            Ok(Vec::new())
        };
        let mut firewall_results = Vec::new();
        for port in spec.ports.iter().filter(|port| port.allow) {
            let (state, detail) = if container.id != id
                || container.status != "running"
                || live.is_err()
            {
                ("unknown", "无法确认容器正在发布此端口".into())
            } else if let Some(firewall) = &self.firewall {
                if let Some(binding) = live.as_deref().unwrap_or_default().iter().find(|binding| {
                    binding.host_port == port.port
                        && binding.container_port == port.target
                        && binding.protocol == port.protocol
                        && binding.host_ip == port.ip
                }) {
                    firewall.allow(binding).await
                } else {
                    ("unknown", "Docker 未确认请求中的宿主端口绑定".into())
                }
            } else {
                ("skipped", "当前运行模式不支持宿主防火墙联动".into())
            };
            firewall_results.push(FirewallResult {
                port: port.port,
                protocol: port.protocol,
                state,
                detail,
            });
        }
        Ok(Created {
            container,
            firewall_results,
        })
    }
}

fn build_spec(
    body: &Value,
    containers: &[Container],
    images: &[Image],
    policy: &Policy,
) -> Result<Spec> {
    let input = Input::parse(body)?;
    let image_id =
        normalize_image_id(input.image_id).ok_or_else(|| Error::invalid_request("镜像 ID 无效"))?;
    let image = images
        .iter()
        .find(|image| {
            normalize_image_id(&image.id)
                .is_some_and(|candidate| candidate.eq_ignore_ascii_case(image_id))
        })
        .ok_or_else(|| Error::invalid_request("镜像不存在，无法创建容器"))?;
    let image_id = image_id.to_ascii_lowercase();
    let taken: HashSet<&str> = containers
        .iter()
        .map(|container| container.name.as_str())
        .collect();
    let name = if input.name.is_empty() {
        let base = image.name.replace('/', "-");
        if taken.contains(base.as_str()) {
            (2..)
                .map(|index| format!("{base}-{index}"))
                .find(|name| !taken.contains(name.as_str()))
                .unwrap()
        } else {
            base
        }
    } else {
        if input.name.len() > 64 || !valid_web_id(input.name) {
            return Err(Error::invalid_request(
                "名称须以字母或数字开头，仅含字母、数字、下划线、点与连字符",
            ));
        }
        if taken.contains(input.name) {
            return Err(Error::http(
                StatusCode::CONFLICT,
                format!("容器名称已存在：{}", input.name),
            ));
        }
        input.name.into()
    };

    let mut bindings = BTreeMap::<String, Vec<_>>::new();
    for (index, port) in input.ports.iter().enumerate() {
        if policy.reserved_ports.contains(&port.port) {
            return Err(Error::invalid_request(format!(
                "宿主端口为面板保留：{}",
                port.port
            )));
        }
        let overlaps = |number: i64, protocol: &str, ip: &str| {
            let ip = if ip.is_empty() { "127.0.0.1" } else { ip };
            number == i64::from(port.port)
                && protocol == port.protocol
                && (ip == port.ip || ip == "0.0.0.0" || port.ip == "0.0.0.0")
        };
        if containers
            .iter()
            .flat_map(|container| &container.ports)
            .any(|entry| overlaps(entry.host_port, &entry.protocol, &entry.host_ip))
            || input.ports[..index]
                .iter()
                .any(|entry| overlaps(i64::from(entry.port), entry.protocol, entry.ip))
        {
            return Err(Error::invalid_request(format!(
                "宿主端口已被占用：{}/{}",
                port.port, port.protocol
            )));
        }
        let key = format!("{}/{}", port.target, port.protocol);
        bindings.entry(key).or_default().push(EngineBinding {
            host_port: port.port.to_string(),
            host_ip: port.ip,
        });
    }
    let cmd = input::argv(input.command)?;
    let mounts: Vec<_> = input
        .volumes
        .into_iter()
        .map(|volume| Mount::plan(volume, &policy.mount_root))
        .collect::<Result<_>>()?;
    let body = EngineCreate {
        image: &image_id,
        labels: BTreeMap::from([("elysian.managed", "true")]),
        host_config: HostConfig {
            restart_policy: Restart {
                name: input.restart,
                maximum_retry_count: (input.restart == "on-failure").then_some(0),
            },
            port_bindings: bindings,
            mounts: mounts
                .iter()
                .map(|mount| EngineMount {
                    r#type: "bind",
                    source: &mount.source,
                    target: &mount.target,
                })
                .collect(),
        },
        cmd,
        env: input.env,
    };
    let body = serde_json::to_vec(&body).map_err(|_| Error::message("编码 Docker 创建请求失败"))?;
    Ok(Spec {
        name,
        body: Bytes::from(body),
        mounts,
        ports: input.ports,
    })
}

fn normalize_image_id(value: &str) -> Option<&str> {
    let id = views::object_id(value.trim());
    (id.len() == 64 && id.bytes().all(|c| c.is_ascii_hexdigit())).then_some(id)
}
