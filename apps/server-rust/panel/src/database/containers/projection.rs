use super::registry::{Record, managed};
use serde::Serialize;
use serde_json::Value;
use std::sync::LazyLock;
use time::{
    OffsetDateTime, UtcOffset, format_description::well_known::Rfc3339, macros::format_description,
};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Engine {
    MySql,
    MariaDb,
    Redis,
}

impl Engine {
    pub(super) fn image_name(self) -> &'static str {
        match self {
            Self::MySql => "mysql",
            Self::MariaDb => "mariadb",
            Self::Redis => "redis",
        }
    }

    pub(super) fn label(self) -> &'static str {
        match self {
            Self::MySql => "MySQL",
            Self::MariaDb => "MariaDB",
            Self::Redis => "Redis",
        }
    }

    pub(super) fn default_admin(self) -> &'static str {
        match self {
            Self::MySql | Self::MariaDb => "root",
            Self::Redis => "default",
        }
    }

    pub(super) fn from_label(label: &str) -> Option<Self> {
        match label {
            "MySQL" => Some(Self::MySql),
            "MariaDB" => Some(Self::MariaDb),
            "Redis" => Some(Self::Redis),
            _ => None,
        }
    }

    pub(super) fn repository(name: &str) -> Option<Self> {
        let name = name
            .strip_prefix("docker.io/library/")
            .or_else(|| name.strip_prefix("library/"))
            .unwrap_or(name);
        match name {
            "mysql" => Some(Self::MySql),
            "mariadb" => Some(Self::MariaDb),
            "redis" => Some(Self::Redis),
            _ => None,
        }
    }

    pub(super) fn from_inspect(info: &Value, repository: &str) -> Option<Self> {
        Self::from_label(text(&info["Config"]["Labels"]["elysian.database.engine"]))
            .or_else(|| Self::repository(repository))
    }

    pub(super) fn port(self) -> u16 {
        match self {
            Self::MySql | Self::MariaDb => 3306,
            Self::Redis => 6379,
        }
    }
}

pub(super) fn split_image_ref(reference: &str) -> (&str, &str) {
    if let Some((name, _)) = reference.split_once('@') {
        return (name, "");
    }
    reference
        .rsplit_once(':')
        .filter(|(name, tag)| !name.is_empty() && !tag.contains('/'))
        .unwrap_or((reference, ""))
}

pub(super) fn valid_version(tag: &str) -> bool {
    static VERSION: LazyLock<regex::Regex> = LazyLock::new(|| {
        regex::Regex::new(r"^[0-9]+(?:\.[0-9]+){0,2}(?:[-.][A-Za-z0-9]+)*$").unwrap()
    });
    VERSION.is_match(tag) && !tag.to_ascii_lowercase().contains("latest")
}

pub(super) fn has_tag(tags: &[String], engine: &str, version: &str) -> bool {
    tags.iter().any(|reference| {
        let (repository, tag) = split_image_ref(reference);
        tag == version && Engine::repository(repository).is_some_and(|repo| repo.label() == engine)
    })
}

fn text(value: &Value) -> &str {
    value.as_str().unwrap_or_default()
}

pub(super) fn image_ref(info: &Value) -> &str {
    text(&info["Config"]["Image"])
}

pub(super) fn name(info: &Value) -> &str {
    let value = text(&info["Name"]);
    value.strip_prefix('/').unwrap_or(value)
}

pub(super) fn running(info: &Value) -> bool {
    info["State"]["Running"] == true
}

pub(super) fn mounted(info: &Value, volume: &str) -> bool {
    info["Mounts"].as_array().is_some_and(|mounts| {
        mounts
            .iter()
            .any(|mount| mount["Type"] == "volume" && mount["Name"] == volume)
    })
}

pub(super) fn now() -> String {
    timestamp(OffsetDateTime::now_utc())
}

pub(super) fn created_at(info: &Value) -> String {
    OffsetDateTime::parse(text(&info["Created"]), &Rfc3339).map_or_else(|_| now(), timestamp)
}

fn timestamp(instant: OffsetDateTime) -> String {
    instant
        .to_offset(UtcOffset::UTC)
        .format(format_description!(
            "[year]-[month]-[day]T[hour]:[minute]:[second].[subsecond digits:3]Z"
        ))
        .expect("representable database timestamp")
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct Port {
    #[serde(skip_serializing_if = "String::is_empty")]
    pub(super) host_ip: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) host_port: Option<i64>,
    container_port: i64,
    protocol: String,
}

impl Port {
    pub(super) fn is_public_tcp(&self, container: u16, host: u16) -> bool {
        self.container_port == i64::from(container)
            && self.host_port == Some(i64::from(host))
            && self.protocol == "tcp"
            && matches!(self.host_ip.as_str(), "0.0.0.0" | "::")
    }
}

pub(super) fn ports(info: &Value) -> Vec<Port> {
    let Some(bindings) = info["NetworkSettings"]["Ports"].as_object() else {
        return Vec::new();
    };
    let mut ports: Vec<_> = bindings
        .iter()
        .filter_map(|(key, binding)| {
            let (port, protocol) = key.rsplit_once('/')?;
            if !matches!(protocol, "tcp" | "udp") {
                return None;
            }
            let first = &binding[0];
            Some(Port {
                host_ip: text(&first["HostIp"]).into(),
                host_port: first["HostPort"]
                    .as_i64()
                    .or_else(|| text(&first["HostPort"]).parse().ok())
                    .filter(|port| *port > 0),
                container_port: port.parse().ok()?,
                protocol: protocol.into(),
            })
        })
        .collect();
    ports.sort_by(|a, b| {
        a.container_port
            .cmp(&b.container_port)
            .then(a.protocol.cmp(&b.protocol))
    });
    ports
}

#[derive(Serialize)]
pub(super) struct Address {
    host: String,
    port: i64,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Memory {
    used_gb: f64,
    total_gb: f64,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct LogicalView {
    id: String,
    kind: String,
    name: String,
    users: Vec<String>,
    #[serde(skip_serializing_if = "String::is_empty")]
    key_prefix: String,
    state: String,
    created_at: String,
}

#[derive(Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Instance {
    id: String,
    engine: String,
    name: String,
    version: String,
    status: &'static str,
    image: String,
    container_id: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    source: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    version_tag: String,
    ports: Vec<Port>,
    networks: Vec<String>,
    #[serde(skip_serializing_if = "String::is_empty")]
    volume_name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    address: Option<Address>,
    #[serde(skip_serializing_if = "String::is_empty")]
    credential_username: String,
    credentials_verified: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    memory: Option<Memory>,
    needs_attention: bool,
    updated_at: String,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    databases: Vec<LogicalView>,
    #[serde(skip_serializing_if = "String::is_empty")]
    resource_tier: String,
}

impl Instance {
    pub(super) fn agent_view(&self) -> InstanceView<'_> {
        let ownership = match self.source.as_str() {
            "managed" => "managed",
            "adopted" => "adopted",
            _ => "unmanaged",
        };
        let running = self.status == "running";
        let reusable = running
            && !self.needs_attention
            && ownership != "unmanaged"
            && self.credentials_verified;
        let engine = Engine::from_label(&self.engine);
        let repository = split_image_ref(&self.image).0;
        let official = engine.is_some()
            && (Engine::repository(repository) == engine
                || (!self.version.is_empty()
                    && crate::task_records::hex_id(super::image_id(
                        &self.image.to_ascii_lowercase(),
                    ))));
        let reason = if reusable {
            ""
        } else if !running {
            "实例未运行"
        } else if self.needs_attention {
            "实例待核对：管理员凭据尚未核对，请先在数据库页重新核对"
        } else if ownership == "unmanaged" {
            "面板未持有该实例的管理员凭据，须先在数据库页接管"
        } else {
            ""
        };
        InstanceView {
            id: &self.id,
            name: &self.name,
            engine: &self.engine,
            version: &self.version,
            status: self.status,
            ownership,
            resource_tier: &self.resource_tier,
            address: self.address.as_ref(),
            official,
            reusable,
            adoptable: running && ownership == "unmanaged" && official && !self.version.is_empty(),
            reason,
            databases: &self.databases,
        }
    }

    pub(super) fn project(
        info: &Value,
        rows: &[&Record],
        tagged: &str,
        updated_at: String,
    ) -> Option<Self> {
        let id = text(&info["Id"]);
        let reference = image_ref(info);
        let (repository, tag) = split_image_ref(if tagged.is_empty() { reference } else { tagged });
        let engine = Engine::from_inspect(info, repository)
            .or_else(|| Engine::from_label(&rows.first()?.engine))?;
        let labels = &info["Config"]["Labels"];
        let version = rows
            .iter()
            .map(|row| row.version_tag.as_str())
            .find(|version| valid_version(version))
            .or_else(|| {
                labels["elysian.database.version"]
                    .as_str()
                    .filter(|version| valid_version(version))
            })
            .or_else(|| {
                (Engine::repository(repository).is_some_and(|repo| repo.label() == engine.label())
                    && valid_version(tag))
                .then_some(tag)
            })
            .unwrap_or_default();
        let mut networks: Vec<_> = info["NetworkSettings"]["Networks"]
            .as_object()
            .into_iter()
            .flat_map(|networks| networks.keys().cloned())
            .collect();
        networks.sort();
        let mut instance = Self {
            id: id.into(),
            engine: engine.label().into(),
            name: name(info).into(),
            version: version.into(),
            status: if running(info) { "running" } else { "stopped" },
            image: reference.into(),
            container_id: id.into(),
            version_tag: version.into(),
            ports: ports(info),
            networks,
            updated_at,
            ..Self::default()
        };
        for row in rows {
            if instance.volume_name.is_empty() && !row.volume_name.is_empty() {
                instance.volume_name.clone_from(&row.volume_name);
            }
            if row.source == "managed" || instance.source.is_empty() {
                instance.source.clone_from(&row.source);
            }
            if !row.admin.password.is_empty() && instance.credential_username.is_empty() {
                instance.credential_username.clone_from(&row.admin.username);
                instance.credentials_verified = true;
            }
            instance.needs_attention |= row.state != "active";
            if row.created_at > instance.updated_at {
                instance.updated_at.clone_from(&row.created_at);
            }
            if instance.resource_tier.is_empty() {
                instance.resource_tier.clone_from(&row.resource_tier);
            }
            instance.databases.extend(row.logical.iter().map(|logical| {
                LogicalView {
                    id: logical.id.clone(),
                    kind: logical.kind.clone(),
                    name: logical.name.clone(),
                    users: logical
                        .users
                        .iter()
                        .map(|user| user.username.clone())
                        .collect(),
                    key_prefix: logical.key_prefix.clone(),
                    state: logical.state.clone(),
                    created_at: logical.created_at.clone(),
                }
            }));
        }
        if instance.volume_name.is_empty() {
            instance.volume_name = text(&labels["elysian.database.volume"]).into();
        }
        instance.address = instance.ports.iter().find_map(|port| {
            if port.container_port == i64::from(engine.port()) && port.protocol == "tcp" {
                return Some(Address {
                    host: if port.host_ip.is_empty() {
                        "0.0.0.0".into()
                    } else {
                        port.host_ip.clone()
                    },
                    port: port.host_port?,
                });
            }
            None
        });
        Some(instance)
    }

    pub(super) fn missing(rows: &[&Record]) -> Self {
        let row = managed(rows).unwrap_or(rows[0]);
        let name = if row.container_name.is_empty() {
            row.container_id.chars().take(12).collect()
        } else {
            row.container_name.clone()
        };
        Self {
            id: row.container_id.clone(),
            engine: row.engine.clone(),
            name,
            version: row.version_tag.clone(),
            status: "missing",
            container_id: row.container_id.clone(),
            source: row.source.clone(),
            version_tag: row.version_tag.clone(),
            volume_name: row.volume_name.clone(),
            needs_attention: true,
            updated_at: row.created_at.clone(),
            ..Self::default()
        }
    }

    pub(super) fn id(&self) -> &str {
        &self.id
    }

    pub(super) fn set_memory(&mut self, memory: Option<(f64, f64)>) {
        self.memory = memory.map(|(used_gb, total_gb)| Memory { used_gb, total_gb });
    }
}

#[derive(Clone, Copy, Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct InstanceView<'a> {
    pub(super) id: &'a str,
    pub(super) name: &'a str,
    pub(super) engine: &'a str,
    pub(super) version: &'a str,
    status: &'static str,
    pub(super) ownership: &'static str,
    #[serde(skip_serializing_if = "str::is_empty")]
    resource_tier: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    address: Option<&'a Address>,
    official: bool,
    pub(super) reusable: bool,
    pub(super) adoptable: bool,
    #[serde(skip_serializing_if = "str::is_empty")]
    pub(super) reason: &'static str,
    databases: &'a [LogicalView],
}
