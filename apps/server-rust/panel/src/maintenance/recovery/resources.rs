use crate::{system_command, task_records::hex_id, unix_http};
use axum::http::{Method, StatusCode};
use elysian_go_compat::{compact_json_for_go, json::raw_members};
use regex::Regex;
use serde::Deserialize;
use serde_json::value::RawValue;
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    fs, io,
    os::unix::fs::{MetadataExt, OpenOptionsExt},
    path::Path,
    sync::LazyLock,
    time::Duration,
};
use tokio::net::UnixStream;

const SERVICE_ZERO: [&str; 10] = [
    "InactiveEnterTimestampMonotonic",
    "InactiveExitTimestampMonotonic",
    "ActiveEnterTimestampMonotonic",
    "ActiveExitTimestampMonotonic",
    "ExecMainStartTimestampMonotonic",
    "ExecMainExitTimestampMonotonic",
    "MainPID",
    "ControlPID",
    "ExecMainPID",
    "NRestarts",
];
const RELATIONS: [&str; 10] = [
    "RequiredBy",
    "RequisiteOf",
    "BoundBy",
    "ConsistsOf",
    "PropagatesStopTo",
    "StopPropagatedFrom",
    "TriggeredBy",
    "Triggers",
    "UpheldBy",
    "BusName",
];
const PROTECTED: [&str; 25] = [
    "systemd",
    "dbus",
    "docker",
    "containerd",
    "ssh",
    "sshd",
    "network",
    "networkmanager",
    "networking",
    "netplan",
    "connman",
    "wpa_supplicant",
    "iwd",
    "udev",
    "user@",
    "elysian",
    "getty",
    "serial-getty",
    "polkit",
    "cron",
    "crond",
    "atd",
    "supervisor",
    "snapd",
    "init",
];
static COMMAND: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"\{ path=(.*?) ; argv\[\]=(.*?) ; ignore_errors=(yes|no) ;").unwrap()
});
static UNIT: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[A-Za-z0-9_.@:-]+\.service$").unwrap());
static BOOT: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^[a-f0-9]{8}-[a-f0-9]{4}-[a-f0-9]{4}-[a-f0-9]{4}-[a-f0-9]{12}$").unwrap()
});

#[derive(Deserialize)]
pub(in crate::maintenance) struct Stop {
    pub target: Target,
    pub restored: bool,
    stopped: bool,
    generation: String,
}

#[derive(Deserialize)]
pub(in crate::maintenance) struct Target {
    id: String,
    kind: String,
    pub name: String,
    identity: String,
}

struct State {
    running: bool,
    identity: String,
    generation: String,
}

enum Resource<'a> {
    Service(&'a str),
    Container(&'a str),
}

pub(super) async fn restore(socket: &Path, stop: &Stop) -> io::Result<()> {
    let invalid = || io::Error::other("业务资源账本身份无效");
    let (kind, id) = stop.target.id.split_once(':').ok_or_else(invalid)?;
    if kind != stop.target.kind || !hex_id(&stop.target.identity) {
        return Err(invalid());
    }
    let resource = match kind {
        "service" if UNIT.is_match(id) && !id.starts_with('-') => Resource::Service(id),
        "container" if hex_id(id) => Resource::Container(id),
        _ => return Err(invalid()),
    };
    let observed = resource.inspect(socket, &stop.target.identity).await?;
    if observed.running {
        return Ok(());
    }
    if !stop.stopped || !provable_stop(&resource, &stop.generation, &observed.generation) {
        return Err(io::Error::other(
            "停止回执或停止代次无法确认，已保留账本等待核实",
        ));
    }
    let before = resource.inspect(socket, &stop.target.identity).await?;
    if !before.running {
        if !provable_stop(&resource, &stop.generation, &before.generation) {
            return Err(io::Error::other("业务资源代次已改变，未派发启动"));
        }
        match resource {
            Resource::Service(unit) => {
                systemctl(&["start", "--", unit]).await?;
            }
            Resource::Container(id) => {
                engine(
                    socket,
                    Method::POST,
                    &format!("/v1.41/containers/{id}/start"),
                )
                .await?;
            }
        }
    }
    if !resource
        .inspect(socket, &stop.target.identity)
        .await?
        .running
    {
        return Err(io::Error::other("恢复后运行状态未确认"));
    }
    Ok(())
}

fn provable_stop(resource: &Resource<'_>, stopped: &str, current: &str) -> bool {
    if stopped.is_empty() || stopped != current {
        return false;
    }
    match resource {
        Resource::Container(_) => true,
        Resource::Service(_) => stopped
            .split_once(":inactive:")
            .is_some_and(|(boot, stamp)| {
                BOOT.is_match(boot) && stamp.parse::<u64>().is_ok_and(|stamp| stamp > 0)
            }),
    }
}

impl Resource<'_> {
    async fn inspect(&self, socket: &Path, identity: &str) -> io::Result<State> {
        let state = match *self {
            Self::Service(unit) => service(unit).await?,
            Self::Container(id) => {
                let body =
                    engine(socket, Method::GET, &format!("/v1.41/containers/{id}/json")).await?;
                container(id, &body)?
            }
        };
        if state.identity != identity {
            return Err(io::Error::other("业务资源身份已变化，未接管替代对象"));
        }
        Ok(state)
    }
}

async fn systemctl(args: &[&str]) -> io::Result<String> {
    system_command::run(
        "systemctl",
        args,
        "",
        "/var/lib/elysian",
        Duration::from_secs(30),
        8 << 20,
    )
    .await
}

async fn engine(socket: &Path, method: Method, path: &str) -> io::Result<axum::body::Bytes> {
    let (status, bytes) = tokio::time::timeout(Duration::from_secs(35), async {
        let stream =
            tokio::time::timeout(Duration::from_secs(3), UnixStream::connect(socket)).await??;
        unix_http::request(stream, method, path, 8 << 20)
            .await
            .map_err(|error| io::Error::other(format!("Docker 资源核对失败：{error:?}")))
    })
    .await??;
    if !matches!(
        status,
        StatusCode::OK | StatusCode::NO_CONTENT | StatusCode::NOT_MODIFIED
    ) {
        return Err(io::Error::other(format!(
            "Docker 资源核对失败：HTTP {status}"
        )));
    }
    Ok(bytes)
}

fn container(id: &str, data: &[u8]) -> io::Result<State> {
    #[derive(Deserialize)]
    #[serde(rename_all = "PascalCase")]
    struct Config {
        labels: Option<BTreeMap<String, String>>,
    }
    #[derive(Deserialize)]
    #[serde(rename_all = "PascalCase")]
    struct Status {
        running: bool,
        paused: bool,
        restarting: bool,
        started_at: String,
    }

    let values: BTreeMap<_, _> = raw_members(data)
        .map_err(io::Error::other)?
        .into_iter()
        .collect();
    let encoded = |key| values.get(key).map(|raw| raw.get());
    let missing = || io::Error::other("容器身份或状态不完整");
    let field = |key| -> io::Result<String> {
        Ok(serde_json::from_str(encoded(key).ok_or_else(missing)?)?)
    };
    let actual = field("Id")?;
    let created = field("Created")?;
    let image = field("Image")?;
    let config: Config = serde_json::from_str(encoded("Config").ok_or_else(missing)?)?;
    let status: Status = serde_json::from_str(encoded("State").ok_or_else(missing)?)?;
    if id != actual || created.is_empty() || image.is_empty() || status.started_at.is_empty() {
        return Err(missing());
    }
    if status.paused
        || status.restarting
        || config.labels.iter().flatten().any(|(key, value)| {
            key.starts_with("elysian.agent.execution")
                || key == "elysian.panel" && !value.is_empty()
        })
    {
        return Err(io::Error::other("容器状态或归属不允许维护启动"));
    }
    let as_raw = |key| -> Option<&RawValue> { values.get(key).map(Box::as_ref) };
    let identity = fingerprint(&(
        actual,
        created,
        image,
        as_raw("Config"),
        as_raw("HostConfig"),
        as_raw("Mounts"),
    ))?;
    Ok(State {
        running: status.running,
        identity,
        generation: status.started_at,
    })
}

fn fingerprint(value: &impl serde::Serialize) -> io::Result<String> {
    let encoded = serde_json::to_string(value)?;
    Ok(format!(
        "{:x}",
        Sha256::digest(compact_json_for_go(&encoded).as_bytes())
    ))
}

fn properties(text: &str) -> io::Result<BTreeMap<&str, &str>> {
    let mut parsed = BTreeMap::new();
    for line in text.trim().lines() {
        let Some((key, value)) = line.split_once('=') else {
            return Err(io::Error::other("服务状态格式无法核实"));
        };
        if key.is_empty() || parsed.insert(key, value).is_some() {
            return Err(io::Error::other("服务状态字段无效或重复"));
        }
    }
    Ok(parsed)
}

async fn service(unit: &str) -> io::Result<State> {
    let keys = [
        "Id",
        "LoadState",
        "ActiveState",
        "SubState",
        "InvocationID",
        "FragmentPath",
        "DropInPaths",
        "MemoryCurrent",
        "ExecStart",
        "ExecStop",
        "ExecStopPost",
        "KillMode",
        "TimeoutStopUSec",
        "RefuseManualStop",
        "Result",
    ];
    let requested = [keys.as_slice(), &RELATIONS, &SERVICE_ZERO].concat();
    let text = systemctl(&[
        "show",
        &format!("--property={}", requested.join(",")),
        "--",
        unit,
    ])
    .await?;
    let p = properties(&text)?;
    if requested.iter().any(|key| !p.contains_key(key))
        || p["Id"] != unit
        || p["LoadState"] != "loaded"
        || p["FragmentPath"].is_empty()
        || p["ExecStart"].is_empty()
    {
        return Err(io::Error::other("服务定义或装载状态未知"));
    }
    let name = unit.trim_end_matches(".service").to_ascii_lowercase();
    let start = p["ExecStart"].to_ascii_lowercase();
    let binaries = [
        "/sshd",
        "/dockerd",
        "/containerd",
        "/systemd",
        "/dbus-daemon",
        "/networkmanager",
    ];
    if PROTECTED.iter().any(|key| name.starts_with(key))
        || binaries.iter().any(|binary| start.contains(binary))
        || RELATIONS.iter().any(|key| !p[key].is_empty())
        || p["RefuseManualStop"] != "no"
    {
        return Err(io::Error::other("服务定义不允许由维护进程启动"));
    }
    let mut definitions = vec![definition(p["FragmentPath"])?];
    for path in p["DropInPaths"].split_whitespace() {
        definitions.extend([path.to_owned(), definition(path)?]);
    }
    let commands = [p["ExecStart"], p["ExecStop"], p["ExecStopPost"]]
        .map(static_commands)
        .into_iter()
        .collect::<io::Result<Vec<_>>>()?;
    let identity = fingerprint(&(
        unit,
        p["FragmentPath"],
        commands,
        p["KillMode"],
        p["TimeoutStopUSec"],
        definitions,
    ))?;
    let boot = fs::read_to_string("/proc/sys/kernel/random/boot_id")?;
    let (running, generation) = service_generation(&p, boot.trim())?;
    Ok(State {
        running,
        generation,
        identity,
    })
}

fn definition(path: &str) -> io::Result<String> {
    use std::io::Read;
    let invalid = || io::Error::other("服务定义路径、归属或权限无法核实");
    if !Path::new(path).is_absolute() || path.contains('\\') {
        return Err(invalid());
    }
    let flags = nix::fcntl::OFlag::O_NOFOLLOW | nix::fcntl::OFlag::O_NONBLOCK;
    let file = fs::OpenOptions::new()
        .read(true)
        .custom_flags(flags.bits())
        .open(path)?;
    let info = file.metadata()?;
    if !info.is_file() || info.uid() != 0 || info.mode() & 0o022 != 0 || info.len() > 1 << 20 {
        return Err(invalid());
    }
    let mut content = Vec::new();
    file.take((1 << 20) + 1).read_to_end(&mut content)?;
    if content.len() > 1 << 20 {
        return Err(invalid());
    }
    Ok(String::from_utf8_lossy(&content).into_owned())
}

fn static_commands(raw: &str) -> io::Result<Option<Vec<&str>>> {
    if raw.is_empty() {
        return Ok(None);
    }
    let fields: Vec<_> = COMMAND
        .captures_iter(raw)
        .flat_map(|entry| (1..=3).map(move |index| entry.get(index).unwrap().as_str()))
        .collect();
    if fields.is_empty() || fields.len() / 3 != raw.matches("{ path=").count() {
        return Err(io::Error::other("服务命令定义格式未知"));
    }
    Ok(Some(fields))
}

fn service_generation(p: &BTreeMap<&str, &str>, boot: &str) -> io::Result<(bool, String)> {
    let invalid = || io::Error::other("宿主服务运行状态或停止代次未知");
    if !BOOT.is_match(boot) {
        return Err(invalid());
    }
    match (p["ActiveState"], p["SubState"]) {
        ("active", "running") if super::valid_id(p["InvocationID"]) => {
            Ok((true, format!("{boot}:active:{}", p["InvocationID"])))
        }
        ("inactive" | "failed", _) => {
            let stamp = p["InactiveEnterTimestampMonotonic"]
                .parse::<u64>()
                .map_err(|_| invalid())?;
            if stamp > 0 {
                return Ok((false, format!("{boot}:inactive:{stamp}")));
            }
            if p["ActiveState"] != "inactive"
                || p["SubState"] != "dead"
                || p["Result"] != "success"
                || !matches!(p["InvocationID"], "" | "00000000000000000000000000000000")
                || SERVICE_ZERO
                    .iter()
                    .any(|key| p[key].parse::<u64>() != Ok(0))
            {
                return Err(invalid());
            }
            Ok((false, format!("{boot}:inactive:unknown")))
        }
        _ => Err(invalid()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn inactive_generation_authorizes_only_the_observed_stop_in_the_same_boot() {
        let boot = "01234567-1234-4321-9876-543210fedcba";
        let mut p: BTreeMap<_, _> = SERVICE_ZERO.iter().map(|&key| (key, "0")).collect();
        p.extend([
            ("ActiveState", "inactive"),
            ("SubState", "dead"),
            ("Result", "success"),
            ("InvocationID", ""),
        ]);
        let service = Resource::Service("fixture.service");
        let (_, unknown) = service_generation(&p, boot).unwrap();
        assert!(!provable_stop(&service, &unknown, &unknown));
        p.insert("InactiveEnterTimestampMonotonic", "12345");
        let (_, known) = service_generation(&p, boot).unwrap();
        assert!(provable_stop(&service, &known, &known));
        let (_, rebooted) = service_generation(&p, "abcdefab-abcd-4321-9876-543210fedcba").unwrap();
        assert!(!provable_stop(&service, &known, &rebooted));
    }

    #[test]
    fn container_digest_preserves_go_raw_field_order_and_escaping() {
        let id = "d".repeat(64);
        let input = format!(
            r#"{{"Id":"{id}","Created":"created","Image":"image","Config":{{"Z":"<>&","Labels":{{}}}},"HostConfig":{{"Z":1, "A":2}},"Mounts":[],"State":{{"Running":false,"Paused":false,"Restarting":false,"StartedAt":"previous"}}}}"#
        );
        let expected = format!(
            r#"["{id}","created","image",{{"Z":"\u003c\u003e\u0026","Labels":{{}}}},{{"Z":1,"A":2}},[]]"#
        );
        let stopped = container(&id, input.as_bytes()).unwrap();
        assert_eq!(
            stopped.identity,
            format!("{:x}", Sha256::digest(expected.as_bytes()))
        );
        assert_eq!(stopped.generation, "previous");
        assert!(!stopped.running);
        let modified = input.replace("\"Labels\":{}", "\"Labels\":{\"elysian.panel\":\"yes\"}");
        assert!(container(&id, modified.as_bytes()).is_err());
    }
}
