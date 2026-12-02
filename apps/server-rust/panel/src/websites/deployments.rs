use super::{Error, registry, sources::valid_id};
use serde::Serialize;
use serde_json::{Value, json};
use std::{
    fs::{self, File},
    io::{self, Read, Seek, SeekFrom},
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};
use time::{Duration, OffsetDateTime, format_description::well_known::Rfc3339};

pub(super) mod request;

const TASK_LIMIT: u64 = 1 << 20;
const LOG_PAGE: u64 = 64 << 10;

#[derive(Clone)]
pub(super) struct Ledger {
    root: PathBuf,
    sources: PathBuf,
    logs: PathBuf,
    writes: Arc<Mutex<()>>,
}

pub(super) struct Task(Value);

#[derive(Serialize)]
pub(crate) struct LogPage {
    lines: Vec<String>,
    next: u64,
    total: u64,
}

impl Ledger {
    pub(super) fn new(root: &Path) -> Self {
        Self {
            root: root.join("state/website-deployments"),
            sources: root.join("tmp/website-sources"),
            logs: root.join("logs/website-deployments"),
            writes: Arc::default(),
        }
    }

    fn path(&self, id: &str) -> PathBuf {
        self.root.join(format!("{id}.json"))
    }

    pub(super) fn get(&self, id: &str) -> Result<Task, Error> {
        if !valid_id(id) {
            return Err(Error::DeploymentNotFound);
        }
        let bytes =
            registry::read_private(&self.path(id), TASK_LIMIT, "部署任务记录权限或格式无效")
                .map_err(|error| {
                    if error.kind() == io::ErrorKind::NotFound {
                        Error::DeploymentNotFound
                    } else {
                        storage(error)
                    }
                })?;
        let body = elysian_go_compat::repair_json(&bytes);
        let value: Value = serde_json::from_slice(&body).map_err(storage)?;
        if !value.is_object() || value["id"] != id || value["state"].as_str().is_none() {
            return Err(storage("部署任务记录身份或状态无效"));
        }
        Ok(Task(value))
    }

    pub(super) fn list(&self) -> Result<Vec<Task>, Error> {
        let entries = match fs::read_dir(&self.root) {
            Ok(entries) => entries,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(vec![]),
            Err(error) => return Err(storage(error)),
        };
        let mut tasks = Vec::new();
        for entry in entries {
            let name = entry.map_err(storage)?.file_name();
            let Some(id) = name
                .to_str()
                .and_then(|name| name.strip_suffix(".json"))
                .filter(|name| valid_id(name))
            else {
                continue;
            };
            match self.get(id) {
                Ok(task) => tasks.push(task),
                Err(Error::DeploymentNotFound) => {}
                Err(error) => return Err(error),
            }
        }
        tasks.sort_unstable_by(|a, b| a.id().cmp(b.id()));
        Ok(tasks)
    }

    pub(super) fn read_logs(&self, id: &str, offset: u64) -> Result<LogPage, Error> {
        self.get(id)?;
        let mut page = LogPage {
            lines: Vec::new(),
            next: offset,
            total: 0,
        };
        let mut log = match File::open(self.logs.join(format!("{id}.log"))) {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(page),
            Err(error) => return Err(storage(error)),
        };
        page.total = log.metadata().map_err(storage)?.len();
        page.next = offset.min(page.total);
        log.seek(SeekFrom::Start(page.next)).map_err(storage)?;
        let mut bytes = Vec::new();
        log.take(LOG_PAGE)
            .read_to_end(&mut bytes)
            .map_err(storage)?;
        page.next += bytes.len() as u64;
        for line in bytes.split_inclusive(|b| *b == b'\n') {
            page.lines.push(go_text(line));
        }
        Ok(page)
    }

    pub(super) fn update(
        &self,
        id: &str,
        apply: impl FnOnce(&mut Task) -> bool,
    ) -> Result<(), Error> {
        let _write = self
            .writes
            .lock()
            .map_err(|_| storage("部署任务账本不可用"))?;
        let mut task = self.get(id)?;
        if apply(&mut task) {
            task.set("updatedAt", timestamp());
            self.store(&task)?;
        }
        Ok(())
    }

    pub(super) fn accept(&self, task: Task) -> Result<(Task, bool), Error> {
        let _write = self
            .writes
            .lock()
            .map_err(|_| storage("部署任务账本不可用"))?;
        let tasks = self.list()?;
        for existing in &tasks {
            if let Some(matched) = existing.match_request(task.request_id(), task.digest())? {
                return Ok((matched, false));
            }
        }
        for existing in tasks {
            if existing.id() == task.id() {
                return Err(storage("部署任务标识已占用"));
            }
            if (existing.active() || existing.unsettled() || existing.state() == "awaiting-config")
                && (if task.project_id().is_empty() {
                    existing.value("name") == task.value("name")
                } else {
                    existing.project_id() == task.project_id()
                })
            {
                return Err(Error::Conflict("项目已有部署任务".into()));
            }
        }
        self.store(&task)?;
        Ok((task, true))
    }

    fn store(&self, task: &Task) -> Result<(), Error> {
        let bytes = serde_json::to_vec(&task.0).map_err(storage)?;
        if bytes.len() as u64 > TASK_LIMIT {
            return Err(storage("部署任务记录超过大小限制"));
        }
        crate::task_records::write(&self.path(task.id()), &bytes).map_err(storage)
    }

    pub(super) fn retry(&self, request_id: &str, digest: &str) -> Result<Option<Task>, Error> {
        for task in self.list()? {
            if let Some(matched) = task.match_request(request_id, digest)? {
                return Ok(Some(matched));
            }
        }
        Ok(None)
    }

    pub(super) fn resume(&self, id: &str, config: request::Config) -> Result<Task, Error> {
        let _write = self
            .writes
            .lock()
            .map_err(|_| storage("部署任务账本不可用"))?;
        let mut task = self.get(id)?;
        if task.state() != "awaiting-config" || task.unsettled() {
            return Err(Error::Conflict("任务没有等待补充配置".into()));
        }
        let config = serde_json::to_value(config).map_err(storage)?;
        task.0["config"] = config.clone();
        task.0["input"]["config"] = config;
        task.set("state", "queued");
        task.clear("error");
        task.set("updatedAt", timestamp());
        self.store(&task)?;
        Ok(task)
    }

    pub(super) fn work(&self, id: &str) -> PathBuf {
        self.sources.join(format!("{id}-output"))
    }

    pub(super) fn append_log(&self, id: &str, bytes: &[u8]) -> Result<(), Error> {
        use std::io::Write;
        self.log_file(id)?.write_all(bytes).map_err(storage)
    }

    pub(super) fn log_file(&self, id: &str) -> Result<File, Error> {
        use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&self.logs)
            .map_err(storage)?;
        fs::OpenOptions::new()
            .append(true)
            .create(true)
            .mode(0o600)
            .custom_flags(nix::fcntl::OFlag::O_NOFOLLOW.bits())
            .open(self.logs.join(format!("{id}.log")))
            .map_err(storage)
    }

    pub(super) fn cancel_waiting(&self, id: &str) -> Result<(), Error> {
        let mut cancelled = false;
        self.update(id, |task| {
            if task.state() == "awaiting-config" && !task.unsettled() {
                task.set("state", "cancelled");
                task.set("stage", "已取消");
                cancelled = true;
            }
            cancelled
        })?;
        if cancelled {
            self.remove_work(id)?;
        }
        Ok(())
    }

    pub(super) fn cleanup(&self) -> Result<(), Error> {
        let now = OffsetDateTime::now_utc();
        for task in self.list()? {
            let id = task.id();
            if task.state() == "awaiting-config"
                && valid_id(task.source_id())
                && self.source_expired(task.source_id(), now)?
            {
                let mut expired = false;
                self.update(id, |latest| {
                    if latest.state() == "awaiting-config" && !latest.unsettled() {
                        latest.set("state", "failed");
                        latest.set("stage", "来源保留期已到期");
                        latest.set("error", "临时来源保留 24 小时，请重新上传或拉取");
                        expired = true;
                    }
                    expired
                })?;
                if expired {
                    self.remove_work(id)?;
                }
            }
            let _write = self
                .writes
                .lock()
                .map_err(|_| storage("部署任务账本不可用"))?;
            let task = self.get(id)?;
            let old = parse_time(&task.0["createdAt"])
                .is_none_or(|created| created + Duration::days(30) < now);
            if old && !task.active() && task.state() != "awaiting-config" && !task.unsettled() {
                self.remove_work(id)?;
                missing_ok(fs::remove_file(self.logs.join(format!("{id}.log"))))
                    .map_err(storage)?;
                missing_ok(fs::remove_file(self.path(id))).map_err(storage)?;
            }
        }
        Ok(())
    }

    fn source_expired(&self, id: &str, now: OffsetDateTime) -> Result<bool, Error> {
        let path = self.sources.join(id).join("source.json");
        let bytes = match fs::read(path) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(true),
            Err(error) => return Err(storage(error)),
        };
        let source: Value = serde_json::from_slice(&bytes).map_err(storage)?;
        Ok(parse_time(&source["expiresAt"]).is_none_or(|expires| expires < now))
    }

    pub(super) fn remove_work(&self, id: &str) -> Result<(), Error> {
        missing_ok(fs::remove_dir_all(self.work(id))).map_err(storage)
    }

    pub(super) fn owner(&self) -> Result<String, Error> {
        let data = registry::read_private(&self.root.join("owner-id"), 128, "部署容器归属记录无效")
            .map_err(storage)?;
        let owner = std::str::from_utf8(&data).map_err(storage)?.trim();
        if valid_id(owner) {
            Ok(owner.into())
        } else {
            Err(storage("部署容器归属记录无效"))
        }
    }

    pub(super) fn patch_recovery(
        &self,
        id: &str,
        pending: bool,
        build: &str,
        aux: Vec<String>,
        problems: &[String],
    ) -> Result<(), Error> {
        self.update(id, |task| {
            if !pending {
                task.clear("pending");
                task.clear("previous");
            }
            if build.is_empty() {
                task.clear("buildContainer");
            }
            if aux.is_empty() {
                task.clear("auxContainers");
            } else {
                task.set("auxContainers", aux);
            }
            let mut error = "任务因面板重启中断，未自动重新发布".to_owned();
            for reason in problems {
                error.push('；');
                error.push_str(reason);
            }
            task.set("error", error);
            if task.unsettled() {
                task.set("state", "unknown");
                task.set("stage", "清理或恢复结果未确认");
            } else {
                task.set("state", "interrupted");
                task.set("stage", "面板重启中断");
            }
            true
        })
    }

    pub(super) fn list_with_status(
        &self,
        id: Option<&str>,
        projects: &[registry::Record],
    ) -> Result<Value, Error> {
        if let Some(id) = id {
            return Ok(self.get(id)?.with_status(projects));
        }
        Ok(Value::Array(
            self.list()?
                .into_iter()
                .map(|task| task.with_status(projects))
                .collect(),
        ))
    }

    pub(super) fn blocks_project(&self, id: &str) -> Result<bool, Error> {
        Ok(self.list()?.iter().any(|task| {
            (task.active() || task.unsettled())
                && (task.0["projectId"] == id || task.0["pending"]["id"] == id)
        }))
    }
}

impl Task {
    pub(super) fn new(value: Value) -> Self {
        Self(value)
    }

    pub(super) fn value(&self, key: &str) -> &Value {
        &self.0[key]
    }

    pub(super) fn text(&self, key: &str) -> &str {
        self.value(key).as_str().unwrap_or_default()
    }

    pub(super) fn project_id(&self) -> &str {
        self.text("projectId")
    }

    pub(super) fn request_id(&self) -> &str {
        self.0["input"]["requestId"].as_str().unwrap_or_default()
    }

    pub(super) fn agent_target(&self) -> &str {
        self.0["input"]["projectId"]
            .as_str()
            .filter(|id| !id.is_empty())
            .unwrap_or_else(|| self.text("name"))
    }

    pub(super) fn digest(&self) -> &str {
        self.text("requestDigest")
    }

    fn match_request(&self, id: &str, digest: &str) -> Result<Option<Self>, Error> {
        if id.is_empty() || self.request_id() != id {
            return Ok(None);
        }
        if self.digest().is_empty() || self.digest() != digest {
            return Err(Error::Invalid("请求标识已用于其他部署".into()));
        }
        Ok(Some(Self(self.0.clone())))
    }

    pub(super) fn into_value(self) -> Value {
        self.0
    }
    pub(super) fn id(&self) -> &str {
        self.0["id"].as_str().expect("validated task")
    }
    pub(super) fn source_id(&self) -> &str {
        self.0["sourceId"].as_str().unwrap_or_default()
    }
    pub(super) fn state(&self) -> &str {
        self.0["state"].as_str().expect("validated state")
    }
    pub(super) fn active(&self) -> bool {
        active(self.state())
    }
    pub(super) fn unsettled(&self) -> bool {
        self.pending() || !self.build().is_empty() || !self.aux().is_empty()
    }
    pub(super) fn pending(&self) -> bool {
        !self.0["pending"].is_null()
    }
    pub(super) fn build(&self) -> &str {
        self.0["buildContainer"].as_str().unwrap_or_default()
    }
    pub(super) fn aux(&self) -> &[Value] {
        self.0["auxContainers"]
            .as_array()
            .map_or(&[], Vec::as_slice)
    }
    pub(super) fn checkpoint(
        &self,
    ) -> Result<(registry::Record, Option<registry::Record>, bool), Error> {
        let next = serde_json::from_value(self.0["pending"].clone()).map_err(storage)?;
        let previous = serde_json::from_value(self.0["previous"].clone()).map_err(storage)?;
        Ok((next, previous, self.0["previousRunning"] == true))
    }

    pub(super) fn set(&mut self, key: &str, value: impl Serialize) {
        self.0[key] = json!(value);
    }
    pub(super) fn clear(&mut self, key: &str) {
        self.0.as_object_mut().expect("validated task").remove(key);
    }

    fn with_status(mut self, projects: &[registry::Record]) -> Value {
        let id = self.0["projectId"].as_str().unwrap_or_default();
        let status = if !id.is_empty() && projects.iter().any(|row| row.id == id) {
            "present"
        } else if !id.is_empty()
            && (!self.0["release"].is_null()
                || !self.0["previous"].is_null()
                || self.0["input"]["projectId"]
                    .as_str()
                    .is_some_and(|id| !id.is_empty())
                || self.state() == "succeeded")
        {
            "deleted"
        } else {
            "not-created"
        };
        self.set("projectStatus", status);
        self.0
    }
}

pub(super) fn active(state: &str) -> bool {
    matches!(state, "queued" | "building" | "publishing" | "unknown")
}

fn go_text(mut bytes: &[u8]) -> String {
    let mut text = String::new();
    while !bytes.is_empty() {
        match std::str::from_utf8(bytes) {
            Ok(remainder) => {
                text.push_str(remainder);
                break;
            }
            Err(error) => {
                let start = error.valid_up_to();
                text.push_str(std::str::from_utf8(&bytes[..start]).expect("valid UTF-8 prefix"));
                text.push('\u{FFFD}');
                bytes = &bytes[start + 1..];
            }
        }
    }
    text
}

pub(super) fn timestamp() -> String {
    OffsetDateTime::now_utc()
        .replace_nanosecond(0)
        .expect("seconds")
        .format(&Rfc3339)
        .expect("UTC timestamp")
}

fn parse_time(value: &Value) -> Option<OffsetDateTime> {
    OffsetDateTime::parse(value.as_str()?, &Rfc3339).ok()
}

fn missing_ok(result: io::Result<()>) -> io::Result<()> {
    match result {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        result => result,
    }
}

fn storage(error: impl std::fmt::Display) -> Error {
    Error::Failed(error.to_string())
}
