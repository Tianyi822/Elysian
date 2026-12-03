use super::{Maintenance, Permit, Record, TaskKind, open_lock, read_document, snapshot, valid_id};
use crate::{
    atomic_file::{self, ReplaceError},
    firewall::panel_ports,
    harness::sessionstore::sqlite::SqliteInspector,
    http::Ports,
    system_command,
};
use nix::{
    errno::Errno,
    fcntl::{Flock, FlockArg, OFlag},
};
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    fs::{self, File, OpenOptions},
    io::{self, Write},
    os::unix::fs::{DirBuilderExt, OpenOptionsExt, symlink},
    path::{Path, PathBuf},
    sync::LazyLock,
    time::Duration,
};
use time::{OffsetDateTime, format_description::well_known::Rfc3339};

mod resources;
#[cfg(test)]
mod tests;

const SERVICE: &str = "elysian";
pub(super) const INSTALL: &str = "/opt/elysian";
pub(super) const CLI: &str = "/usr/local/bin/ely";
pub(super) const BUILD_ROOT: &str = "/var/tmp/elysian-build";
static WEB_ASSETS: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"(?:src|href)="(/assets/[^"<>]+)""#).expect("valid asset pattern")
});

#[derive(Deserialize, Default)]
#[serde(default, rename_all = "camelCase")]
struct Facts {
    panel_stop_intent: bool,
    panel_restored: bool,
    resource_stops: Option<Vec<resources::Stop>>,
    activated: bool,
    snapshot_ready: bool,
    snapshot: PathBuf,
    previous_binary: PathBuf,
    firewall_captured: bool,
    firewall_before: Option<Vec<String>>,
    cli_created: bool,
    cli_relinked_from: PathBuf,
    worker: PathBuf,
    target_commit: String,
}

pub(super) struct Journal {
    pub(super) document: Value,
    pub(super) record: Record,
    facts: Facts,
}

impl Journal {
    pub(super) fn read(maintenance: &Maintenance, id: &str) -> io::Result<Self> {
        let (document, record) = read_document(&maintenance.dir.join(format!("{id}.json")), id)?;
        let facts = Facts::deserialize(&document)?;
        Ok(Self {
            document,
            record,
            facts,
        })
    }

    fn pending_resources(&self) -> bool {
        self.facts.panel_stop_intent && !self.facts.panel_restored
            || self
                .facts
                .resource_stops
                .iter()
                .flatten()
                .any(|stop| !stop.restored)
    }

    pub(super) fn finish(
        &mut self,
        maintenance: &Maintenance,
        state: &str,
        message: &str,
    ) -> io::Result<()> {
        let now = OffsetDateTime::now_utc()
            .format(&Rfc3339)
            .map_err(io::Error::other)?;
        self.document["state"] = json!(state);
        self.document["phase"] = json!("finished");
        self.document["error"] = json!(message);
        self.document["updatedAt"] = json!(now);
        self.document
            .as_object_mut()
            .expect("checked task object")
            .remove("workerStatus");
        self.document
            .as_object_mut()
            .expect("checked task object")
            .remove("workerDead");
        self.save(maintenance)?;
        let _ = log(maintenance, &self.record.id, &format!("{now} 任务已结束\n"));
        Ok(())
    }

    pub(super) fn save(&self, maintenance: &Maintenance) -> io::Result<()> {
        let _lock = exclusive(&maintenance.dir.join("store.lock"), false)?;
        write_durable(
            &maintenance.dir.join(format!("{}.json", self.record.id)),
            &self.document,
        )
    }
}

pub(crate) async fn run(root: &Path, socket: &Path, finalize: Option<&str>) -> io::Result<()> {
    if finalize.is_some_and(|id| !valid_id(id)) {
        return Err(io::Error::other("任务编号无效"));
    }
    let maintenance = Maintenance::new(root);
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&maintenance.dir)?;
    let Some(_worker) = exclusive(&maintenance.dir.join("worker.lock"), true)? else {
        return if finalize.is_some() {
            Err(io::Error::other("维护收尾未取得执行锁"))
        } else {
            Ok(())
        };
    };
    let recovery = Recovery::new(root, maintenance);
    let host = System { socket };
    if let Some(id) = finalize {
        let task = Journal::read(&recovery.maintenance, id)?;
        recovery.finish(task, true, &host).await
    } else {
        recovery.startup(&host).await
    }
}

pub(super) struct Recovery<'a> {
    root: &'a Path,
    install: &'a Path,
    cli: &'a Path,
    maintenance: Maintenance,
}

impl Recovery<'_> {
    async fn startup(&self, host: &impl Host) -> io::Result<()> {
        let mut records = Vec::new();
        for entry in fs::read_dir(&self.maintenance.dir)? {
            let path = entry?.path();
            if path.extension().is_none_or(|ext| ext != "json") {
                continue;
            }
            let id = path
                .file_stem()
                .and_then(|name| name.to_str())
                .unwrap_or_default();
            if path
                .file_name()
                .is_some_and(|name| name == super::workflow_fence::FILENAME)
            {
                continue;
            }
            if !valid_id(id) {
                return Err(super::invalid_record());
            }
            let row = Journal::read(&self.maintenance, id)?;
            if row.record.state.needs_recovery() || row.pending_resources() {
                records.push(row);
            }
        }
        records.sort_by_key(|row| {
            std::cmp::Reverse(
                row.record
                    .created_at
                    .as_deref()
                    .and_then(|time| OffsetDateTime::parse(time, &Rfc3339).ok()),
            )
        });
        for record in records {
            if !record.record.committed {
                match host.probe(&record.record.id).await {
                    Worker::Alive => continue,
                    Worker::Dead => (),
                    Worker::Unknown => {
                        return Err(io::Error::other(format!(
                            "无法确认维护任务 {} 的进程状态，未执行恢复；请检查 systemd 后重试",
                            record.record.id
                        )));
                    }
                }
            }
            self.finish(record, false, host).await?;
        }
        Ok(())
    }

    async fn finish(&self, mut task: Journal, finalize: bool, host: &impl Host) -> io::Result<()> {
        let result = if task.record.state.needs_recovery() || task.pending_resources() {
            let outcome = self.recover_task(&mut task, finalize, host).await;
            let (state, message) = match &outcome {
                Err(error) => ("recovery-failed", format!("维护恢复失败：{error}")),
                Ok(()) if task.record.committed => ("succeeded", String::new()),
                Ok(()) if !finalize || task.facts.activated || task.facts.firewall_captured => {
                    ("rolled-back", "维护任务中断，已恢复原版本与配置".into())
                }
                Ok(()) => ("failed", "维护执行进程已结束，任务未完成".into()),
            };
            task.finish(&self.maintenance, state, &message)?;
            outcome
        } else {
            Ok(())
        };
        result?;
        self.cleanup(&task, finalize)
    }

    async fn recover_task(
        &self,
        task: &mut Journal,
        finalize: bool,
        host: &impl Host,
    ) -> io::Result<()> {
        if !task.record.committed {
            if task.facts.activated {
                let previous = release_directory(self.install, &task.facts.previous_binary)?;
                if finalize {
                    host.service("stop").await?;
                    host.recover_execution(self.root).await?;
                }
                if task.facts.snapshot_ready {
                    let target = self
                        .root
                        .join("backups/panel-maintenance")
                        .join(&task.record.id);
                    if task.facts.snapshot != target {
                        return Err(io::Error::other("维护快照路径与任务不一致"));
                    }
                    let root = self.root.to_owned();
                    let maintenance = self.maintenance.clone();
                    let kind = task.record.kind;
                    let old_ports = task.record.old_ports;
                    tokio::task::spawn_blocking(move || match kind {
                        TaskKind::Ports | TaskKind::Restart => {
                            snapshot::restore_network(&root, &target, old_ports)
                        }
                        TaskKind::Update => {
                            snapshot::restore(&root, &target, &maintenance, &SqliteInspector)
                        }
                    })
                    .await??;
                }
                if let Some((root, release)) = previous {
                    replace_symlink(&release, &root.join("current"))?;
                }
                rollback_cli(
                    self.install,
                    self.cli,
                    task.facts.cli_created,
                    &task.facts.cli_relinked_from,
                )?;
            }
            if task.facts.firewall_captured {
                host.firewall(
                    &[task.record.old_ports, task.record.new_ports],
                    task.facts.firewall_before.as_deref().unwrap_or_default(),
                )
                .await?;
            }
        }
        if finalize
            && (task.facts.activated && !task.record.committed
                || task.facts.panel_stop_intent && !task.facts.panel_restored)
        {
            host.service("start").await?;
            let (ports, commit) = if task.record.committed {
                (task.record.new_ports, task.facts.target_commit.as_str())
            } else {
                (task.record.old_ports, "")
            };
            host.healthy(ports, commit).await?;
        }
        if task.facts.panel_stop_intent {
            task.document["panelRestored"] = json!(true);
        }
        let mut errors = Vec::new();
        let count = task.facts.resource_stops.as_ref().map_or(0, Vec::len);
        for index in (0..count).rev() {
            let stop = &task.facts.resource_stops.as_ref().unwrap()[index];
            if stop.restored {
                continue;
            }
            if let Err(error) = host.resource(stop).await {
                errors.push(format!("恢复 {} 前后核对失败：{error}", stop.target.name));
                continue;
            }
            task.document["resourceStops"][index]["restored"] = json!(true);
            task.save(&self.maintenance)?;
            let _ = log(
                &self.maintenance,
                &task.record.id,
                &format!("已恢复本次停止的业务：{}\n", stop.target.name),
            );
        }
        if !errors.is_empty() {
            return Err(io::Error::other(errors.join("；")));
        }
        Ok(())
    }

    fn cleanup(&self, task: &Journal, finalize: bool) -> io::Result<()> {
        let worker = self
            .maintenance
            .dir
            .join(format!("{}.worker", task.record.id));
        if task.facts.worker != worker {
            return Ok(());
        }
        if finalize {
            match fs::remove_dir_all(Path::new(BUILD_ROOT).join(&task.record.id)) {
                Ok(()) => (),
                Err(error) if error.kind() == io::ErrorKind::NotFound => (),
                Err(error) => return Err(error),
            }
        }
        if task.record.kind == TaskKind::Update
            && task.document["updateDelivery"] == super::operations::update::DELIVERY
            && super::releases::valid_commit(&task.facts.target_commit)
        {
            let root = fs::canonicalize(self.install)?;
            let releases = root.join("releases");
            if releases.symlink_metadata().is_ok_and(|info| info.is_dir()) {
                let candidate =
                    releases.join(format!("{}-{}", task.facts.target_commit, task.record.id));
                let staging = super::releases::package::staging_path(&candidate)?;
                if let Err(error) = fs::remove_dir_all(staging)
                    && error.kind() != io::ErrorKind::NotFound
                {
                    return Err(error);
                }
            }
        }
        match fs::remove_file(worker) {
            Ok(()) => File::open(&self.maintenance.dir)?.sync_all(),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(error),
        }
    }
}

impl<'a> Recovery<'a> {
    pub(super) fn new(root: &'a Path, maintenance: Maintenance) -> Self {
        Self {
            root,
            install: Path::new(INSTALL),
            cli: Path::new(CLI),
            maintenance,
        }
    }

    pub(super) async fn rollback(&self, task: &mut Journal, host: &System<'_>) -> io::Result<()> {
        self.recover_task(task, true, host).await
    }
}

fn release_directory(install: &Path, binary: &Path) -> io::Result<Option<(PathBuf, PathBuf)>> {
    if binary.as_os_str().is_empty() {
        return Ok(None);
    }
    let root = fs::canonicalize(install)?;
    let release = fs::canonicalize(binary)?;
    let releases = root.join("releases");
    let invalid = || io::Error::other("版本路径不在面板发布目录中");
    let relative = release.strip_prefix(releases).map_err(|_| invalid())?;
    if relative.components().count() < 2
        || release.file_name().is_none_or(|name| name != "elysian")
        || !fs::metadata(&release)?.is_file()
    {
        return Err(invalid());
    }
    Ok(Some((
        root,
        release.parent().ok_or_else(invalid)?.to_owned(),
    )))
}

pub(super) fn activate_release(install: &Path, binary: &Path) -> io::Result<()> {
    let (root, release) = release_directory(install, binary)?.ok_or_else(super::invalid_record)?;
    replace_symlink(&release, &root.join("current"))
}

pub(super) fn replace_symlink(destination: &Path, link: &Path) -> io::Result<()> {
    let parent = link.parent().expect("link path with parent");
    let tmp = parent.join(format!(".elysian-link-{}", crate::random_id::uuid_v4()?));
    symlink(destination, &tmp)?;
    if let Err(error) = fs::rename(&tmp, link) {
        let _ = fs::remove_file(&tmp);
        return Err(error);
    }
    File::open(parent)?.sync_all()
}

pub(super) fn rollback_cli(
    install: &Path,
    cli: &Path,
    created: bool,
    original: &Path,
) -> io::Result<()> {
    if !created && original.as_os_str().is_empty() {
        return Ok(());
    }
    let info = match fs::symlink_metadata(cli) {
        Ok(info) => info,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error),
    };
    if !info.is_symlink() || fs::read_link(cli)? != install.join("current/elysian") {
        return Ok(());
    }
    if created {
        fs::remove_file(cli)?;
        File::open(cli.parent().unwrap())?.sync_all()
    } else {
        replace_symlink(original, cli)
    }
}

pub(super) fn exclusive(path: &Path, nonblocking: bool) -> io::Result<Option<Permit>> {
    let mut file = open_lock(path)?;
    let mode = if nonblocking {
        FlockArg::LockExclusiveNonblock
    } else {
        FlockArg::LockExclusive
    };
    loop {
        match Flock::lock(file, mode) {
            Ok(lock) => return Ok(Some(lock)),
            Err((next, Errno::EINTR)) => file = next,
            Err((_, Errno::EAGAIN)) if nonblocking => return Ok(None),
            Err((_, error)) => return Err(error.into()),
        }
    }
}

pub(super) fn write_durable(path: &Path, value: &impl Serialize) -> io::Result<()> {
    let mut data = serde_json::to_vec_pretty(value)?;
    data.push(b'\n');
    atomic_file::replace(path, &data).map_err(|error| match error {
        ReplaceError::BeforeRename(error) | ReplaceError::DirectorySync(error) => error,
    })
}

pub(super) fn log(maintenance: &Maintenance, id: &str, text: &str) -> io::Result<()> {
    let mut file = OpenOptions::new()
        .append(true)
        .create(true)
        .mode(0o600)
        .custom_flags((OFlag::O_NOFOLLOW | OFlag::O_NONBLOCK).bits())
        .open(maintenance.dir.join(format!("{id}.log")))?;
    let metadata = file.metadata()?;
    if !metadata.is_file() {
        return Err(io::Error::other("维护日志无效"));
    }
    let limit = (2u64 << 20).saturating_sub(metadata.len());
    let len = text.floor_char_boundary(text.len().min(limit as usize));
    file.write_all(&text.as_bytes()[..len])
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum Worker {
    Alive,
    Dead,
    Unknown,
}

fn worker_status(output: &str, success: bool) -> Worker {
    let (mut load, mut active) = (None, None);
    for line in output.trim().lines() {
        let Some((key, value)) = line.split_once('=') else {
            return Worker::Unknown;
        };
        let place = match key {
            "LoadState" => &mut load,
            "ActiveState" => &mut active,
            _ => return Worker::Unknown,
        };
        if place.replace(value).is_some() {
            return Worker::Unknown;
        }
    }
    match (load, active) {
        (Some("not-found"), Some("inactive" | "failed")) => Worker::Dead,
        (Some("loaded" | "masked"), Some("inactive" | "failed")) if success => Worker::Dead,
        (Some(load), Some("active" | "activating" | "reloading" | "deactivating"))
            if success && load != "not-found" && !load.is_empty() =>
        {
            Worker::Alive
        }
        _ => Worker::Unknown,
    }
}

pub(super) trait Host {
    async fn probe(&self, id: &str) -> Worker;
    async fn firewall(&self, ports: &[Ports], saved: &[String]) -> io::Result<()>;
    async fn service(&self, action: &str) -> io::Result<()>;
    async fn recover_execution(&self, root: &Path) -> io::Result<()>;
    async fn healthy(&self, ports: Ports, commit: &str) -> io::Result<()>;
    async fn resource(&self, stop: &resources::Stop) -> io::Result<()>;
}

pub(super) struct System<'a> {
    pub(super) socket: &'a Path,
}

pub(super) async fn probe(id: &str) -> Worker {
    let unit = format!("elysian-maintenance-{id}");
    let output = system_command::capture(
        "systemctl",
        &[
            "show",
            "--property=LoadState",
            "--property=ActiveState",
            "--",
            &unit,
        ],
        "",
        "/var/lib/elysian",
        Duration::from_secs(5),
        16 * 1024,
    )
    .await;
    output.map_or(Worker::Unknown, |result| {
        worker_status(&result.stdout, result.status.success())
    })
}

impl Host for System<'_> {
    async fn recover_execution(&self, root: &Path) -> io::Result<()> {
        crate::agent_execution::confirm_stopped(root, self.socket).await
    }

    async fn resource(&self, stop: &resources::Stop) -> io::Result<()> {
        resources::restore(self.socket, stop).await
    }
    async fn probe(&self, id: &str) -> Worker {
        probe(id).await
    }

    async fn firewall(&self, ports: &[Ports], saved: &[String]) -> io::Result<()> {
        panel_ports::restore_journal(ports, saved).await
    }

    async fn service(&self, action: &str) -> io::Result<()> {
        system_command::run(
            "systemctl",
            &[action, SERVICE],
            "",
            "/var/lib/elysian",
            Duration::from_secs(30),
            1 << 20,
        )
        .await
        .map(|_| ())
    }

    async fn healthy(&self, ports: Ports, commit: &str) -> io::Result<()> {
        let client = reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(Duration::from_secs(2))
            .build()
            .map_err(io::Error::other)?;
        let health = async {
            loop {
                let mut valid = true;
                for port in [ports.frontend_port, ports.backend_port] {
                    let url = format!("http://127.0.0.1:{port}/api/health");
                    let result = async {
                        let mut response = client.get(&url).send().await.ok()?;
                        if response.status() != reqwest::StatusCode::OK
                            || response
                                .content_length()
                                .is_some_and(|length| length > 65536)
                        {
                            return None;
                        }
                        let mut bytes = Vec::new();
                        while let Some(chunk) = response.chunk().await.ok()? {
                            if bytes.len() + chunk.len() > 65536 {
                                return None;
                            }
                            bytes.extend_from_slice(&chunk);
                        }
                        let status: Value = serde_json::from_slice(&bytes).ok()?;
                        let current = status
                            .get("ports")
                            .and_then(|value| Ports::deserialize(value).ok())?;
                        (current == ports
                            && status["ok"] == true
                            && (commit.is_empty() || status["commit"] == commit))
                            .then_some(())
                    }
                    .await;
                    valid &= result.is_some();
                }
                if valid && healthy_web(&client, ports.frontend_port).await.is_some() {
                    return;
                }
                tokio::time::sleep(Duration::from_secs(1)).await;
            }
        };
        tokio::time::timeout(Duration::from_secs(60), health)
            .await
            .map_err(|_| io::Error::other("恢复后的面板健康检查未通过"))
    }
}

async fn healthy_web(client: &reqwest::Client, port: u16) -> Option<()> {
    let site = format!("http://127.0.0.1:{port}");
    let mut response = client.get(&site).send().await.ok()?;
    if response.status() != reqwest::StatusCode::OK {
        return None;
    }
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await.ok()? {
        if bytes.len() + chunk.len() > 1 << 20 {
            return None;
        }
        bytes.extend_from_slice(&chunk);
    }
    let html = std::str::from_utf8(&bytes).ok()?;
    if !html.contains("<title>Elysian</title>") {
        return None;
    }
    let mut assets = WEB_ASSETS.captures_iter(html).take(32).peekable();
    assets.peek()?;
    for asset in assets {
        let mut response = client
            .get(format!("{site}{}", &asset[1]))
            .send()
            .await
            .ok()?;
        if response.status() != reqwest::StatusCode::OK
            || response
                .headers()
                .get(reqwest::header::CONTENT_TYPE)?
                .to_str()
                .ok()?
                .contains("text/html")
            || response
                .chunk()
                .await
                .ok()?
                .is_none_or(|chunk| chunk.is_empty())
        {
            return None;
        }
    }
    Some(())
}
