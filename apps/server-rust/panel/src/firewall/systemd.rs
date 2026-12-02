use super::{
    UNIT,
    host::{self, Host},
};
use crate::atomic_file::{ReplaceError, replace};
use std::{
    fs::{self, File},
    io,
    os::unix::fs::MetadataExt,
    path::{Component, Path, PathBuf},
};

const DOCKER: &str = "docker.service";
pub(super) const WATCH: &str = "elysian-docker-firewall-watch.service";
const WATCH_LINK: &str = "multi-user.target.wants/elysian-docker-firewall-watch.service";
const BOOT_COMMAND: &str = "argv[]=/usr/bin/env HOME=/var/lib/elysian /opt/elysian/docker-firewall/elysian docker-firewall-sync ; ignore_errors=no";

#[derive(Clone, Copy, PartialEq, Eq)]
struct Unit {
    name: &'static str,
    body: &'static str,
}

const BOOT: Unit = Unit {
    name: "docker.service.d/40-elysian-firewall.conf",
    body: "[Unit]
After=ufw.service
RequiresMountsFor=/opt/elysian/docker-firewall

[Service]
ExecStartPre=/usr/bin/env HOME=/var/lib/elysian /opt/elysian/docker-firewall/elysian docker-firewall-sync
",
};

const WATCHER: Unit = Unit {
    name: WATCH,
    body: "[Unit]
Description=Elysian Docker firewall policy synchronization
After=ufw.service
RequiresMountsFor=/opt/elysian/docker-firewall

[Service]
Type=simple
Environment=HOME=/var/lib/elysian
ExecStartPre=/opt/elysian/docker-firewall/elysian docker-firewall-sync
ExecStart=/opt/elysian/docker-firewall/elysian docker-firewall-watch
Restart=on-failure
RestartSec=2s

[Install]
WantedBy=multi-user.target
",
};

const LEGACY: Unit = Unit {
    name: "elysian-docker-firewall.service.d/50-elysian-compat.conf",
    body: "[Service]
Type=oneshot
RemainAfterExit=yes
Environment=HOME=/var/lib/elysian
ExecStartPre=
ExecStart=
ExecStart=/opt/elysian/docker-firewall/elysian docker-firewall-sync
Restart=no
",
};

const RECOVERY: Unit = Unit {
    name: "elysian-docker-firewall.service.d/40-elysian-home-recovery.conf",
    body: "[Service]\nEnvironment=HOME=/var/lib/elysian\n",
};

const MANAGED: [Unit; 3] = [BOOT, WATCHER, LEGACY];

pub(super) struct Systemd<'a> {
    dir: &'a Path,
    helper_root: &'a Path,
}

#[derive(Default)]
pub(super) struct Install {
    added: Vec<Unit>,
    watcher_touched: bool,
    watcher_existed: bool,
}

impl<'a> Systemd<'a> {
    pub(super) fn new(dir: &'a Path, helper_root: &'a Path) -> Self {
        Self { dir, helper_root }
    }

    pub(super) fn watcher_unit(&self) -> io::Result<&'static str> {
        Ok(if self.owned(WATCHER)? { WATCH } else { UNIT })
    }

    pub(super) fn validate(&self) -> io::Result<()> {
        directory(self.dir)?;
        let watcher = self.owned(WATCHER)?;
        if self.watch_link()? && !watcher {
            return Err(io::Error::other("Docker 防火墙同步服务链接缺少受管单元"));
        }
        self.owned(BOOT)?;
        self.owned(LEGACY)?;
        self.legacy_link(UNIT)?;
        for name in legacy_dependencies() {
            self.legacy_link(&name)?;
        }
        Ok(())
    }

    pub(super) fn ensure_unpublished(&self) -> io::Result<()> {
        if self.watch_link()?
            || MANAGED.iter().any(|unit| self.dir.join(unit.name).exists())
            || self.legacy_link(UNIT)?
        {
            return Err(io::Error::other("已存在 Docker 防火墙系统单元"));
        }
        for name in legacy_dependencies() {
            if self.legacy_link(&name)? {
                return Err(io::Error::other("已存在 Docker 防火墙系统单元"));
            }
        }
        Ok(())
    }

    pub(super) async fn activate(
        &self,
        host: &impl Host,
        install: &mut Install,
        helper: &Path,
    ) -> io::Result<()> {
        install.watcher_existed = self.owned(WATCHER)?;
        for unit in MANAGED {
            if self.owned(unit)? {
                continue;
            }
            let path = self.dir.join(unit.name);
            let parent = path.parent().expect("unit has parent");
            match fs::create_dir(parent) {
                Ok(()) => sync_parent(parent)?,
                Err(err) if err.kind() == io::ErrorKind::AlreadyExists => (),
                Err(err) => return Err(err),
            }
            directory(parent)?;
            let result = replace(&path, unit.body.as_bytes());
            if !matches!(result, Err(ReplaceError::BeforeRename(_))) {
                install.added.push(unit);
            }
            result.map_err(|err| match err {
                ReplaceError::BeforeRename(err) | ReplaceError::DirectorySync(err) => err,
            })?;
        }
        ctl(host, &["daemon-reload"]).await?;
        let hook = ctl(
            host,
            &["show", "--property=ExecStartPre", "--value", DOCKER],
        )
        .await?;
        verify_start_hook(&hook)?;
        install.watcher_touched = true;
        ctl(host, &["enable", "--now", WATCH]).await?;
        ensure_watcher(host, helper).await
    }

    pub(super) async fn recover(
        &self,
        host: &impl Host,
        install: &Install,
        restored_helper: Option<&Path>,
    ) -> io::Result<()> {
        let mut faults = None;
        if install.watcher_touched {
            if install.watcher_existed {
                if let Some(helper) = restored_helper {
                    collect(&mut faults, ensure_watcher(host, helper).await);
                }
            } else {
                collect(&mut faults, ctl(host, &["disable", "--now", WATCH]).await);
            }
        }
        // Keep the available hook if systemd could not stop a newly enabled watcher.
        if let Some(error) = faults {
            return Err(error);
        }
        for unit in install.added.iter().rev() {
            collect(&mut faults, self.remove_unit(*unit));
        }
        if !install.added.is_empty() {
            collect(&mut faults, ctl(host, &["daemon-reload"]).await);
        }
        faults.map_or(Ok(()), Err)
    }

    pub(super) async fn retire_legacy(&self, host: &impl Host) -> io::Result<()> {
        let primary = self.legacy_link(UNIT)?;
        for name in legacy_dependencies() {
            if self.legacy_link(&name)? {
                unlink(&self.dir.join(name))?;
            }
        }
        ctl(host, &["daemon-reload"]).await?;
        let requires = ctl(host, &["show", "--property=Requires", "--value", DOCKER]).await?;
        if requires.split_ascii_whitespace().any(|unit| unit == UNIT) {
            return Err(io::Error::other("Docker 仍依赖旧版防火墙服务"));
        }
        if primary {
            ctl(host, &["stop", UNIT]).await?;
        }
        if self.owned(RECOVERY).unwrap_or(false) {
            self.remove_unit(RECOVERY)?;
            ctl(host, &["daemon-reload"]).await?;
        }
        Ok(())
    }

    pub(super) async fn remove(&self, host: &impl Host) -> io::Result<()> {
        self.validate()?;
        self.retire_legacy(host).await?;
        if self.owned(WATCHER)? {
            ctl(host, &["disable", "--now", WATCH]).await?;
        }
        for unit in MANAGED {
            self.remove_unit(unit)?;
        }
        if self.legacy_link(UNIT)? {
            unlink(&self.dir.join(UNIT))?;
        }
        ctl(host, &["daemon-reload"]).await?;
        Ok(())
    }

    fn remove_unit(&self, unit: Unit) -> io::Result<()> {
        if self.owned(unit)? {
            unlink(&self.dir.join(unit.name))?;
        }
        Ok(())
    }

    fn owned(&self, unit: Unit) -> io::Result<bool> {
        let path = self.dir.join(unit.name);
        match directory(path.parent().expect("unit has parent")) {
            Ok(()) => host::trusted_content(&path, unit.body),
            Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(false),
            Err(err) => Err(err),
        }
    }

    fn watch_link(&self) -> io::Result<bool> {
        link(&self.dir.join(WATCH_LINK), &[self.dir.join(WATCH)])
    }

    fn legacy_link(&self, name: &str) -> io::Result<bool> {
        let mut targets = vec![self.helper_root.join(UNIT)];
        if name != UNIT {
            targets.push(self.dir.join(UNIT));
        }
        link(&self.dir.join(name), &targets)
    }
}

fn legacy_dependencies() -> [String; 2] {
    [
        format!("docker.service.requires/{UNIT}"),
        format!("multi-user.target.wants/{UNIT}"),
    ]
}

fn verify_start_hook(hook: &str) -> io::Result<()> {
    if hook.contains(BOOT_COMMAND) {
        return Ok(());
    }
    Err(io::Error::other("Docker 未加载 Elysian 防火墙启动钩子"))
}

pub(super) fn directory(path: &Path) -> io::Result<()> {
    let meta = fs::symlink_metadata(path)?;
    if meta.is_dir() && meta.uid() == 0 && meta.mode() & 0o022 == 0 {
        return Ok(());
    }
    Err(io::Error::other(format!(
        "Docker 防火墙目录归属无法确认：{}",
        path.display()
    )))
}

fn link(path: &Path, targets: &[PathBuf]) -> io::Result<bool> {
    let dir = path.parent().expect("unit link has parent");
    let target = match directory(dir).and_then(|()| fs::read_link(path)) {
        Ok(target) => target,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(err) => {
            return Err(io::Error::other(format!(
                "Docker 防火墙 systemd 链接归属无法确认：{}：{err}",
                path.display()
            )));
        }
    };
    let mut normalized = PathBuf::new();
    for part in dir.join(target).components() {
        if part == Component::ParentDir {
            normalized.pop();
        } else {
            normalized.push(part.as_os_str());
        }
    }
    if targets.contains(&normalized) {
        return Ok(true);
    }
    Err(io::Error::other(format!(
        "Docker 防火墙 systemd 链接归属无法确认：{}",
        path.display()
    )))
}

pub(super) fn sync_parent(path: &Path) -> io::Result<()> {
    File::open(path.parent().expect("systemd file has parent"))?.sync_all()
}

pub(super) fn unlink(path: &Path) -> io::Result<()> {
    fs::remove_file(path)?;
    sync_parent(path)
}

async fn ctl(host: &impl Host, args: &[&str]) -> io::Result<String> {
    host.run("systemctl", args, "").await
}

pub(super) async fn ensure_watcher(host: &impl Host, helper: &Path) -> io::Result<()> {
    if verify_watcher(host, helper).await.is_err() {
        ctl(host, &["restart", WATCH]).await?;
        verify_watcher(host, helper).await?;
    }
    Ok(())
}

async fn verify_watcher(host: &impl Host, helper: &Path) -> io::Result<()> {
    ctl(host, &["is-active", "--quiet", WATCH]).await?;
    let pid = ctl(host, &["show", "--property=MainPID", "--value", WATCH]).await?;
    let pid: u32 = pid.trim().parse().map_err(io::Error::other)?;
    if pid == 0 {
        return Err(io::Error::other("Docker 防火墙同步进程未启动"));
    }
    let running = fs::metadata(format!("/proc/{pid}/exe"))?;
    let expected = host::trusted_file(helper, u64::MAX)?.metadata()?;
    if running.dev() == expected.dev() && running.ino() == expected.ino() {
        return Ok(());
    }
    Err(io::Error::other("Docker 防火墙同步进程仍在运行旧构建"))
}

fn collect(faults: &mut Option<io::Error>, result: io::Result<impl Sized>) {
    if let Err(error) = result {
        *faults = Some(super::kernel::join(faults.take(), Some(error)));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn boot_hook_requires_a_finite_verified_command() {
        assert!(verify_start_hook(BOOT_COMMAND).is_ok());
        assert!(
            verify_start_hook(&BOOT_COMMAND.replace("ignore_errors=no", "ignore_errors=yes"))
                .is_err()
        );
        assert!(
            verify_start_hook(
                &BOOT_COMMAND.replace("docker-firewall-sync", "docker-firewall-watch")
            )
            .is_err()
        );
        assert!(LEGACY.body.contains("Type=oneshot"));
        assert!(!LEGACY.body.contains("docker-firewall-watch"));
    }
}
