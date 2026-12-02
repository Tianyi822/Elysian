use super::host::Host;
use regex::Regex;
use serde::Deserialize;
use std::{collections::HashMap, fs, io, os::unix::fs::FileTypeExt, path::Path, sync::LazyLock};

static DNAT: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\s-j DNAT(?:\s|$)").expect("DNAT pattern"));
static FORWARD: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"\s--comment (?:"ELYSIAN-FWD(?: [^"]*)?"|ELYSIAN-FWD)(?:\s|$)"#)
        .expect("forward ownership pattern")
});
const CONFIG: &str = "/etc/docker/daemon.json";

pub(super) async fn docker_setup(host: &impl Host, socket: &Path, ipv6: bool) -> io::Result<()> {
    for path in ["/etc/ufw/after.rules", "/etc/ufw/after6.rules"] {
        if read_optional(host, path)
            .await?
            .is_some_and(|text| text.contains("# BEGIN UFW AND DOCKER"))
        {
            return Err(io::Error::other(format!(
                "{path} 已由 ufw-docker 管理，需先核对并迁移已有转发授权"
            )));
        }
    }
    daemon_config(host).await?;
    let nat4 = host
        .run("iptables", &["-w", "5", "-t", "nat", "-S"], "")
        .await?;
    check_nat(&nat4)?;
    let nat6 = if ipv6 {
        let rules = host
            .run("ip6tables", &["-w", "5", "-t", "nat", "-S"], "")
            .await?;
        check_nat(&rules)?;
        rules
    } else {
        String::new()
    };
    match fs::metadata(socket) {
        Ok(info) if info.file_type().is_socket() => (),
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(()),
        _ => {
            return Err(io::Error::other(
                "无法确认 Docker Engine 的本机 Unix socket",
            ));
        }
    }
    if host
        .run(
            "systemctl",
            &[
                "show",
                "--property=ActiveState",
                "--value",
                "docker.service",
            ],
            "",
        )
        .await
        .is_ok_and(|state| matches!(state.trim(), "inactive" | "failed"))
    {
        return Ok(());
    }
    let socket = format!(
        "unix://{}",
        socket
            .to_str()
            .ok_or_else(|| io::Error::other("Docker socket 路径无效"))?
    );
    let raw = docker(host, &socket, &["info", "--format", "{{json .}}"]).await?;
    let details: DockerInfo = serde_json::from_str(&raw)?;
    if let Some(details) = details.firewall_backend {
        check_backend(&details.driver)?;
    }
    if let Some(swarm) = details.swarm
        && !matches!(swarm.local_node_state.as_str(), "" | "inactive")
    {
        return Err(io::Error::other(format!(
            "Docker Swarm 状态 {:?} 需单独接入防火墙",
            swarm.local_node_state
        )));
    }
    if details
        .security_options
        .unwrap_or_default()
        .iter()
        .any(|option| option.contains("name=rootless"))
    {
        return Err(io::Error::other("Rootless Docker 需单独接入防火墙"));
    }
    let list = docker(
        host,
        &socket,
        &["network", "ls", "--quiet", "--filter", "driver=bridge"],
    )
    .await?;
    let mut names = list.split_ascii_whitespace().peekable();
    if names.peek().is_some() {
        let args: Vec<_> = ["network", "inspect", "--"]
            .into_iter()
            .chain(names)
            .collect();
        let raw = docker(host, &socket, &args).await?;
        for network in serde_json::from_str::<Vec<Network>>(&raw)? {
            check_options(network.options.as_ref())
                .map_err(|error| io::Error::other(format!("网络 {}：{error}", network.name)))?;
            if !nat4.lines().any(|line| line == "-N DOCKER") {
                return Err(io::Error::other(
                    "Docker bridge 与系统 iptables 的 IPv4 规则链不一致，请核对 iptables 后端",
                ));
            }
            if network.enable_ipv6 && !nat6.lines().any(|line| line == "-N DOCKER") {
                return Err(io::Error::other(
                    "Docker IPv6 bridge 与系统 ip6tables 规则链不一致，请核对 ip6tables 后端",
                ));
            }
        }
    }
    Ok(())
}

async fn docker(host: &impl Host, socket: &str, args: &[&str]) -> io::Result<String> {
    let args: Vec<_> = ["--host", socket]
        .into_iter()
        .chain(args.iter().copied())
        .collect();
    host.run("docker", &args, "").await
}

#[derive(Default, Deserialize)]
#[serde(default, rename_all = "PascalCase")]
struct DockerInfo {
    firewall_backend: Option<Backend>,
    swarm: Option<Swarm>,
    security_options: Option<Vec<String>>,
}

#[derive(Default, Deserialize)]
#[serde(default, rename_all = "PascalCase")]
struct Backend {
    driver: String,
}

#[derive(Default, Deserialize)]
#[serde(default, rename_all = "PascalCase")]
struct Swarm {
    local_node_state: String,
}

#[derive(Default, Deserialize)]
#[serde(default, rename_all = "PascalCase")]
struct Network {
    name: String,
    #[serde(rename = "EnableIPv6")]
    enable_ipv6: bool,
    options: Option<HashMap<String, String>>,
}

#[derive(Default, Deserialize)]
#[serde(default, rename_all = "kebab-case")]
struct Daemon {
    firewall_backend: String,
    iptables: Option<bool>,
    ip6tables: Option<bool>,
    allow_direct_routing: bool,
    default_network_opts: Option<HashMap<String, HashMap<String, String>>>,
}

async fn daemon_config(host: &impl Host) -> io::Result<()> {
    let mut path = CONFIG.to_owned();
    if let Ok(pid) = host
        .run(
            "systemctl",
            &["show", "--property=MainPID", "--value", "docker.service"],
            "",
        )
        .await
        && let Ok(pid) = pid.trim().parse::<u32>()
        && pid > 0
    {
        let cmdline = host.read(&format!("/proc/{pid}/cmdline")).await?;
        path = daemon_args(&cmdline)?.unwrap_or(path);
    }
    let raw = if path == CONFIG {
        let Some(raw) = read_optional(host, &path).await? else {
            return Ok(());
        };
        raw
    } else {
        host.read(&path).await?
    };
    let row: Daemon = serde_json::from_str(&raw)
        .map_err(|error| io::Error::other(format!("读取 Docker 防火墙配置 {path}：{error}")))?;
    check_backend(&row.firewall_backend)?;
    if row.iptables == Some(false) || row.ip6tables == Some(false) {
        return Err(io::Error::other("Docker 配置关闭了 iptables 或 ip6tables"));
    }
    if row.allow_direct_routing {
        return Err(io::Error::other("Docker 已启用直接路由"));
    }
    check_options(
        row.default_network_opts
            .as_ref()
            .and_then(|opts| opts.get("bridge")),
    )
}

fn daemon_args(raw: &str) -> io::Result<Option<String>> {
    let args: Vec<_> = raw.split('\0').collect();
    let mut path = None;
    for (index, argument) in args.iter().enumerate() {
        let (name, value) = argument.split_once('=').unwrap_or_else(|| {
            (
                *argument,
                args.get(index + 1)
                    .copied()
                    .filter(|value| !value.starts_with('-'))
                    .unwrap_or_default(),
            )
        });
        match name {
            "--config-file" if value.is_empty() => {
                return Err(io::Error::other("Docker 配置文件路径为空"));
            }
            "--config-file" => path = Some(value.to_owned()),
            "--firewall-backend" if value != "iptables" => {
                return Err(io::Error::other(format!(
                    "Docker 防火墙后端 {value:?} 需单独接入 UFW"
                )));
            }
            "--allow-direct-routing" if value != "false" => {
                return Err(io::Error::other("Docker 已启用直接路由"));
            }
            "--iptables" | "--ip6tables" if value == "false" => {
                return Err(io::Error::other(format!("Docker 已设置 {name}=false")));
            }
            _ => (),
        }
    }
    Ok(path)
}

fn check_backend(value: &str) -> io::Result<()> {
    if !matches!(value, "" | "iptables") {
        return Err(io::Error::other(format!(
            "Docker 防火墙后端 {value:?} 需单独接入 UFW"
        )));
    }
    Ok(())
}

fn check_options(options: Option<&HashMap<String, String>>) -> io::Result<()> {
    let Some(options) = options else {
        return Ok(());
    };
    for key in [
        "com.docker.network.bridge.gateway_mode_ipv4",
        "com.docker.network.bridge.gateway_mode_ipv6",
    ] {
        if let Some(mode) = options.get(key)
            && !matches!(mode.as_str(), "" | "nat" | "isolated")
        {
            return Err(io::Error::other(format!(
                "Docker bridge 网关模式 {mode:?} 需单独接入防火墙"
            )));
        }
    }
    if options
        .get("com.docker.network.bridge.trusted_host_interfaces")
        .is_some_and(|value| !value.is_empty())
    {
        return Err(io::Error::other("Docker bridge 已配置直接路由接口"));
    }
    Ok(())
}

fn check_nat(raw: &str) -> io::Result<()> {
    for line in raw.lines() {
        if line == "-N DOCKER-INGRESS" {
            return Err(io::Error::other(
                "发现 Docker Swarm ingress，宿主发布端口接管不支持该路径",
            ));
        }
        if DNAT.is_match(line)
            && !line.starts_with("-A DOCKER ")
            && !(line.starts_with("-A PREROUTING ") && FORWARD.is_match(line))
        {
            return Err(io::Error::other(
                "发现非 Docker、非 Elysian 的 DNAT 规则，无法安全接管，请核对宿主 NAT 配置",
            ));
        }
    }
    Ok(())
}

async fn read_optional(host: &impl Host, path: &str) -> io::Result<Option<String>> {
    match host.read(path).await {
        Ok(value) => Ok(Some(value)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_foreign_dnat_swarm_and_direct_routing() {
        assert!(check_nat("-N DOCKER\n-A DOCKER -p tcp -j DNAT\n-A PREROUTING -m comment --comment \"ELYSIAN-FWD note\" -j DNAT").is_ok());
        assert!(check_nat("-A PREROUTING -j DNAT").is_err());
        assert!(check_nat("-N DOCKER-INGRESS").is_err());
        assert!(daemon_args("dockerd\0--allow-direct-routing\0").is_err());
        assert!(daemon_args("dockerd\0--iptables\0false\0").is_err());
        assert!(daemon_args("dockerd\0--firewall-backend=nftables\0").is_err());
        assert_eq!(
            daemon_args("dockerd\0--firewall-backend=iptables\0--config-file=/etc/other.json\0")
                .unwrap()
                .as_deref(),
            Some("/etc/other.json")
        );
        let routed = HashMap::from([(
            "com.docker.network.bridge.gateway_mode_ipv6".into(),
            "routed".into(),
        )]);
        assert!(check_options(Some(&routed)).is_err());
    }
}
