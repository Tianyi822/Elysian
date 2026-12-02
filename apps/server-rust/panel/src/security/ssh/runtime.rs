use super::{CONFIG, Mode, SSHD, run, verified_pid};
use serde::{Deserialize, Serialize};
use std::{
    collections::HashMap,
    io,
    path::{Path, PathBuf},
    time::Duration,
};
use tokio::{fs, time::sleep};

pub(super) enum Runtime {
    Docker(Option<i32>),
    Systemd(Box<Units>),
}

impl Runtime {
    pub(super) async fn read(mode: Mode) -> io::Result<Self> {
        Ok(match mode {
            Mode::Docker => Self::Docker(verified_pid().await),
            Mode::BareMetal => Self::Systemd(Box::new(Units::read().await?)),
        })
    }

    pub(super) fn running(&self) -> bool {
        match self {
            Self::Docker(pid) => pid.is_some(),
            Self::Systemd(units) => units.active(),
        }
    }

    pub(super) async fn validate(&self) -> io::Result<()> {
        match self {
            Self::Docker(_) => Ok(()),
            Self::Systemd(units) => units.validate().await,
        }
    }

    pub(super) async fn set_enabled(
        &self,
        enabled: bool,
        root: &Path,
        port: Option<u16>,
    ) -> io::Result<()> {
        let mode = match self {
            Self::Docker(pid) => {
                match (enabled, pid) {
                    (true, None) => start_sshd(root).await?,
                    (false, Some(pid)) => signal(*pid, nix::sys::signal::Signal::SIGTERM).await?,
                    _ => (),
                }
                Mode::Docker
            }
            Self::Systemd(units) => {
                if let Err(error) = units.toggle(enabled, root).await {
                    return Err(with_restore(error, units.restore().await));
                }
                Mode::BareMetal
            }
        };
        let confirmation = async {
            wait(mode, enabled).await?;
            if let Some(port) = port {
                verify_listeners(mode, port).await?;
            }
            Ok::<_, io::Error>(())
        }
        .await;
        match (self, confirmation) {
            (_, Ok(())) => Ok(()),
            (Self::Systemd(units), Err(error)) => Err(with_restore(error, units.restore().await)),
            (Self::Docker(was), Err(error)) => {
                let actual = verified_pid().await;
                let result = match (was, actual) {
                    (None, Some(pid)) => signal(pid, nix::sys::signal::Signal::SIGTERM).await,
                    (Some(_), None) => start_sshd(root).await,
                    _ => Ok(()),
                };
                let result = match result {
                    Ok(()) => wait(mode, was.is_some()).await,
                    Err(error) => Err(error),
                };
                Err(with_restore(error, result))
            }
        }
    }

    pub(super) async fn drop_in(&self, port: Option<u16>) -> io::Result<Option<DropIn>> {
        let Self::Systemd(units) = self else {
            return Ok(None);
        };
        let Some(socket) = &units.socket else {
            return Ok(None);
        };
        if port.is_none() || !socket.active {
            return Ok(None);
        }
        let path = Path::new("/etc/systemd/system")
            .join(format!("{}.d", socket.name))
            .join("90-elysian-listen.conf");
        let original = match fs::symlink_metadata(&path).await {
            Ok(meta) if meta.is_file() => Some(fs::read(&path).await?),
            Ok(_) => return Err(io::Error::other("SSH socket 配置覆盖文件不是普通文件")),
            Err(error) if error.kind() == io::ErrorKind::NotFound => None,
            Err(error) => return Err(error),
        };
        Ok(Some(DropIn { path, original }))
    }

    pub(super) async fn apply(
        &self,
        settings: &str,
        port: Option<u16>,
        drop_in: Option<&DropIn>,
    ) -> io::Result<()> {
        let mode = match self {
            Self::Docker(Some(pid)) => {
                signal(*pid, nix::sys::signal::Signal::SIGHUP).await?;
                Mode::Docker
            }
            Self::Docker(None) => return Ok(()),
            Self::Systemd(units) if units.active() => {
                units.apply(settings, port, drop_in).await?;
                Mode::BareMetal
            }
            Self::Systemd(_) => return Ok(()),
        };
        // Give the listener time to re-exec, then check it stays up through the reload window.
        sleep(Duration::from_millis(200)).await;
        wait(mode, true).await?;
        for _ in 0..8 {
            if !Self::read(mode).await?.running() {
                return Err(io::Error::other("重载后 sshd 进程退出"));
            }
            sleep(Duration::from_millis(100)).await;
        }
        if let Some(port) = port {
            verify_listeners(mode, port).await?;
        }
        Ok(())
    }

    pub(super) async fn recover(
        &self,
        root: &Path,
        drop_in: Option<&DropIn>,
        port: Option<u16>,
    ) -> io::Result<()> {
        let mode = match self {
            Self::Docker(Some(_)) => {
                if let Some(pid) = verified_pid().await {
                    signal(pid, nix::sys::signal::Signal::SIGHUP).await?;
                } else {
                    start_sshd(root).await?;
                }
                Mode::Docker
            }
            Self::Docker(None) => return Ok(()),
            Self::Systemd(units) if units.active() => {
                if let Some(drop_in) = drop_in {
                    drop_in.restore().await?;
                    systemctl(&["daemon-reload"]).await?;
                    units.service.command("stop").await?;
                    if let Some(socket) = &units.socket {
                        socket.command("stop").await?;
                    }
                }
                units.restore().await?;
                if drop_in.is_none() && units.service.active {
                    units.service.command("reload").await?;
                }
                Mode::BareMetal
            }
            Self::Systemd(_) => return Ok(()),
        };
        sleep(Duration::from_millis(200)).await;
        wait(mode, true).await?;
        if let Some(port) = port {
            verify_listeners(mode, port).await?;
        }
        Ok(())
    }
}

pub(super) struct DropIn {
    path: PathBuf,
    original: Option<Vec<u8>>,
}

impl DropIn {
    async fn restore(&self) -> io::Result<()> {
        if let Some(original) = &self.original {
            write(&self.path, original.clone()).await
        } else {
            match fs::remove_file(&self.path).await {
                Ok(()) => Ok(()),
                Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
                Err(error) => Err(error),
            }
        }
    }
}

async fn write(path: &Path, bytes: Vec<u8>) -> io::Result<()> {
    let path = path.to_owned();
    tokio::task::spawn_blocking(move || crate::atomic_file::atomic_write(&path, &bytes)).await?
}

async fn start_sshd(root: &Path) -> io::Result<()> {
    fs::create_dir_all("/run/sshd").await?;
    let logs = root.join("logs");
    fs::create_dir_all(&logs).await?;
    let log = logs.join("sshd.log");
    let path = log
        .to_str()
        .ok_or_else(|| io::Error::other("SSH 日志路径无效"))?;
    run(SSHD, &["-f", CONFIG, "-E", path], None)
        .await
        .map_err(|error| io::Error::other(format!("启动 sshd 失败：{error}")))?;
    wait(Mode::Docker, true).await
}

async fn signal(expected_pid: i32, signal: nix::sys::signal::Signal) -> io::Result<()> {
    #[cfg(target_os = "linux")]
    {
        use nix::{errno::Errno, libc};
        use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
        // The descriptor pins this process identity before the pidfile and comm are rechecked.
        let fd = unsafe { libc::syscall(libc::SYS_pidfd_open, expected_pid, 0u32) };
        if fd >= 0 {
            let fd = unsafe { OwnedFd::from_raw_fd(fd as i32) };
            if verified_pid().await == Some(expected_pid) {
                let sent = unsafe {
                    libc::syscall(
                        libc::SYS_pidfd_send_signal,
                        fd.as_raw_fd(),
                        signal as i32,
                        std::ptr::null::<libc::siginfo_t>(),
                        0u32,
                    )
                };
                if sent != 0 && Errno::last() != Errno::ESRCH {
                    return Err(Errno::last().into());
                }
            }
            return Ok(());
        }
        match Errno::last() {
            Errno::ESRCH => return Ok(()),
            Errno::ENOSYS | Errno::EPERM => (),
            error => return Err(error.into()),
        }
    }
    if verified_pid().await == Some(expected_pid) {
        match nix::sys::signal::kill(nix::unistd::Pid::from_raw(expected_pid), signal) {
            Ok(()) | Err(nix::errno::Errno::ESRCH) => (),
            Err(error) => return Err(error.into()),
        }
    }
    Ok(())
}

async fn wait(mode: Mode, enabled: bool) -> io::Result<()> {
    for _ in 0..20 {
        if Runtime::read(mode).await?.running() == enabled {
            return Ok(());
        }
        sleep(Duration::from_millis(100)).await;
    }
    Err(io::Error::other(
        "SSH 启停未生效：服务状态未在预期时间内收敛，请刷新核对实际状态",
    ))
}

pub(super) async fn verify_listeners(mode: Mode, port: u16) -> io::Result<()> {
    for _ in 0..20 {
        let socket_active = match mode {
            Mode::Docker => false,
            Mode::BareMetal => {
                let units = Units::read().await?;
                let active = units.socket.filter(|socket| socket.active);
                if let Some(socket) = &active {
                    let ports: Vec<_> = socket
                        .listen
                        .split_whitespace()
                        .filter_map(listener_port)
                        .collect();
                    if !ports.is_empty() && ports.iter().any(|actual| *actual != port) {
                        return Err(listener_error(port));
                    }
                }
                active.is_some()
            }
        };
        let rows = run("ss", &["-H", "-lntp"], None)
            .await
            .map_err(|error| io::Error::other(format!("无法核对 SSH 实际监听：{error}")))?;
        let mut matched = false;
        let mut unexpected = false;
        for row in rows.lines() {
            let Some(actual) = row.split_whitespace().nth(3).and_then(listener_port) else {
                continue;
            };
            let sshd = row.contains("\"sshd\"");
            if actual == port && (sshd || (socket_active && row.contains("\"systemd\""))) {
                matched = true;
            }
            if actual != port && sshd {
                unexpected = true;
            }
        }
        if matched && !unexpected {
            return Ok(());
        }
        sleep(Duration::from_millis(100)).await;
    }
    Err(listener_error(port))
}

fn listener_error(port: u16) -> io::Error {
    io::Error::other(format!(
        "SSH 实际监听未收敛到端口 {port}，请检查 socket 覆盖或自定义启动参数"
    ))
}

pub(super) fn listener_port(address: &str) -> Option<u16> {
    address
        .rsplit_once(':')
        .and_then(|(_, port)| port.parse().ok())
}

#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
enum Activation {
    Service,
    Socket,
}

#[derive(Serialize, Deserialize)]
struct Remembered {
    mode: Activation,
}

pub(super) struct Units {
    service: Unit,
    socket: Option<Unit>,
}

impl Units {
    async fn read() -> io::Result<Self> {
        let service = match Unit::read("ssh.service").await? {
            Some(unit) => unit,
            None => Unit::read("sshd.service").await?.ok_or_else(|| {
                io::Error::other("未找到 ssh.service 或 sshd.service，请检查 OpenSSH 安装")
            })?,
        };
        for trigger in service.triggered_by.split_whitespace() {
            if !matches!(trigger, "ssh.socket" | "sshd.socket") {
                return Err(io::Error::other(format!(
                    "SSH 使用不支持的激活单元 {trigger}，请人工检查"
                )));
            }
        }
        let mut socket = None;
        for name in ["ssh.socket", "sshd.socket"] {
            let Some(candidate) = Unit::read(name).await? else {
                continue;
            };
            if candidate.active
                || candidate.enabled()
                || service
                    .triggered_by
                    .split_whitespace()
                    .any(|trigger| trigger == name)
            {
                socket = Some(candidate);
                break;
            }
            if socket.is_none() {
                socket = Some(candidate);
            }
        }
        Ok(Self { service, socket })
    }

    fn active(&self) -> bool {
        self.service.active || self.socket.as_ref().is_some_and(|socket| socket.active)
    }

    fn activation(&self) -> Activation {
        if self
            .socket
            .as_ref()
            .is_some_and(|socket| socket.active || socket.enabled())
        {
            Activation::Socket
        } else {
            Activation::Service
        }
    }

    async fn validate(&self) -> io::Result<()> {
        if let Some(pid) = self.service.pid.filter(|pid| *pid > 0) {
            let cmd = fs::read(format!("/proc/{pid}/cmdline"))
                .await
                .map_err(|error| io::Error::other(format!("无法核对 SSH 启动参数：{error}")))?;
            if has_custom_args(&String::from_utf8_lossy(&cmd)) {
                return Err(io::Error::other(
                    "SSH 使用自定义 -f、-p 或 -o 启动参数，请先人工整理系统服务配置",
                ));
            }
        } else {
            let defaults = match fs::read_to_string("/etc/default/ssh").await {
                Ok(defaults) => defaults,
                Err(error) if error.kind() == io::ErrorKind::NotFound => String::new(),
                Err(error) => return Err(error),
            };
            if defaults.lines().any(|line| {
                line.trim()
                    .strip_prefix("SSHD_OPTS=")
                    .is_some_and(|value| !value.trim().trim_matches(['"', '\'']).is_empty())
            }) {
                return Err(io::Error::other(
                    "SSH 配置了自定义 SSHD_OPTS，请先人工核对启动参数",
                ));
            }
        }
        if has_custom_args(&self.service.exec_start) {
            return Err(io::Error::other(
                "SSH 系统服务定义了自定义 -f、-p 或 -o 启动参数，请先人工整理",
            ));
        }
        Ok(())
    }

    async fn toggle(&self, enabled: bool, root: &Path) -> io::Result<()> {
        let path = root.join("state/ssh-systemd.json");
        if !enabled {
            if self.active()
                || self.service.enabled()
                || self.socket.as_ref().is_some_and(Unit::enabled)
            {
                let original = Remembered {
                    mode: self.activation(),
                };
                write(&path, serde_json::to_vec(&original)?).await?;
            }
            if let Some(socket) = &self.socket {
                socket.command("disable").await?;
                socket.command("stop").await?;
            }
            self.service.command("disable").await?;
            return self.service.command("stop").await;
        }
        let mode = fs::read(path)
            .await
            .ok()
            .and_then(|raw| serde_json::from_slice::<Remembered>(&raw).ok())
            .map_or(self.activation(), |state| state.mode);
        let target = match mode {
            Activation::Service => &self.service,
            Activation::Socket => self.socket.as_ref().ok_or_else(|| {
                io::Error::other("原 SSH socket 激活单元已不存在，请检查 OpenSSH 安装")
            })?,
        };
        if self.service.file_state.starts_with("masked") || target.file_state.starts_with("masked")
        {
            return Err(io::Error::other(
                "SSH 系统单元已被管理员屏蔽，请先人工解除屏蔽",
            ));
        }
        target.command("enable").await?;
        target.command("start").await
    }

    async fn apply(
        &self,
        settings: &str,
        port: Option<u16>,
        drop_in: Option<&DropIn>,
    ) -> io::Result<()> {
        if port.is_none() {
            if self.service.active {
                self.service.command("reload").await?;
            }
            return Ok(());
        }
        let Some(socket) = self.socket.as_ref().filter(|socket| socket.active) else {
            return self.service.command("restart").await;
        };
        let drop_in = drop_in.ok_or_else(|| io::Error::other("缺少 SSH socket 原配置证据"))?;
        let mut addresses: Vec<_> = settings
            .lines()
            .filter_map(|line| line.strip_prefix("listenaddress "))
            .filter(|address| {
                address.split_whitespace().count() == 1 && listener_port(address).is_some()
            })
            .collect();
        if addresses.is_empty() {
            return Err(io::Error::other("无法从 SSH 生效配置确定 socket 监听地址"));
        }
        addresses.sort_unstable();
        addresses.dedup();
        write(
            &drop_in.path,
            format!(
                "[Socket]\nListenStream=\nListenStream={}\n",
                addresses.join("\nListenStream=")
            )
            .into_bytes(),
        )
        .await?;
        self.service.command("stop").await?;
        socket.command("stop").await?;
        systemctl(&["daemon-reload"]).await?;
        socket.command("start").await?;
        if self.service.active {
            self.service.command("start").await?;
        }
        Ok(())
    }

    async fn restore(&self) -> io::Result<()> {
        let current = Self::read().await?;
        let units = std::iter::once((&self.service, Some(&current.service))).chain(
            self.socket
                .iter()
                .map(|socket| (socket, current.socket.as_ref())),
        );
        let mut failures = Vec::new();
        for (desired, actual) in units.clone() {
            if actual.is_some_and(|actual| actual.file_state == desired.file_state) {
                continue;
            }
            let result = if desired.file_state == "enabled-runtime" {
                match systemctl(&["disable", &desired.name]).await {
                    Ok(_) => systemctl(&["enable", "--runtime", &desired.name])
                        .await
                        .map(|_| ()),
                    Err(error) => Err(error),
                }
            } else {
                desired
                    .command(if desired.enabled() {
                        "enable"
                    } else {
                        "disable"
                    })
                    .await
            };
            if let Err(error) = result {
                failures.push(error.to_string());
            }
        }
        // Stop the service first and start the socket first to release competing listeners.
        for active in [false, true] {
            let mut order: Vec<_> = units.clone().collect();
            if active {
                order.reverse();
            }
            for (desired, actual) in order {
                if desired.active != active || actual.is_some_and(|unit| unit.active == active) {
                    continue;
                }
                if let Err(error) = desired.command(if active { "start" } else { "stop" }).await {
                    failures.push(error.to_string());
                }
            }
        }
        if failures.is_empty() {
            Ok(())
        } else {
            Err(io::Error::other(failures.join("；")))
        }
    }
}

fn has_custom_args(text: &str) -> bool {
    text.split(|ch: char| ch.is_whitespace() || ch == '\0')
        .any(|arg| {
            ["-f", "-p", "-o"]
                .iter()
                .any(|option| arg.starts_with(option))
        })
}

struct Unit {
    name: String,
    active: bool,
    file_state: String,
    triggered_by: String,
    listen: String,
    exec_start: String,
    pid: Option<u32>,
}

impl Unit {
    fn enabled(&self) -> bool {
        self.file_state.starts_with("enabled")
    }

    async fn command(&self, action: &str) -> io::Result<()> {
        systemctl(&[action, &self.name])
            .await
            .map(|_| ())
            .map_err(|error| {
                io::Error::other(format!("SSH 系统服务 {action} {} 失败：{error}", self.name))
            })
    }

    async fn read(name: &str) -> io::Result<Option<Self>> {
        let args = [
            "show",
            name,
            "--no-pager",
            "--property=Id,LoadState,ActiveState,UnitFileState,TriggeredBy,Listen,ExecStart,MainPID",
        ];
        let output = match systemctl(&args).await {
            Ok(output) => output,
            Err(error)
                if ["not found", "not be found", "not exist"]
                    .iter()
                    .any(|phrase| error.to_string().contains(phrase)) =>
            {
                return Ok(None);
            }
            Err(error) => return Err(io::Error::other(format!("无法读取 SSH 系统服务：{error}"))),
        };
        let fields: HashMap<_, _> = output
            .lines()
            .filter_map(|line| line.split_once('='))
            .collect();
        let field = |key| fields.get(key).copied().unwrap_or_default();
        if matches!(field("LoadState"), "" | "not-found") {
            return Ok(None);
        }
        let identity = field("Id");
        let identity = if identity.is_empty() { name } else { identity };
        if !matches!(
            identity,
            "ssh.service" | "sshd.service" | "ssh.socket" | "sshd.socket"
        ) {
            return Err(io::Error::other(format!(
                "不支持的 SSH 系统单元 {identity}"
            )));
        }
        Ok(Some(Self {
            name: identity.into(),
            active: matches!(field("ActiveState"), "active" | "activating"),
            file_state: field("UnitFileState").into(),
            triggered_by: field("TriggeredBy").into(),
            listen: field("Listen").into(),
            exec_start: field("ExecStart").into(),
            pid: field("MainPID").parse().ok(),
        }))
    }
}

async fn systemctl(args: &[&str]) -> io::Result<String> {
    run("systemctl", args, None).await
}

fn with_restore(error: io::Error, restored: io::Result<()>) -> io::Error {
    match restored {
        Ok(()) => io::Error::other(format!("{error}；已恢复 SSH 原状态")),
        Err(restoration) => {
            io::Error::other(format!("{error}；恢复 SSH 原状态失败：{restoration}"))
        }
    }
}
