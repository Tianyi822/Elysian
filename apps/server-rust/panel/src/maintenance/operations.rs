use super::{
    Maintenance, Permit, Record, TaskKind, TaskState, invalid_record, open_lock, read_document,
    recovery::{Journal, Worker, exclusive, log, probe, write_durable},
    valid_id,
};
use crate::{http::Ports, system_command};
use nix::{
    errno::Errno,
    fcntl::{Flock, FlockArg, OFlag},
};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    fs::{self, File, OpenOptions},
    io::{self, Read, Seek, SeekFrom},
    os::unix::fs::{OpenOptionsExt, PermissionsExt},
    path::{Path, PathBuf},
    time::Duration,
};
use time::{OffsetDateTime, format_description::well_known::Rfc3339};

pub(super) mod update;

const UNAVAILABLE: &str = "仅支持 systemd 安装版，请先使用安装脚本完成维护能力引导";
const MAX_LOG: u64 = 2 << 20;
const LOG_PAGE: u64 = 32768;
const EMPTY_TIME: &str = "0001-01-01T00:00:00Z";

#[derive(Clone)]
pub(super) struct System {
    socket: PathBuf,
}

impl System {
    pub(super) fn new(socket: &Path) -> Self {
        Self {
            socket: socket.into(),
        }
    }

    fn available(&self) -> bool {
        cfg!(target_os = "linux")
            && nix::unistd::geteuid().is_root()
            && Path::new("/run/systemd/system").is_dir()
            && Path::new("/opt/elysian/maintenance/elysian")
                .metadata()
                .is_ok_and(|metadata| {
                    metadata.is_file() && metadata.permissions().mode() & 0o100 != 0
                })
    }
}

#[derive(Debug)]
pub(crate) enum Error {
    Invalid(&'static str),
    Missing(&'static str),
    Conflict,
    Unavailable(&'static str),
    Upstream(io::Error),
    State(io::Error),
}

impl From<io::Error> for Error {
    fn from(error: io::Error) -> Self {
        Self::State(error)
    }
}

#[derive(Default, Deserialize)]
#[serde(default, rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct Input {
    request_id: String,
    frontend_port: i64,
    backend_port: i64,
    target_commit: String,
    channel: String,
    source: String,
    release_tag: String,
    resource_plan: Option<update::Plan>,
}

impl Input {
    pub(crate) fn port_fields(&self) -> (i64, i64) {
        (self.frontend_port, self.backend_port)
    }
}

struct Row {
    document: Value,
    record: Record,
}

impl Row {
    fn read(maintenance: &Maintenance, id: &str) -> io::Result<Self> {
        if !valid_id(id) {
            return Err(invalid_record());
        }
        let (document, record) = read_document(&maintenance.dir.join(format!("{id}.json")), id)?;
        Ok(Self { document, record })
    }

    fn public(&self, dir: &Path, commit: &str) -> Value {
        let mut task = json!({
            "id": self.record.id,
            "kind": self.record.kind,
            "state": self.document["state"],
            "phase": self.text("phase"),
            "createdAt": self.record.created_at.as_deref().unwrap_or(EMPTY_TIME),
            "updatedAt": self.record.updated_at.as_deref().unwrap_or(EMPTY_TIME),
            "oldPorts": self.record.old_ports,
            "newPorts": self.record.new_ports,
            "targetCommit": self.text("targetCommit"),
            "error": self.text("error"),
        });
        for key in [
            "failedPhase",
            "updateChannel",
            "updateDelivery",
            "updateSource",
            "releaseTag",
            "workerStatus",
        ] {
            let value = self.text(key);
            if !value.is_empty() {
                task[key] = json!(value);
            }
        }
        if self.document["workerDead"] == true {
            task["workerDead"] = json!(true);
        }
        if self.document["download"].is_object() {
            let download = &self.document["download"];
            task["download"] = json!({
                "fileName": download["fileName"], "status": download["status"],
                "completedBytes": download["completedBytes"], "totalBytes": download["totalBytes"],
                "bytesPerSecond": download["bytesPerSecond"], "updatedAt": download["updatedAt"]
            });
        }
        if let Some(status) = self.cli_status(dir, commit) {
            task["cliRegistration"] = status;
        }
        task
    }

    fn text(&self, key: &str) -> &str {
        self.document[key].as_str().unwrap_or_default()
    }

    fn cli_status(&self, dir: &Path, commit: &str) -> Option<Value> {
        let status = |row: &Value, key: &str| {
            let mut value = json!({"status": row[key].as_str().unwrap_or_default()});
            if let Some(message) = row["error"].as_str().filter(|message| !message.is_empty()) {
                value["error"] = json!(message);
            }
            value
        };
        if self.record.kind != TaskKind::Update
            || self.record.state != TaskState::Succeeded
            || (commit != "unknown" && commit != self.text("targetCommit"))
        {
            return None;
        }
        if self.document["cliRegistration"].is_object() {
            return Some(status(&self.document["cliRegistration"], "status"));
        }
        let path = dir
            .join("cli-registration")
            .join(format!("{}.json", self.record.id));
        match fs::read(path) {
            Ok(raw) => Some(serde_json::from_slice::<Value>(&raw).map_or_else(
                |_| json!({"status": "failed", "error": "CLI 注册日志损坏，请检查维护目录"}),
                |row| status(&row, "state"),
            )),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                Some(json!({"status": "pending"}))
            }
            Err(_) => None,
        }
    }

    fn age(&self) -> time::Duration {
        let last = self
            .record
            .updated_at
            .as_deref()
            .and_then(|text| OffsetDateTime::parse(text, &Rfc3339).ok())
            .unwrap_or(OffsetDateTime::UNIX_EPOCH);
        OffsetDateTime::now_utc() - last
    }

    fn set_worker_status(&mut self, status: Worker) {
        self.document["workerStatus"] = json!(match status {
            Worker::Alive => "alive",
            Worker::Dead => "dead",
            Worker::Unknown => "unknown",
        });
        self.document["workerDead"] = json!(status == Worker::Dead);
    }
}

impl Maintenance {
    fn rows(&self) -> io::Result<Vec<Row>> {
        let mut rows = Vec::new();
        match fs::read_dir(&self.dir) {
            Ok(entries) => {
                for entry in entries {
                    let path = entry?.path();
                    if path.extension().is_none_or(|ext| ext != "json") {
                        continue;
                    }
                    let id = path
                        .file_stem()
                        .and_then(|name| name.to_str())
                        .ok_or_else(invalid_record)?;
                    if path
                        .file_name()
                        .is_none_or(|name| name != super::workflow_fence::FILENAME)
                    {
                        rows.push(Row::read(self, id)?);
                    }
                }
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => (),
            Err(error) => return Err(error),
        }
        rows.sort_by_key(|row| {
            std::cmp::Reverse(
                row.record
                    .created_at
                    .as_deref()
                    .and_then(|text| OffsetDateTime::parse(text, &Rfc3339).ok()),
            )
        });
        Ok(rows)
    }

    pub(crate) async fn info(
        &self,
        ports: Ports,
        commit: &str,
        build_time: &str,
        release_tag: &str,
    ) -> Result<Value, Error> {
        let mut info = self.base_info(ports, commit, build_time, release_tag);
        let available = info["available"].as_bool().unwrap_or(false);
        let mut rows = self.rows()?;
        let mut active = None;
        for row in &mut rows {
            if row.record.state.is_running() && available {
                self.supervise(row).await;
            }
            if row.record.state.needs_recovery() {
                active = Some(row.public(&self.dir, commit));
                break;
            }
        }
        info["activeTask"] = json!(active);
        info["lastTask"] = json!(rows.first().map(|row| row.public(&self.dir, commit)));
        Ok(info)
    }

    pub(crate) fn agent_info(
        &self,
        ports: Ports,
        commit: &str,
        build_time: &str,
        release_tag: &str,
    ) -> Result<Value, Error> {
        self.rows()?;
        Ok(self.base_info(ports, commit, build_time, release_tag))
    }

    fn base_info(&self, ports: Ports, commit: &str, build_time: &str, release_tag: &str) -> Value {
        let available = self.system.as_ref().is_some_and(System::available);
        let mut info = json!({
            "updateDelivery": "precompiled/v1", "resourcePreflightVersion": 1,
            "ports": ports, "commit": commit, "buildTime": build_time,
            "repository": "Tianyi822/Elysian", "available": available,
            "reason": if available { "" } else { UNAVAILABLE },
            "activeTask": null, "lastTask": null,
        });
        if !release_tag.is_empty() {
            info["releaseTag"] = json!(release_tag);
        }
        info
    }

    pub(crate) async fn by_request(&self, request: &str, commit: &str) -> Result<Value, Error> {
        if !valid_request(request) {
            return Err(Error::Invalid("提交编号无效"));
        }
        let mut row = self
            .rows()?
            .into_iter()
            .find(|row| row.text("requestId") == request)
            .ok_or(Error::Missing("维护请求尚未找到对应任务"))?;
        self.supervise(&mut row).await;
        Ok(row.public(&self.dir, commit))
    }

    pub(crate) async fn report(
        &self,
        id: &str,
        offset: &str,
        commit: &str,
    ) -> Result<Value, Error> {
        let mut row =
            Row::read(self, id).map_err(|_| Error::Missing("维护任务不存在或记录损坏"))?;
        self.supervise(&mut row).await;
        let offset = if offset.is_empty() {
            0
        } else {
            let parsed = offset
                .parse::<i64>()
                .ok()
                .and_then(|value| u64::try_from(value).ok())
                .filter(|&value| value <= MAX_LOG);
            parsed.ok_or(Error::Invalid("日志游标无效"))?
        };
        let (logs, next, more) = log_page(&self.dir.join(format!("{id}.log")), offset)?;
        Ok(json!({
            "task": row.public(&self.dir, commit),
            "logs": logs, "nextOffset": next, "hasMore": more
        }))
    }

    async fn supervise(&self, row: &mut Row) {
        if !row.record.state.is_running()
            || row.age() < time::Duration::minutes(1)
            || !self.system.as_ref().is_some_and(System::available)
        {
            return;
        }
        let status = probe(&row.record.id).await;
        row.set_worker_status(status);
        if status == Worker::Dead
            && row.age() >= time::Duration::minutes(10)
            && let Err(error) = self.settle_dead(row).await
        {
            eprintln!("维护任务监督失败：{error}");
            row.set_worker_status(Worker::Unknown);
        }
    }

    async fn settle_dead(&self, row: &mut Row) -> io::Result<()> {
        let _worker = exclusive(&self.dir.join("worker.lock"), true)?
            .ok_or_else(|| io::Error::other("维护执行锁仍在使用"))?;
        let _store = store_lock(self).await?;
        let mut fresh = Row::read(self, &row.record.id)?;
        if fresh.record.state.is_running() {
            let status = if fresh.age() >= time::Duration::minutes(10) {
                probe(&row.record.id).await
            } else {
                Worker::Unknown
            };
            fresh.set_worker_status(status);
            if status == Worker::Dead {
                let needs_recovery = fresh.document["activated"] == true
                    || fresh.document["firewallCaptured"] == true
                    || fresh.document["panelStopIntent"] == true
                        && fresh.document["panelRestored"] != true
                    || fresh.document["resourceStops"]
                        .as_array()
                        .is_some_and(|stops| stops.iter().any(|stop| stop["restored"] != true));
                let state = if needs_recovery {
                    "recovery-failed"
                } else {
                    "failed"
                };
                let cause = if needs_recovery {
                    "维护进程意外退出，原版本与配置尚未恢复"
                } else {
                    "维护进程意外退出；未进入切换阶段，配置与数据未被改动"
                };
                let id = &fresh.record.id;
                let message = format!(
                    "{cause}。可在服务器执行 journalctl -u elysian-maintenance-{id} 查看现场"
                );
                fresh.document["state"] = json!(state);
                fresh.document["phase"] = json!("finished");
                fresh.document["updatedAt"] = json!(now()?);
                fresh.document["error"] = json!(message);
                write_durable(&self.dir.join(format!("{id}.json")), &fresh.document)?;
                let _ = log(self, id, &format!("{message}\n"));
                if !needs_recovery {
                    let worker = self.dir.join(format!("{id}.worker"));
                    if fresh.text("worker") == worker.to_string_lossy() {
                        let _ = fs::remove_file(worker);
                    }
                }
                fresh = Row::read(self, id)?;
            }
        }
        *row = fresh;
        Ok(())
    }

    pub(crate) async fn submit(
        self,
        kind: &str,
        input: Input,
        ports: Ports,
        origin: &str,
        commit: &str,
    ) -> Result<Value, Error> {
        let system = self
            .system
            .as_ref()
            .filter(|system| system.available())
            .ok_or(Error::Unavailable(UNAVAILABLE))?;
        if !valid_request(&input.request_id) {
            return Err(Error::Invalid("提交编号无效"));
        }
        if kind != "update" && input.resource_plan.is_some() {
            return Err(Error::Invalid("仅更新任务接受资源停止清单"));
        }
        let selection = (kind == "update")
            .then(|| update::Selection::parse(&input.channel, &input.source))
            .transpose()?;
        if let Some(selection) = selection
            && selection.channel == super::releases::Channel::Commit
            && !input.release_tag.is_empty()
        {
            return Err(Error::Invalid("最新提交策略不能指定发版标签"));
        }
        let next = if kind == "ports" {
            let checked = |port| {
                u16::try_from(port)
                    .ok()
                    .filter(|&port| port != 0)
                    .ok_or(Error::Invalid("端口必须是 1–65535 的整数"))
            };
            let ports = Ports {
                frontend_port: checked(input.frontend_port)?,
                backend_port: checked(input.backend_port)?,
            };
            if ports.frontend_port == ports.backend_port {
                return Err(Error::Invalid("前端与后端端口不能相同"));
            }
            ports
        } else {
            ports
        };
        let _operations = self.exclusive_operations().await?;
        let _store = store_lock(&self).await?;
        let rows = self.rows()?;
        if let Some(row) = rows
            .iter()
            .find(|row| row.text("requestId") == input.request_id)
        {
            if row.text("kind") != kind
                || kind == "ports" && row.record.new_ports != next
                || row.text("targetCommit") != input.target_commit
                || !update::Plan::same_as(
                    input.resource_plan.as_ref(),
                    &row.document["resourcePlan"],
                )
                || selection.is_some_and(|selection| {
                    let recorded = row.text("updateChannel");
                    let recorded = if recorded.is_empty() {
                        "commit"
                    } else {
                        recorded
                    };
                    (recorded != selection.channel.name()
                        && !(input.channel.is_empty() && recorded == "commit"))
                        || super::releases::Source::parse(row.text("updateSource"))
                            != Some(selection.source)
                        || row.text("releaseTag") != input.release_tag
                })
            {
                return Err(Error::Invalid("提交编号已用于不同操作"));
            }
            return Ok(row.public(&self.dir, commit));
        }
        if rows.iter().any(|row| row.record.state.needs_recovery())
            || self
                .dir
                .join(super::workflow_fence::FILENAME)
                .try_exists()?
        {
            return Err(Error::Conflict);
        }
        let root = self.dir.ancestors().nth(2).ok_or_else(invalid_record)?;
        if let Some(selection) = selection {
            selection.check(root, &input, commit)?;
            selection.validate_plan(&self.dir, &input)?;
        }
        let id = crate::random_id::uuid_v4()?.replace('-', "");
        let worker = self.dir.join(format!("{id}.worker"));
        let time = now()?;
        let mut record = json!({
            "id": id, "kind": kind, "state": "queued", "phase": "checking",
            "createdAt": time, "updatedAt": time, "oldPorts": ports, "newPorts": next,
            "targetCommit": input.target_commit, "error": "", "origin": origin,
            "requestId": input.request_id, "worker": worker,
            "previousBinary": "", "candidate": "", "snapshot": "", "snapshotReady": false,
            "activated": false, "committed": false, "firewallBefore": null,
            "firewallCaptured": false, "resourceFinalizer": true
        });
        if let Some(selection) = selection {
            record["updateChannel"] = json!(selection.channel);
            record["updateSource"] = json!(selection.source);
            record["updateDelivery"] = json!(update::DELIVERY);
            record["releaseTag"] = json!(input.release_tag);
            if let Some(plan) = &input.resource_plan {
                record["resourcePlan"] = json!(plan);
            }
        }
        let copy = worker.clone();
        let path = self.dir.join(format!("{id}.json"));
        let queue = path.clone();
        tokio::task::spawn_blocking(move || {
            copy_worker(&copy)?;
            if let Err(error) = write_durable(&queue, &record) {
                if queue.try_exists().is_ok_and(|exists| !exists) {
                    let _ = fs::remove_file(&copy);
                }
                return Err(error);
            }
            Ok::<_, io::Error>(())
        })
        .await
        .map_err(io::Error::other)??;
        let mut row = Row::read(&self, &id)?;
        let home = self.dir.ancestors().nth(3).ok_or_else(invalid_record)?;
        if let Err(error) = system.dispatch(&worker, &id, home).await {
            let status = probe(&id).await;
            row.set_worker_status(status);
            if status == Worker::Dead {
                row.document["state"] = json!("failed");
                row.document["phase"] = json!("finished");
                row.document["updatedAt"] = json!(now()?);
                row.document["error"] = json!(format!("维护服务启动失败：{error}"));
            } else if status == Worker::Unknown {
                let _ = log(
                    &self,
                    &id,
                    &format!("维护服务派发结果暂未确认，保留任务等待核实：{error}\n"),
                );
            }
            if status != Worker::Alive {
                write_durable(&path, &row.document)?;
            }
            if status == Worker::Dead {
                let _ = fs::remove_file(worker);
            }
        }
        Ok(row.public(&self.dir, commit))
    }

    pub(crate) async fn retry_cli_registration(
        &self,
        id: &str,
        commit: &str,
    ) -> Result<Value, Error> {
        if !valid_id(id) {
            return Err(Error::Invalid("任务编号无效"));
        }
        self.register_committed_cli(Some(id), commit).await
    }

    pub(crate) async fn register_committed_cli(
        &self,
        retry: Option<&str>,
        commit: &str,
    ) -> Result<Value, Error> {
        if !self.system.as_ref().is_some_and(System::available) {
            return Err(Error::Invalid("仅 systemd 安装版支持 CLI 注册"));
        }
        let _operations = if retry.is_some() {
            self.exclusive_operations().await?
        } else {
            self.ensure_dir()?;
            exclusive(&self.dir.join("operations.lock"), true)?.ok_or(Error::Conflict)?
        };
        let _worker = exclusive(&self.dir.join("worker.lock"), true)?.ok_or(Error::Conflict)?;
        let rows = self.rows()?;
        if rows.iter().any(|row| row.record.state.needs_recovery()) {
            return Err(Error::Conflict);
        }
        let Some(row) = rows.into_iter().find(|row| {
            row.record.kind == TaskKind::Update
                && row.record.committed
                && row.record.state == TaskState::Succeeded
        }) else {
            return if retry.is_some() {
                Err(Error::Invalid("没有已提交的更新可补注册 CLI"))
            } else {
                Ok(Value::Null)
            };
        };
        if retry.is_some_and(|id| id != row.record.id) || row.text("targetCommit") != commit {
            return if retry.is_some() {
                Err(Error::Conflict)
            } else {
                Ok(Value::Null)
            };
        }
        if retry.is_none()
            && row.cli_status(&self.dir, commit).is_some_and(|status| {
                matches!(status["status"].as_str(), Some("succeeded" | "failed"))
            })
        {
            return Ok(Value::Null);
        }
        let id = &row.record.id;
        let mut task = Journal::read(self, id)?;
        if let Err(error) = super::cli::running_release() {
            task.document["cliRegistration"] =
                json!({"status": "failed", "error": error.to_string()});
            task.save(self)?;
        } else if let Err(error) = super::cli::register(self, &mut task).await {
            let _ = log(
                self,
                id,
                &format!("面板升级成功，CLI 注册失败：{error}；可在设置页重试\n"),
            );
        }
        Ok(Row::read(self, id)?.public(&self.dir, commit))
    }

    async fn exclusive_operations(&self) -> Result<Permit, Error> {
        self.ensure_dir()?;
        let mut file = open_lock(&self.dir.join("operations.lock"))?;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(25);
        loop {
            match Flock::lock(file, FlockArg::LockExclusiveNonblock) {
                Ok(permit) => return Ok(permit),
                Err((next, Errno::EINTR)) => file = next,
                Err((next, Errno::EAGAIN)) if tokio::time::Instant::now() < deadline => {
                    file = next;
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
                Err(_) => return Err(Error::Unavailable("面板正忙，请稍后重试")),
            }
        }
    }
}

impl System {
    async fn dispatch(&self, worker: &Path, id: &str, home: &Path) -> io::Result<()> {
        let unit = format!("--unit=elysian-maintenance-{id}");
        let worker = worker.to_str().ok_or_else(invalid_record)?;
        let home = home.to_str().ok_or_else(invalid_record)?;
        let socket = self.socket.to_str().ok_or_else(invalid_record)?;
        let finalizer = format!(
            r#"--property=ExecStopPost="{}" maintenance-finalize {id}"#,
            worker
                .replace('\\', "\\\\")
                .replace('"', "\\\"")
                .replace('%', "%%")
                .replace('$', "$$")
        );
        system_command::run(
            "systemd-run",
            &[
                &unit,
                "--collect",
                "--property=Type=exec",
                "--property=KillMode=control-group",
                "--property=TimeoutStopSec=900",
                &finalizer,
                &format!("--setenv=HOME={home}"),
                &format!("--setenv=ELYSIAN_DOCKER_SOCKET={socket}"),
                "--setenv=ELYSIAN_BARE_METAL=1",
                worker,
                "maintenance-worker",
                id,
            ],
            "",
            "/var/lib/elysian",
            Duration::from_secs(30),
            1 << 20,
        )
        .await?;
        Ok(())
    }
}

pub(super) async fn store_lock(maintenance: &Maintenance) -> io::Result<Permit> {
    let path = maintenance.dir.join("store.lock");
    tokio::task::spawn_blocking(move || Ok(exclusive(&path, false)?.expect("blocking acquisition")))
        .await?
}

pub(super) fn now() -> io::Result<String> {
    OffsetDateTime::now_utc()
        .format(&Rfc3339)
        .map_err(io::Error::other)
}

fn valid_request(id: &str) -> bool {
    (8..=80).contains(&id.len())
        && id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
}

fn copy_worker(destination: &Path) -> io::Result<()> {
    // Linux resolves this path to the running inode even if the release link changes.
    let mut source = File::open("/proc/self/exe")?;
    let mut copy = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o700)
        .open(destination)?;
    let result = io::copy(&mut source, &mut copy)
        .and_then(|_| copy.sync_all())
        .and_then(|_| File::open(destination.parent().unwrap())?.sync_all());
    if result.is_err() {
        let _ = fs::remove_file(destination);
    }
    result
}

fn log_page(path: &Path, offset: u64) -> io::Result<(String, u64, bool)> {
    let mut file = match OpenOptions::new()
        .read(true)
        .custom_flags((OFlag::O_NOFOLLOW | OFlag::O_NONBLOCK).bits())
        .open(path)
    {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return Ok((String::new(), offset, false));
        }
        Err(error) => return Err(error),
    };
    if !file.metadata()?.is_file() {
        return Err(io::Error::other("维护日志无效"));
    }
    file.seek(SeekFrom::Start(offset))?;
    let mut bytes = Vec::new();
    (&mut file).take(LOG_PAGE).read_to_end(&mut bytes)?;
    if let Some(start) = bytes
        .iter()
        .rposition(|byte| byte & 0b1100_0000 != 0b1000_0000)
    {
        let width = match bytes[start] {
            0xC2..=0xDF => 2,
            0xE0..=0xEF => 3,
            0xF0..=0xF4 => 4,
            _ => 1,
        };
        if bytes.len() - start < width {
            bytes.truncate(start);
        }
    }
    let next = offset + bytes.len() as u64;
    let more = next < file.metadata()?.len();
    Ok((String::from_utf8_lossy(&bytes).into_owned(), next, more))
}
