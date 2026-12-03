mod container_ports;
mod forward;
mod host;
mod kernel;
mod lifecycle;
pub(crate) mod panel_ports;
mod preflight;
mod projection;
mod rules;
mod scan;
mod service;
mod systemd;

pub(crate) use container_ports::ContainerFirewall;
use host::Host;
pub(crate) use lifecycle::{remove, start};
pub(crate) use rules::Kind;
pub(crate) use scan::ScanChange;
pub(crate) use service::{AgentMutation, Error, Mutation, PortOpening, Service, SshPortSync};
use std::{io, path::Path, time::Duration};
use tokio::time::{interval, timeout};
use tokio_util::sync::CancellationToken;

const ROOT: &str = "/opt/elysian/docker-firewall";
const UNIT: &str = "elysian-docker-firewall.service";
const INSTALL_MARKER: &str = "[Unit]
Description=Elysian UFW policy for Docker published ports
After=ufw.service
Before=docker.service

[Service]
Type=simple
ExecStartPre=/opt/elysian/docker-firewall/elysian docker-firewall-sync
ExecStart=/opt/elysian/docker-firewall/elysian docker-firewall-watch
Restart=on-failure
RestartSec=2s

[Install]
WantedBy=multi-user.target
RequiredBy=docker.service
";

fn installed() -> std::io::Result<bool> {
    host::installed(std::path::Path::new(ROOT), UNIT, INSTALL_MARKER)
}

pub(crate) async fn check(socket: &Path) -> io::Result<()> {
    timeout(host::MAX_TIME, async {
        let ipv6 = ipv6_available();
        preflight::docker_setup(&host::Linux, socket, ipv6).await?;
        let owned = installed()?;
        let units = lifecycle::systemd();
        units.validate()?;
        if !owned {
            units.ensure_unpublished()?;
        }
        let _guard = host::lock(host::LOCK, &CancellationToken::new()).await?;
        kernel::Kernel::new(ipv6)
            .reconcile(
                &host::Linux,
                if owned {
                    kernel::Action::TestExisting
                } else {
                    kernel::Action::TestInitial
                },
            )
            .await
    })
    .await
    .map_err(|_| io::Error::other("Docker 防火墙接管预检超时"))?
}

pub(crate) async fn run(watch: bool, stop: CancellationToken) -> io::Result<()> {
    if !installed()? {
        return Err(io::Error::other("Docker 防火墙管理组件未安装"));
    }
    let host = host::Linux;
    let mut kernel = kernel::Kernel::new(ipv6_available());
    let mut tick = interval(Duration::from_secs(2));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut previous_error = None;
    loop {
        tokio::select! {
            biased;
            _ = stop.cancelled() => return Ok(()),
            _ = tick.tick() => (),
        }
        let result = async {
            let _guard = host::lock(host::LOCK, &stop).await?;
            kernel.reconcile(&host, kernel::Action::Sync).await
        }
        .await;
        if !watch {
            return result;
        }
        if stop.is_cancelled() {
            return Ok(());
        }
        let failure = result.err().map(|error| error.to_string());
        if failure != previous_error {
            if let Some(error) = &failure {
                eprintln!("Docker 防火墙同步失败：{error}");
            } else {
                eprintln!("Docker 防火墙同步已恢复");
            }
            previous_error = failure;
        }
    }
}

fn ipv6_available() -> bool {
    Path::new("/proc/sys/net/ipv6/conf/all").exists()
}

#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct GuardStatus {
    state: &'static str,
    kernel_verified: bool,
}

pub(crate) async fn guard_status(host_mode: bool) -> GuardStatus {
    let unavailable = |state| GuardStatus {
        state,
        kernel_verified: false,
    };
    if !host_mode || !cfg!(target_os = "linux") {
        return unavailable("unsupported");
    }
    timeout(Duration::from_secs(6), async {
        let host = host::Linux;
        let Ok(output) = host.run("ufw", &["status", "verbose"], "").await else {
            return unavailable("unknown");
        };
        match output
            .lines()
            .find_map(|line| line.trim().strip_prefix("Status:").map(str::trim))
        {
            Some("inactive") => return unavailable("disabled"),
            Some("active") => (),
            _ => return unavailable("unknown"),
        }
        let mut status = unavailable("degraded");
        let Ok(config) = host.read(host::CONF).await else {
            return status;
        };
        if host::setting(&config, "ENABLED") != "yes"
            || !matches!(
                kernel::Kernel::new(ipv6_available()).verified(&host).await,
                Ok(true)
            )
        {
            return status;
        }
        status.kernel_verified = true;
        if matches!(installed(), Ok(true))
            && let Ok(unit) = lifecycle::systemd().watcher_unit()
            && host
                .run("systemctl", &["is-active", unit], "")
                .await
                .is_ok_and(|output| output.trim() == "active")
        {
            status.state = "verified";
        }
        status
    })
    .await
    .unwrap_or_else(|_| unavailable("unknown"))
}
