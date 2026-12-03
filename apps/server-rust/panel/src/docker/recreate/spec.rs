use super::{Change, Mount, Patch, Source, clean_path, nonzero, text};
use crate::docker::{
    Error, Result, Service,
    container_create::{
        input::{Volume, valid_env_key, validate_env_value},
        mounts,
    },
    encode_id, valid_web_id, views,
};
use axum::http::StatusCode;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use std::collections::{BTreeMap, HashSet};

#[derive(Clone, Default, Deserialize)]
#[serde(default, deny_unknown_fields, rename_all = "camelCase")]
pub(super) struct Environment {
    #[serde(deserialize_with = "super::null_default")]
    key: String,
    value: Option<String>,
    #[serde(deserialize_with = "super::null_default")]
    remove: bool,
}

#[derive(Clone, Default, Deserialize)]
#[serde(default, deny_unknown_fields, rename_all = "camelCase")]
pub(super) struct PortInput {
    #[serde(deserialize_with = "super::null_default")]
    container_port: i64,
    #[serde(deserialize_with = "super::null_default")]
    host_port: i64,
    #[serde(deserialize_with = "super::null_default")]
    protocol: String,
    #[serde(deserialize_with = "super::null_default")]
    host_ip: String,
}

#[derive(Deserialize, Serialize, PartialEq)]
struct DockerPort {
    #[serde(rename = "HostPort")]
    host_port: String,
    #[serde(rename = "HostIp", default)]
    host_ip: String,
}

type Bindings = BTreeMap<String, Vec<DockerPort>>;

pub(super) struct Spec {
    pub(super) body: Value,
    pub(super) changes: Vec<Change>,
    mounts: Vec<Mount>,
}

impl Spec {
    pub(super) fn matches(&self, old: &Source, candidate: &Source, patch: &Patch) -> bool {
        if old.argv() != candidate.argv() {
            return false;
        }
        let expected = decode_ports(&self.body["HostConfig"]["PortBindings"]);
        let actual = decode_ports(&candidate.host()["PortBindings"]);
        if expected.is_err() || actual.is_err() || expected.ok() != actual.ok() {
            return false;
        }
        let (Ok(expected), Ok(actual)) = (env(&self.body["Env"]), env(&candidate.config()["Env"]))
        else {
            return false;
        };
        let values = |lines: Vec<String>| {
            let mut result = BTreeMap::new();
            for line in lines {
                if let Some((key, value)) = line.split_once('=') {
                    result.insert(key.to_owned(), value.to_owned());
                } else {
                    result.remove(&line);
                }
            }
            result
        };
        let actual = values(actual);
        if values(expected)
            .iter()
            .any(|(key, value)| actual.get(key) != Some(value))
            || patch
                .env
                .iter()
                .any(|change| change.remove && actual.contains_key(&change.key))
        {
            return false;
        }
        let candidate_mounts = candidate.mounts();
        candidate_mounts.len() == self.mounts.len()
            && self
                .mounts
                .iter()
                .all(|mount| candidate_mounts.contains(mount))
    }
}

impl Service {
    pub(super) async fn build_recreate(
        &self,
        source: &Source,
        patch: &Patch,
        allow_sensitive: bool,
    ) -> Result<Spec> {
        let mut body = source
            .config()
            .as_object()
            .expect("validated configuration")
            .clone();
        let mut host = source
            .host()
            .as_object()
            .expect("validated host configuration")
            .clone();
        host.remove("ConsoleSize");
        body.insert("Image".into(), json!(source.image()));
        if body
            .get("Hostname")
            .is_some_and(|hostname| hostname == &text(&source.raw()["Id"])[..12])
        {
            body.remove("Hostname");
        }
        let mut changes = Vec::new();
        apply_environment(&mut body, &patch.env, &mut changes, allow_sensitive)?;
        if !patch.image_id.is_empty() {
            let requested = views::object_id(&patch.image_id);
            if !super::hex_id(requested) {
                return Err(Error::invalid_request("镜像 ID 无效，须使用完整 ID"));
            }
            let response = self
                .recreate_read(&format!("/images/{}/json", encode_id(requested)))
                .await
                .ok()
                .filter(|response| response.status == StatusCode::OK)
                .ok_or_else(|| Error::invalid_request("所选镜像尚未安装，请先拉取"))?;
            let identity = text(&response.value["Id"]);
            if views::object_id(identity) != requested {
                return Err(Error::invalid_request("镜像身份与选择不匹配"));
            }
            if requested != views::object_id(source.image()) {
                body.insert("Image".into(), json!(identity));
                changes.push(Change::new("镜像", source.image(), identity));
            }
        }
        if let Some(ports) = &patch.ports {
            self.apply_recreate_ports(source, ports, &mut host, &mut body, &mut changes)
                .await?;
        }
        let original = source.mounts();
        let mounts = self
            .apply_recreate_mounts(source, patch, &original, &mut host, &mut changes)
            .await?;
        body.insert("HostConfig".into(), host.into());
        if let Some(networks) = source.raw()["NetworkSettings"]["Networks"].as_object() {
            let endpoints: Map<_, _> = networks
                .iter()
                .filter(|(name, _)| !matches!(name.as_str(), "bridge" | "host" | "none"))
                .map(|(name, old)| {
                    let endpoint: Map<_, _> = ["Aliases", "DriverOpts"]
                        .into_iter()
                        .filter(|field| nonzero(&old[*field]))
                        .map(|field| (field.to_owned(), old[field].clone()))
                        .collect();
                    (name.to_owned(), endpoint.into())
                })
                .collect();
            if !endpoints.is_empty() {
                body.insert(
                    "NetworkingConfig".into(),
                    json!({"EndpointsConfig": endpoints}),
                );
            }
        }
        if changes.is_empty() {
            return Err(Error::invalid_request("配置没有变更"));
        }
        Ok(Spec {
            body: body.into(),
            changes,
            mounts,
        })
    }

    async fn apply_recreate_ports(
        &self,
        source: &Source,
        ports: &[PortInput],
        host: &mut Map<String, Value>,
        body: &mut Map<String, Value>,
        changes: &mut Vec<Change>,
    ) -> Result<()> {
        if source.host()["NetworkMode"] == "host" || nonzero(&source.host()["PublishAllPorts"]) {
            return Err(Error::invalid_request("当前网络设置无法修改端口映射"));
        }
        if ports.len() > 32 {
            return Err(Error::invalid_request("端口映射不能超过 32 条"));
        }
        let mut next = Bindings::new();
        let mut exposed = source.config()["ExposedPorts"]
            .as_object()
            .cloned()
            .unwrap_or_default();
        let mut validated = Vec::new();
        for port in ports {
            let target = validate_port(port.container_port, "容器端口")?;
            let published = validate_port(port.host_port, "宿主端口")?;
            let protocol = match port.protocol.as_str() {
                "" | "tcp" => "tcp",
                "udp" => "udp",
                _ => return Err(Error::invalid_request("端口协议无效")),
            };
            let ip = match port.host_ip.as_str() {
                ip @ ("" | "127.0.0.1" | "0.0.0.0") => ip,
                _ => return Err(Error::invalid_request("hostIp 只允许 127.0.0.1 或 0.0.0.0")),
            };
            let key = format!("{target}/{protocol}");
            exposed.insert(key.clone(), json!({}));
            next.entry(key).or_default().push(DockerPort {
                host_port: published.to_string(),
                host_ip: ip.to_owned(),
            });
            validated.push((published, protocol, ip));
        }
        let previous = decode_ports(&source.host()["PortBindings"])?;
        if previous == next {
            return Ok(());
        }
        let containers = self
            .containers()
            .await
            .map_err(|_| Error::invalid_request("无法核实宿主机端口占用"))?;
        for (index, &(port, protocol, ip)) in validated.iter().enumerate() {
            if self.policy.reserved_ports.contains(&port) {
                return Err(Error::invalid_request(format!(
                    "宿主端口为面板保留：{port}"
                )));
            }
            let occupied = |number: i64, other_protocol: &str, other_ip: &str| {
                let ip = effective_ip(ip);
                let other_ip = effective_ip(other_ip);
                number == i64::from(port)
                    && protocol == other_protocol
                    && (ip == other_ip || ip == "0.0.0.0" || other_ip == "0.0.0.0")
            };
            if containers
                .iter()
                .filter(|container| source.raw()["Id"] != container.id)
                .flat_map(|container| &container.ports)
                .any(|port| occupied(port.host_port, &port.protocol, &port.host_ip))
                || validated[..index]
                    .iter()
                    .any(|&(port, protocol, ip)| occupied(port.into(), protocol, ip))
            {
                return Err(Error::invalid_request(format!(
                    "宿主端口已被占用：{port}/{protocol}"
                )));
            }
        }
        let before = if source.host()["PortBindings"].is_null() {
            "null".to_owned()
        } else {
            encode(&previous)?
        };
        changes.push(Change::new("端口映射", before, encode(&next)?));
        host.insert("PortBindings".into(), json!(next));
        body.insert("ExposedPorts".into(), exposed.into());
        Ok(())
    }

    async fn apply_recreate_mounts(
        &self,
        source: &Source,
        patch: &Patch,
        original: &[Mount],
        host: &mut Map<String, Value>,
        changes: &mut Vec<Change>,
    ) -> Result<Vec<Mount>> {
        let mounts = patch.mounts.as_deref().unwrap_or(original);
        if mounts.len() > 64 {
            return Err(Error::invalid_request("挂载不能超过 64 项"));
        }
        let configured = source.host()["Mounts"]
            .as_array()
            .map(Vec::as_slice)
            .unwrap_or_default();
        let mut binds: Vec<String> =
            serde_json::from_value(source.host()["Binds"].clone()).unwrap_or_default();
        if patch.mounts.is_none() {
            let mut explicit: HashSet<_> = configured
                .iter()
                .map(|mount| text(&mount["Target"]).to_owned())
                .collect();
            explicit.extend(
                binds
                    .iter()
                    .filter_map(|bind| bind.split(':').nth(1).map(str::to_owned)),
            );
            for mount in original
                .iter()
                .filter(|mount| mount.kind == "volume" && !explicit.contains(&mount.target))
            {
                if mount.source.is_empty() {
                    return Err(Error::invalid_request("无法核实现有匿名卷身份"));
                }
                let mode = if mount.read_only { "ro" } else { "rw" };
                binds.push(format!("{}:{}:{mode}", mount.source, mount.target));
            }
            if !binds.is_empty() {
                host.insert("Binds".into(), json!(binds));
            }
            return Ok(original.to_vec());
        }
        if mounts != original {
            changes.push(Change::new("挂载", encode(original)?, encode(mounts)?));
        }
        if nonzero(&source.host()["Tmpfs"]) {
            return Err(Error::invalid_request(
                "包含 tmpfs 的容器请在原部署入口修改挂载",
            ));
        }
        if binds.iter().any(|bind| {
            let mut fields = bind.split(':');
            fields
                .nth(2)
                .is_some_and(|mode| !matches!(mode, "ro" | "rw"))
                || fields.next().is_some()
        }) {
            return Err(Error::invalid_request(
                "含特殊绑定选项的容器请在原入口修改挂载",
            ));
        }
        if configured.iter().any(|mount| {
            [
                "BindOptions",
                "VolumeOptions",
                "TmpfsOptions",
                "ClusterOptions",
                "ImageOptions",
                "Consistency",
            ]
            .iter()
            .any(|option| nonzero(&mount[*option]))
        }) {
            return Err(Error::invalid_request(
                "含特殊挂载选项的容器请在原入口修改挂载",
            ));
        }
        let mut targets = HashSet::new();
        let mut next = Vec::new();
        for mount in mounts {
            if !mount.target.starts_with('/')
                || mount.target == "/"
                || clean_path(&mount.target) != mount.target
                || mount.target.contains('\0')
                || !targets.insert(&mount.target)
            {
                return Err(Error::invalid_request("挂载目标须为不重复的容器绝对路径"));
            }
            let mut mount = mount.clone();
            match mount.kind.as_str() {
                "bind" if !original.contains(&mount) => {
                    let (value, target, root) = (
                        mount.source.clone(),
                        mount.target.clone(),
                        self.policy.mount_root.clone(),
                    );
                    mount.source = tokio::task::spawn_blocking(move || {
                        mounts::Mount::plan(
                            Volume {
                                host: &value,
                                target,
                            },
                            &root,
                        )
                        .ok()
                        .and_then(mounts::Mount::existing_source)
                    })
                    .await
                    .ok()
                    .flatten()
                    .ok_or_else(|| Error::invalid_request("绑定挂载须指向挂载根内的现有路径"))?;
                }
                "bind" => {}
                "volume" => {
                    if !valid_web_id(&mount.source) {
                        return Err(Error::invalid_request("卷名称无效"));
                    }
                    let route = format!("/volumes/{}", encode_id(&mount.source));
                    if !self
                        .recreate_read(&route)
                        .await
                        .is_ok_and(|response| response.status == StatusCode::OK)
                    {
                        return Err(Error::invalid_request("挂载卷不存在或无法核实"));
                    }
                }
                _ => return Err(Error::invalid_request("仅支持修改绑定挂载和已有 Docker 卷")),
            }
            next.push(mount);
        }
        host.remove("Binds");
        host.insert("Mounts".into(), Value::Array(next.iter().map(|mount| json!({
            "Type": mount.kind, "Source": mount.source, "Target": mount.target, "ReadOnly": mount.read_only,
        })).collect()));
        Ok(next)
    }
}

fn validate_port(port: i64, label: &str) -> Result<u16> {
    u16::try_from(port)
        .ok()
        .filter(|port| *port != 0)
        .ok_or_else(|| Error::invalid_request(format!("{label}须为 1-65535 的整数")))
}

fn decode_ports(raw: &Value) -> Result<Bindings> {
    if raw.is_null() {
        return Ok(Bindings::new());
    }
    serde_json::from_value(raw.clone()).map_err(|_| Error::invalid_request("Docker 端口映射无效"))
}

fn effective_ip(ip: &str) -> &str {
    if ip.is_empty() { "127.0.0.1" } else { ip }
}

fn encode(value: &(impl Serialize + ?Sized)) -> Result<String> {
    serde_json::to_string(value).map_err(|_| Error::message("无法编码容器配置"))
}

fn env(raw: &Value) -> Result<Vec<String>> {
    if raw.is_null() {
        return Ok(Vec::new());
    }
    serde_json::from_value(raw.clone()).map_err(|_| Error::message("容器环境变量配置无法读取"))
}

fn apply_environment(
    body: &mut Map<String, Value>,
    patch: &[Environment],
    changes: &mut Vec<Change>,
    allow_sensitive: bool,
) -> Result<()> {
    let mut lines = env(body.get("Env").unwrap_or(&Value::Null))?;
    if patch.len() > 128 {
        return Err(Error::invalid_request("环境变量改动超过上限"));
    }
    let mut seen = HashSet::new();
    for change in patch {
        if !seen.insert(&change.key)
            || !valid_env_key(&change.key)
            || change.remove == change.value.is_some()
        {
            return Err(Error::invalid_request("环境变量改动无效或重复"));
        }
        if !allow_sensitive && views::sensitive_env_key(&change.key) {
            return Err(Error::invalid_request("敏感环境变量请在 Web 修改"));
        }
        let mut entries = lines
            .iter_mut()
            .filter(|line| line.split('=').next() == Some(&change.key));
        let entry = entries.next();
        if entries.next().is_some() {
            return Err(Error::invalid_request("原容器存在重复环境变量"));
        }
        let effect = match (&change.value, entry) {
            (None, Some(line)) => {
                *line = change.key.clone();
                "删除"
            }
            (Some(value), entry) => {
                validate_env_value(value)?;
                let next = format!("{}={value}", change.key);
                match entry {
                    Some(line) if *line == next => continue,
                    Some(line) => {
                        *line = next;
                        "修改"
                    }
                    None => {
                        lines.push(next);
                        "新增"
                    }
                }
            }
            (None, None) => continue,
        };
        changes.push(Change::new(format!("环境变量 {}", change.key), "", effect));
    }
    if !patch.is_empty() {
        body.insert("Env".into(), json!(lines));
    }
    Ok(())
}
