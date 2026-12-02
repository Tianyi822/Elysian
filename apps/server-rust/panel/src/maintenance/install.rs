use super::Maintenance;
use crate::{docker, firewall::panel_ports, gateway, http::Ports, system_command};
use serde::{Deserialize, de::DeserializeOwned};
use std::{
    fs::{self, DirEntry},
    io,
    os::unix::fs::PermissionsExt,
    path::Path,
    time::Duration,
};

const SERVICE: &str = "elysian";
const BUDGET: Duration = Duration::from_secs(30);
const MAX_OUTPUT: u64 = 8 * 1024 * 1024;

pub(crate) async fn check(
    root: &Path,
    socket: &Path,
    ports: Ports,
    before_dependencies: bool,
) -> io::Result<()> {
    Maintenance::new(root).check_quiescent()?;
    check_host(root, socket, None, ports, before_dependencies).await
}

pub(super) async fn check_host(
    root: &Path,
    socket: &Path,
    current: Option<Ports>,
    ports: Ports,
    before_dependencies: bool,
) -> io::Result<()> {
    check_reservations(root, ports)?;

    let candidates = system_command::PATH
        .split(':')
        .map(|dir| Path::new(dir).join("sshd"));
    if let Some(sshd) = candidates.into_iter().find(|file| {
        file.metadata()
            .is_ok_and(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0)
    }) {
        tokio::fs::create_dir_all("/run/sshd").await?;
        let config = command(&sshd, &["-T"])
            .await
            .map_err(|error| io::Error::other(format!("无法核对 SSH 配置：{error}")))?;
        check_ssh(&config, ports)?;
    }

    let pid = command(
        "systemctl",
        &["show", "--property=MainPID", "--value", SERVICE],
    )
    .await;
    let pid = match (current, pid) {
        (_, Ok(value)) => {
            Some(value.trim().parse::<u32>().map_err(io::Error::other)?).filter(|pid| *pid != 0)
        }
        (None, Err(_)) => None,
        (_, Err(error)) => return Err(error),
    };
    let listeners = command("ss", &["-H", "-ltnp"]).await?;
    let existing = current.unwrap_or(ports);
    let owner =
        |port| pid.filter(|_| port == existing.frontend_port || port == existing.backend_port);
    check_listener_owners(&listeners, ports, owner)?;
    for port in [ports.frontend_port, ports.backend_port] {
        if owner(port).is_none() {
            gateway::bind_public(port)
                .await
                .map_err(|error| io::Error::other(format!("端口 {port} 无法绑定：{error}")))?;
        }
    }
    if !before_dependencies {
        docker::check_install_ports(socket, ports).await?;
    }
    panel_ports::check(ports).await
}

async fn command(bin: impl AsRef<Path>, args: &[&str]) -> io::Result<String> {
    system_command::run(bin, args, "", "/var/lib/elysian", BUDGET, MAX_OUTPUT).await
}

fn selected_port(ports: Ports, value: &str) -> Option<u16> {
    value
        .parse()
        .ok()
        .filter(|port| *port == ports.frontend_port || *port == ports.backend_port)
}

fn check_ssh(config: &str, ports: Ports) -> io::Result<()> {
    for line in config.lines() {
        let mut fields = line.split_whitespace();
        if fields.next() == Some("port")
            && let Some(port) = fields.next().and_then(|value| selected_port(ports, value))
            && fields.next().is_none()
        {
            return Err(io::Error::other(format!("端口 {port} 已由 SSH 配置保留")));
        }
    }
    Ok(())
}

fn check_listener_owners(
    listeners: &str,
    ports: Ports,
    owner: impl Fn(u16) -> Option<u32>,
) -> io::Result<()> {
    for line in listeners.lines() {
        let Some(port) = line
            .split_whitespace()
            .nth(3)
            .and_then(|address| address.rsplit_once(':'))
            .and_then(|(_, value)| selected_port(ports, value))
        else {
            continue;
        };
        let pid = owner(port);
        let mut owners = line.match_indices(",pid=").map(|(start, marker)| {
            line[start + marker.len()..]
                .split_once(',')
                .and_then(|(number, _)| number.parse::<u32>().ok())
        });
        if pid.is_none() || owners.next().flatten() != pid || owners.any(|owner| owner != pid) {
            return Err(io::Error::other(format!("端口 {port} 已被宿主服务占用")));
        }
    }
    Ok(())
}

fn check_reservations(root: &Path, ports: Ports) -> io::Result<()> {
    #[derive(Deserialize)]
    struct Project {
        port: Option<i64>,
    }
    if let Some(rows) =
        read_optional::<Option<Vec<Option<Project>>>>(&root.join("config/websites.json"))
            .map_err(|error| io::Error::other(format!("网站登记损坏，无法核对预留端口：{error}")))?
            .flatten()
    {
        for row in rows.into_iter().flatten() {
            if let Some(port) = row
                .port
                .and_then(|p| u16::try_from(p).ok())
                .filter(|p| *p == ports.frontend_port || *p == ports.backend_port)
            {
                return Err(io::Error::other(format!("端口 {port} 已由网站项目保留")));
            }
        }
    }
    check_entries(&root.join("state/website-deployments"), |entry| {
        let path = entry.path();
        if path
            .extension()
            .is_some_and(|extension| extension == "json")
        {
            check_website_task(&path, false)?;
        }
        Ok(())
    })?;
    check_entries(&root.join("tmp/website-sources"), |entry| {
        if entry.path().is_dir() {
            check_website_task(&entry.path().join("source.json"), true)?;
        }
        Ok(())
    })
}

fn check_entries(dir: &Path, mut check: impl FnMut(DirEntry) -> io::Result<()>) -> io::Result<()> {
    match fs::read_dir(dir) {
        Ok(entries) => {
            for entry in entries {
                check(entry?)?;
            }
            Ok(())
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
    }
}

fn read_optional<T: DeserializeOwned>(path: &Path) -> io::Result<Option<T>> {
    match fs::read(path) {
        Ok(bytes) => Ok(Some(serde_json::from_slice(&bytes)?)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

fn check_website_task(path: &Path, optional: bool) -> io::Result<()> {
    #[derive(Deserialize)]
    struct Task {
        state: Option<String>,
    }
    let row: Option<Task> = match fs::read(path) {
        Ok(bytes) => serde_json::from_slice(&bytes).map_err(|error| {
            io::Error::other(format!("网站任务登记损坏，无法开始面板维护：{error}"))
        })?,
        Err(error) if optional && error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error),
    };
    if matches!(
        row.and_then(|row| row.state).as_deref(),
        Some("queued" | "building" | "publishing" | "preparing" | "unknown")
    ) {
        return Err(io::Error::other(
            "网站源码获取或部署任务尚未结束，请完成后再维护面板",
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const PORTS: Ports = Ports {
        frontend_port: 48100,
        backend_port: 48101,
    };

    fn check_listeners(listeners: &str, ports: Ports, pid: Option<u32>) -> io::Result<()> {
        check_listener_owners(listeners, ports, |_| pid)
    }

    #[test]
    fn only_the_current_panel_can_own_existing_listeners() {
        let panel = r#"LISTEN  0  2048  *:48100    *:*   users:(("elysian",pid=314,fd=3))"#;
        assert!(check_listeners(panel, PORTS, Some(314)).is_ok());
        assert!(check_listeners(panel, PORTS, Some(31)).is_err());
        assert!(check_listeners(panel, PORTS, None).is_err());
        let shared = r#"LISTEN  0  2048  [::]:48101    [::]:*   users:(("elysian",pid=314,fd=3),("other",pid=3142,fd=4))"#;
        assert!(check_listeners(shared, PORTS, Some(314)).is_err());
        assert!(check_listeners("LISTEN 0 256 0.0.0.0:22 0.0.0.0:*", PORTS, None).is_ok());
        assert!(check_ssh("port 22\nport 48101\n", PORTS).is_err());
    }

    #[test]
    fn checks_go_website_port_and_task_records() {
        let root = std::env::temp_dir().join(format!(
            "ely-install-{}",
            crate::random_id::uuid_v4().unwrap()
        ));
        let result = (|| -> io::Result<()> {
            check_reservations(&root, PORTS)?;
            let registry = root.join("config/websites.json");
            fs::create_dir_all(registry.parent().unwrap())?;
            fs::write(&registry, br#"[{"port":48100}]"#)?;
            assert!(
                check_reservations(&root, PORTS)
                    .unwrap_err()
                    .to_string()
                    .contains("已由网站项目保留")
            );
            fs::write(&registry, br#"[{"port":443}]"#)?;
            let task = root.join("tmp/website-sources/source-id/source.json");
            fs::create_dir_all(task.parent().unwrap())?;
            fs::write(&task, br#"{"state":"preparing"}"#)?;
            assert!(
                check_reservations(&root, PORTS)
                    .unwrap_err()
                    .to_string()
                    .contains("尚未结束")
            );
            fs::write(&task, br#"{"state":"ready"}"#)?;
            check_reservations(&root, PORTS)?;
            let deployments = root.join("state/website-deployments");
            fs::create_dir_all(&deployments)?;
            fs::write(deployments.join("job.json"), br#"{"state":"unknown"}"#)?;
            assert!(
                check_reservations(&root, PORTS)
                    .unwrap_err()
                    .to_string()
                    .contains("尚未结束")
            );
            fs::write(deployments.join("job.json"), b"{")?;
            assert!(
                check_reservations(&root, PORTS)
                    .unwrap_err()
                    .to_string()
                    .contains("登记损坏")
            );
            Ok(())
        })();
        fs::remove_dir_all(&root).unwrap();
        result.unwrap();
    }
}
