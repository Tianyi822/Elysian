use super::{Error, Result};
use serde::{
    Deserialize, Serialize,
    de::{MapAccess, Visitor},
};
use serde_json::Value;
use std::{collections::HashMap, fmt};
use time::{OffsetDateTime, format_description::well_known::Rfc3339};

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Port {
    pub(super) container_port: u16,
    pub(super) host_port: i64,
    pub(super) protocol: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub(super) host_ip: String,
}

#[derive(Serialize)]
struct Variable {
    key: String,
    value: Option<String>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Mount {
    host_path: String,
    container_path: String,
    kind: String,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Container {
    pub(super) id: String,
    pub(super) name: String,
    pub(super) status: &'static str,
    pub(super) image_id: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub(super) image_ref: String,
    pub(super) ports: Vec<Port>,
    created_at: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub(super) started_at: String,
    command: String,
    env: Vec<Variable>,
    volumes: Vec<Mount>,
    restart_policy: &'static str,
    #[serde(skip_serializing_if = "str::is_empty")]
    pub(super) remove_blocked_reason: &'static str,
}

/// This explicit projection may be recorded in Agent history.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ContainerSummary<'a> {
    id: &'a str,
    name: &'a str,
    status: &'a str,
    image_id: &'a str,
    #[serde(skip_serializing_if = "str::is_empty")]
    image_ref: &'a str,
    ports: &'a [Port],
    created_at: &'a str,
    #[serde(skip_serializing_if = "str::is_empty")]
    started_at: &'a str,
    restart_policy: &'a str,
}

impl Container {
    pub(crate) fn summary(&self) -> ContainerSummary<'_> {
        ContainerSummary {
            id: &self.id,
            name: &self.name,
            status: self.status,
            image_id: &self.image_id,
            image_ref: &self.image_ref,
            ports: &self.ports,
            created_at: &self.created_at,
            started_at: &self.started_at,
            restart_policy: self.restart_policy,
        }
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Image {
    pub(super) id: String,
    pub(super) name: String,
    pub(super) tag: String,
    digest: String,
    size_mb: i64,
    pulled_at: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub(super) other_tags: Vec<String>,
}

impl Image {
    pub(super) fn matches_digest(&self, hex: &str) -> bool {
        let content = format!("sha256:{hex}");
        self.id == hex
            || self.digest == content
            || self
                .digest
                .rsplit_once('@')
                .is_some_and(|(_, digest)| digest == content)
    }

    pub(super) fn has_primary_tag(&self, name: &str, tag: &str) -> bool {
        self.name == name && self.tag == tag
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Policy {
    pub mount_root: String,
    pub reserved_ports: [u16; 3],
}

fn required<'a>(field: &'a Value, message: &'static str) -> Result<&'a str> {
    field.as_str().ok_or_else(|| Error::message(message))
}
fn string(field: &Value) -> &str {
    field.as_str().unwrap_or_default()
}
pub(super) fn object_id(raw: &str) -> &str {
    raw.strip_prefix("sha256:").unwrap_or(raw)
}
fn fields(value: &Value, message: &'static str) -> Result<()> {
    if value.is_object() {
        Ok(())
    } else {
        Err(Error::message(message))
    }
}

pub(super) fn container(inspect: &Value, raw: &[u8], self_id: &str) -> Result<Container> {
    fields(inspect, "容器详情格式无效：根对象必须是对象")?;
    let raw_id = required(&inspect["Id"], "容器详情格式无效：缺少 Id")?;
    let name = required(&inspect["Name"], "容器详情格式无效：缺少 Name")?;
    let state = &inspect["State"];
    fields(state, "容器详情格式无效：缺少 State")?;
    let status = match required(&state["Status"], "容器详情格式无效：缺少 State.Status")?
    {
        "running" => "running",
        "restarting" => "restarting",
        "paused" => "paused",
        _ => "stopped",
    };
    let started_at = string(&state["StartedAt"]);
    let started_at = if status == "stopped" || started_at.starts_with("0001-01-01") {
        ""
    } else {
        started_at
    };
    let created_at = required(&inspect["Created"], "容器详情格式无效：缺少 Created")?;
    let config = &inspect["Config"];
    fields(config, "容器详情格式无效：缺少 Config")?;
    let env = environment(config)?;
    let host = &inspect["HostConfig"];
    fields(host, "容器详情格式无效：缺少 HostConfig")?;
    let ports = if host["PortBindings"].is_object() {
        ordered_ports(raw)?
    } else {
        Vec::new()
    };
    let restart_policy = match string(&host["RestartPolicy"]["Name"]) {
        "always" => "always",
        "on-failure" => "on-failure",
        "unless-stopped" => "unless-stopped",
        _ => "no",
    };
    let args = inspect["Args"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str);
    let command = std::iter::once(string(&inspect["Path"]))
        .chain(args)
        .filter(|part| !part.is_empty())
        .map(quote_command)
        .collect::<Vec<_>>()
        .join(" ");
    let volumes = mounts(&inspect["Mounts"])?;
    let image_id = required(&inspect["Image"], "容器详情格式无效：缺少 Image")?;
    let labels = &config["Labels"];
    let remove_blocked_reason = if !raw_id.is_empty() && self_id.starts_with(raw_id) {
        "不能对面板所在的容器执行该操作"
    } else if labels["elysian.database"] == "true" {
        "数据库容器须在数据库页使用“删除容器及数据”操作"
    } else if labels["elysian.website"] == "true" {
        "网站容器须在网站页处理"
    } else {
        ""
    };
    Ok(Container {
        id: object_id(raw_id).into(),
        name: name.strip_prefix('/').unwrap_or(name).into(),
        status,
        image_id: object_id(image_id).into(),
        image_ref: string(&config["Image"]).into(),
        ports,
        created_at: created_at.into(),
        started_at: started_at.into(),
        command,
        env,
        volumes,
        restart_policy,
        remove_blocked_reason,
    })
}

fn quote_command(arg: &str) -> String {
    if arg.contains([' ', '\t', '\n', '\r', '\'', '"']) {
        format!("'{}'", arg.replace('\'', "'\\''"))
    } else {
        arg.into()
    }
}

fn environment(config: &Value) -> Result<Vec<Variable>> {
    let Some(env) = config.get("Env") else {
        return Ok(Vec::new());
    };
    let lines = env
        .as_array()
        .ok_or_else(|| Error::message("容器详情格式无效：Config.Env 必须是数组"))?;
    let mut vars = Vec::with_capacity(lines.len());
    for line in lines {
        let text = required(line, "容器详情格式无效：环境变量行必须是字符串")?;
        let mut bytes = text.bytes();
        if bytes
            .next()
            .is_some_and(|byte| byte.is_ascii_alphabetic() || byte == b'_')
            && bytes.all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
        {
            // Docker uses a bare key to unset an inherited environment variable.
            continue;
        }
        let (key, value) = text
            .split_once('=')
            .filter(|(key, _)| !key.is_empty())
            .ok_or_else(|| Error::message("容器详情格式无效：环境变量行格式错误"))?;
        vars.push(Variable {
            key: key.into(),
            value: (!sensitive_env_key(key)).then(|| value.to_owned()),
        });
    }
    Ok(vars)
}

pub(super) fn sensitive_env_key(key: &str) -> bool {
    let upper = key.to_uppercase();
    ["PASSWORD", "PASSWD", "SECRET", "TOKEN", "CREDENTIAL", "KEY"]
        .iter()
        .any(|pattern| upper.contains(pattern))
}

fn mounts(value: &Value) -> Result<Vec<Mount>> {
    let entries = value
        .as_array()
        .ok_or_else(|| Error::message("容器详情格式无效：Mounts 必须是数组"))?;
    entries
        .iter()
        .map(|entry| {
            fields(entry, "容器详情格式无效：挂载项格式错误")?;
            let kind = required(&entry["Type"], "容器详情格式无效：挂载类型无效")?;
            let container_path =
                required(&entry["Destination"], "容器详情格式无效：挂载目标路径无效")?;
            let host_path = match kind {
                "bind" => required(&entry["Source"], "容器详情格式无效：bind 挂载源无效")?,
                "volume" => required(&entry["Name"], "容器详情格式无效：卷名无效")?,
                "tmpfs" => "",
                _ => return Err(Error::message("容器详情格式无效：未知挂载类型")),
            };
            Ok(Mount {
                host_path: host_path.into(),
                container_path: container_path.into(),
                kind: kind.into(),
            })
        })
        .collect()
}

struct BindingKeys(Vec<(String, Value)>);
impl<'de> Deserialize<'de> for BindingKeys {
    fn deserialize<D: serde::Deserializer<'de>>(input: D) -> std::result::Result<Self, D::Error> {
        struct Ordered;
        impl<'de> Visitor<'de> for Ordered {
            type Value = BindingKeys;
            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("Docker PortBindings")
            }
            fn visit_map<M: MapAccess<'de>>(
                self,
                mut map: M,
            ) -> std::result::Result<Self::Value, M::Error> {
                let mut ordered: Vec<(String, Value)> = Vec::new();
                let mut indices = HashMap::<String, usize>::new();
                while let Some((key, value)) = map.next_entry::<String, Value>()? {
                    match indices.get(&key) {
                        Some(&index) => ordered[index].1 = value,
                        None => {
                            indices.insert(key.clone(), ordered.len());
                            ordered.push((key, value));
                        }
                    }
                }
                Ok(BindingKeys(ordered))
            }
        }
        input.deserialize_map(Ordered)
    }
}

fn ordered_ports(raw: &[u8]) -> Result<Vec<Port>> {
    #[derive(Deserialize)]
    struct Inspect {
        #[serde(rename = "HostConfig")]
        host: Host,
    }
    #[derive(Deserialize)]
    struct Host {
        #[serde(rename = "PortBindings")]
        bindings: BindingKeys,
    }
    let repaired = elysian_go_compat::repair_json(raw);
    let Inspect {
        host: Host {
            bindings: BindingKeys(bindings),
        },
    } = serde_json::from_slice(&repaired)
        .map_err(|_| Error::message("容器详情格式无效：端口绑定格式错误"))?;
    let mut groups: Vec<Vec<Port>> = Vec::new();
    let mut indices = HashMap::<(u16, String), usize>::new();
    for (key, value) in bindings {
        let (container_port, protocol) = port_key(&key)?;
        for entry in value.as_array().into_iter().flatten() {
            let host_port = string(&entry["HostPort"]);
            if host_port.is_empty() {
                continue;
            }
            let host_port = decimal::<i64>(host_port)
                .ok_or_else(|| Error::message("容器详情格式无效：宿主端口无效"))?;
            let parsed = Port {
                container_port,
                host_port,
                protocol: protocol.into(),
                host_ip: string(&entry["HostIp"]).into(),
            };
            let group = *indices
                .entry((container_port, protocol.into()))
                .or_insert_with(|| {
                    groups.push(Vec::new());
                    groups.len() - 1
                });
            groups[group].push(parsed);
        }
    }
    let mut ports = Vec::new();
    for mut group in groups {
        if group.iter().any(|port| port.host_ip == "::")
            && let Some(index) = group.iter().position(|port| port.host_ip == "0.0.0.0")
        {
            ports.push(group.remove(index));
        } else {
            ports.extend(group);
        }
    }
    Ok(ports)
}

pub(super) fn port_key(key: &str) -> Result<(u16, &str)> {
    let (port, protocol) = key
        .rsplit_once('/')
        .filter(|(port, _)| !port.is_empty())
        .ok_or_else(|| Error::message("容器详情格式无效：端口绑定键格式错误"))?;
    if !matches!(protocol, "tcp" | "udp") {
        return Err(Error::message("容器详情格式无效：端口协议无效"));
    }
    let port = decimal::<u16>(port)
        .filter(|&port| port != 0)
        .ok_or_else(|| Error::message("容器详情格式无效：容器端口无效"))?;
    Ok((port, protocol))
}
fn decimal<N: std::str::FromStr>(text: &str) -> Option<N> {
    text.bytes()
        .all(|byte| byte.is_ascii_digit())
        .then(|| text.parse().ok())
        .flatten()
}

pub(super) fn image(summary: Value, inspect: Value) -> Result<Image> {
    fields(&inspect, "镜像详情格式无效：详情必须是对象")?;
    let raw_id = inspect["Id"]
        .as_str()
        .or(summary["Id"].as_str())
        .ok_or_else(|| Error::message("镜像详情格式无效：缺少 Id"))?;
    let id = object_id(raw_id);
    let size = inspect["Size"]
        .as_f64()
        .filter(|number| number.is_finite())
        .ok_or_else(|| Error::message("镜像详情格式无效：Size 无效"))?;
    let created = string(&inspect["Created"]);
    let pulled_at = OffsetDateTime::parse(created, &Rfc3339)
        .ok()
        .filter(|date| date.unix_timestamp() >= 315_532_800)
        .map(|_| created.into());
    let digest = inspect["RepoDigests"]
        .get(0)
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| format!("sha256:{}", id.chars().take(12).collect::<String>()));
    let mut tags = Vec::new();
    if let Some(raw) = inspect.get("RepoTags") {
        let entries = raw
            .as_array()
            .ok_or_else(|| Error::message("镜像详情格式无效：RepoTags 必须是数组"))?;
        for item in entries {
            tags.push(required(item, "镜像详情格式无效：RepoTags 项必须是字符串")?.to_owned());
        }
    }
    sort_repo_tags(&mut tags);
    let primary = if tags.is_empty() {
        "<none>".to_owned()
    } else {
        tags.remove(0)
    };
    let (name, tag) = primary
        .rsplit_once(':')
        .filter(|(name, tag)| !name.is_empty() && !tag.is_empty())
        .unwrap_or((&primary, "<none>"));
    Ok(Image {
        id: id.into(),
        name: name.into(),
        tag: tag.into(),
        digest,
        size_mb: (size / 1_000_000.0).round() as i64,
        pulled_at,
        other_tags: tags,
    })
}

pub(super) fn sort_repo_tags<T: AsRef<str> + Ord + Clone>(tags: &mut [T]) {
    tags.sort_by_cached_key(|tag| (tag.as_ref().to_lowercase(), tag.clone()));
}
