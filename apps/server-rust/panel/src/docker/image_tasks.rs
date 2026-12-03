use super::{
    Docker, Error, Result, Service,
    image_mutations::{PullInput, embedded_registry},
    pull_progress::{Failure, Mode, Progress},
    registry,
};
use crate::{
    maintenance::Permit,
    task_records::{self, Reference, State, hex_id},
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    collections::HashMap,
    fs::DirBuilder,
    io,
    os::unix::fs::DirBuilderExt,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::Duration,
};
use time::{OffsetDateTime, format_description::well_known::Rfc3339};
use tokio::{sync::mpsc, time::Instant};
use tokio_util::{sync::CancellationToken, task::TaskTracker};

pub(crate) const DOMAIN: &str = "docker-image-pull";
const UNKNOWN: &str = "镜像拉取结果未确认，禁止重新拉取或换源重投";

#[derive(Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Task {
    pub(crate) id: String,
    pub(crate) request_id: String,
    pub(crate) image_ref: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    registry: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub(crate) error_code: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub(crate) error_message: String,
    pub(crate) state: State,
    created_at: String,
    pub(crate) updated_at: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) progress: Option<Progress>,
    #[serde(skip_serializing_if = "Option::is_none")]
    image: Option<Value>,
}

pub(crate) fn task_id(request: &str) -> String {
    format!("{:x}", Sha256::digest(request))
}

pub(crate) fn matches(intent: &Reference, accepted: &Reference) -> bool {
    intent.domain == DOMAIN
        && accepted.domain == DOMAIN
        && hex_id(&accepted.id)
        && hex_id(&accepted.request_id)
        && accepted.id == task_id(&accepted.request_id)
        && (intent.id.is_empty() || intent.id == accepted.id)
        && (intent.request_id.is_empty() || intent.request_id == accepted.request_id)
        && (intent.target.is_empty() || intent.target == accepted.target)
        && intent.digest.is_empty()
        && accepted.digest.is_empty()
}

impl Task {
    pub(crate) fn reference(&self) -> Reference {
        Reference {
            domain: DOMAIN.into(),
            id: self.id.clone(),
            request_id: self.request_id.clone(),
            target: self.image_ref.clone(),
            digest: String::new(),
        }
    }

    pub(crate) fn logs(&self, cursor: &str, limit: Option<&Value>) -> Result<Value> {
        let entries = [
            json!({"timestamp":self.created_at, "stream":"status", "state":"accepted"}),
            json!({"timestamp":self.updated_at, "stream":"status", "state":self.state}),
        ];
        let mut page =
            task_records::log_page(&entries, cursor, limit).map_err(Error::invalid_request)?;
        page["id"] = json!(self.id);
        Ok(page)
    }
}

pub(crate) struct Request {
    image: String,
    request_id: String,
    registry: String,
    body: Value,
}

impl Request {
    pub(crate) fn parse(image: &str, request_id: &str, registry: &str) -> Result<Self> {
        fn invalid() -> Error {
            Error::invalid_request("拉取镜像需要固定名称、标签和请求标识")
        }
        let (name, tag) = image.rsplit_once(':').ok_or_else(invalid)?;
        if name.is_empty() || tag.contains('/') || !hex_id(request_id) {
            return Err(invalid());
        }
        let registry = registry.trim();
        if !registry.is_empty() && embedded_registry(name).is_some() {
            return Err(Error::invalid_request(
                "内嵌镜像源与独立 registry 参数不能同时使用",
            ));
        }
        let source = if registry.is_empty() {
            String::new()
        } else {
            let (authority, _, _) = registry::parse(registry)
                .map_err(|_| Error::invalid_request("镜像源地址格式无效或不允许"))?;
            if registry::official(registry) {
                String::new()
            } else {
                format!("https://{}", registry::canonical(authority))
            }
        };
        let mut body = json!({"name":name, "tag":tag});
        if !source.is_empty() {
            body["registry"] = json!(source);
        }
        PullInput::parse(&body).map_err(|_| Error::invalid_request("镜像名称或标签格式无效"))?;
        Ok(Self {
            image: image.into(),
            request_id: request_id.into(),
            registry: source,
            body,
        })
    }
}

#[derive(Default)]
struct Book {
    loaded: Option<HashMap<String, Task>>,
    active: HashMap<String, CancellationToken>,
    closed: bool,
}

pub(super) struct PullTasks {
    root: PathBuf,
    book: Mutex<Book>,
    workers: TaskTracker,
}

impl PullTasks {
    pub(super) fn new(root: &Path) -> Self {
        Self {
            root: root.join("state/agent-docker-tasks"),
            book: Mutex::default(),
            workers: TaskTracker::new(),
        }
    }

    fn load<'a>(&self, book: &'a mut Book) -> io::Result<&'a mut HashMap<String, Task>> {
        if book.loaded.is_none() {
            let mut tasks = HashMap::new();
            task_records::visit(&self.root, 1024 * 1024, |mut document| {
                let mut task: Task = document.decode()?;
                if !hex_id(&task.request_id)
                    || task.id != task_id(&task.request_id)
                    || !document.matches_filename(&task.id)
                    || task.image_ref.is_empty()
                {
                    return Err(io::Error::other("镜像任务记录损坏"));
                }
                if task.state == State::Running {
                    task.state = State::Unknown;
                    task.error_code = "docker-pull-interrupted".into();
                    task.error_message =
                        "面板重启中断了镜像拉取，结果未确认，禁止重新拉取或换源重投".into();
                    document.patch([
                        ("state", "unknown"),
                        ("errorCode", &task.error_code),
                        ("errorMessage", &task.error_message),
                    ])?;
                }
                tasks.insert(task.id.clone(), task);
                Ok(())
            })?;
            book.loaded = Some(tasks);
        }
        Ok(book.loaded.as_mut().expect("loaded task ledger"))
    }

    fn save(&self, task: &Task) -> io::Result<()> {
        match DirBuilder::new()
            .mode(0o700)
            .recursive(true)
            .create(&self.root)
        {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(error),
        }
        task_records::write(
            &self.root.join(format!("{}.json", task.id)),
            &serde_json::to_vec(task)?,
        )
    }

    fn submit(
        self: &Arc<Self>,
        docker: Docker,
        request: Request,
        permit: Option<Permit>,
        authorize: impl FnOnce() -> std::result::Result<(), String>,
    ) -> Result<Task> {
        let mut book = self.book.lock().unwrap();
        if book.closed {
            return Err(Error::rejected("镜像任务服务已停止"));
        }
        authorize().map_err(Error::rejected)?;
        let tasks = self.load(&mut book).map_err(storage_error)?;
        let id = task_id(&request.request_id);
        if let Some(task) = tasks.get(&id) {
            if task.request_id != request.request_id
                || task.image_ref != request.image
                || task.registry != request.registry
            {
                return Err(Error::invalid_request("请求标识已用于其他镜像"));
            }
            return Ok(task.clone());
        }
        if tasks
            .values()
            .any(|task| matches!(task.state, State::Running | State::Unknown))
        {
            return Err(Error::invalid_request(
                "已有进行中或结果未确认的镜像拉取任务",
            ));
        }
        let now = timestamp();
        let task = Task {
            id: id.clone(),
            request_id: request.request_id,
            image_ref: request.image,
            registry: request.registry,
            state: State::Running,
            error_code: String::new(),
            error_message: String::new(),
            created_at: now.clone(),
            updated_at: now,
            progress: None,
            image: None,
        };
        if let Err(error) = self.save(&task) {
            // Directory sync can fail after the record was renamed. Reopen the
            // ledger before accepting another request and preserve that receipt.
            book.loaded = None;
            return Err(storage_error(error));
        }
        tasks.insert(id.clone(), task.clone());
        let cancel = CancellationToken::new();
        book.active.insert(id.clone(), cancel.clone());
        let ledger = self.clone();
        self.workers.spawn(async move {
            let _permit = permit;
            let service = docker.service().expect("task was admitted by Docker");
            ledger.run(service, id, request.body, cancel).await;
        });
        Ok(task)
    }

    async fn run(
        self: Arc<Self>,
        service: &Service,
        id: String,
        body: Value,
        cancel: CancellationToken,
    ) {
        let (sender, mut progress) = mpsc::channel(1);
        let pull = service.pull_in_mode(&body, Some(&sender), Mode::Agent);
        tokio::pin!(pull);
        let mut last_saved = None::<Instant>;
        let result = loop {
            tokio::select! {
                biased;
                _ = cancel.cancelled() => break Err(Error::message("拉取已取消").into()),
                item = progress.recv() => {
                    if let Some(item) = item {
                        let save = last_saved.is_none_or(|last| last.elapsed() >= Duration::from_secs(1));
                        if save {
                            last_saved = Some(Instant::now());
                        }
                        let (ledger, key) = (self.clone(), id.clone());
                        let _ = tokio::task::spawn_blocking(move || ledger.record_progress(&key, item, save)).await;
                    }
                }
                result = &mut pull => break result,
            }
        };
        while let Ok(item) = progress.try_recv() {
            self.record_progress(&id, item, false);
        }
        let result = result.and_then(|image| {
            serde_json::to_value(image).map_err(|_| Error::message("镜像回执无法保存").into())
        });
        let _ = tokio::task::spawn_blocking(move || self.finish(&id, result)).await;
    }

    fn record_progress(&self, id: &str, progress: Progress, save: bool) {
        let mut book = self.book.lock().unwrap();
        if let Some(task) = book.loaded.as_mut().and_then(|tasks| tasks.get_mut(id)) {
            task.progress = Some(progress);
            task.updated_at = timestamp();
            if save {
                let _ = self.save(task);
            }
        }
    }

    fn finish(&self, id: &str, result: std::result::Result<Value, Failure>) {
        let mut book = self.book.lock().unwrap();
        book.active.remove(id);
        let Some(prior) = book.loaded.as_mut().and_then(|tasks| tasks.get_mut(id)) else {
            return;
        };
        let mut task = prior.clone();
        task.updated_at = timestamp();
        let (state, code, message) = match result {
            Ok(image) => {
                task.image = Some(image);
                (State::Succeeded, "", "")
            }
            Err(Failure::Confirmed(_)) => (
                State::Failed,
                "docker-pull-failed",
                "镜像拉取已确认失败且处理已结束，可选择其他镜像源并使用新的 requestId 重试",
            ),
            Err(Failure::Idle) => (
                State::Unknown,
                "docker-pull-idle-timeout",
                "Docker 连续 5 分钟未返回拉取数据，结果未确认，禁止重新拉取或换源重投",
            ),
            Err(Failure::Deadline) => (
                State::Unknown,
                "docker-pull-timeout",
                "镜像拉取达到 2 小时安全上限，结果未确认，禁止重新拉取或换源重投",
            ),
            Err(Failure::Unknown(_)) => (State::Unknown, "docker-pull-unknown", UNKNOWN),
        };
        task.state = state;
        task.error_code = code.into();
        task.error_message = message.into();
        if self.save(&task).is_ok() {
            *prior = task;
        }
    }

    fn find(
        &self,
        reference: &Reference,
        cancel: bool,
        authorize: impl FnOnce() -> std::result::Result<(), String>,
    ) -> Result<Option<Task>> {
        if reference.domain != DOMAIN
            || (reference.id.is_empty() && !hex_id(&reference.request_id))
            || (!reference.id.is_empty() && !hex_id(&reference.id))
        {
            return Err(Error::invalid_request("镜像任务身份无效"));
        }
        let id = if reference.id.is_empty() {
            task_id(&reference.request_id)
        } else {
            reference.id.clone()
        };
        let mut book = self.book.lock().unwrap();
        let Some(task) = self
            .load(&mut book)
            .map_err(storage_error)?
            .get(&id)
            .cloned()
        else {
            return Ok(None);
        };
        if !matches(reference, &task.reference()) {
            return Err(Error::invalid_request("镜像任务不属于授权目标"));
        }
        if cancel {
            authorize().map_err(Error::rejected)?;
            if let Some(stop) = book.active.get(&id) {
                stop.cancel();
            }
        }
        Ok(Some(task))
    }

    pub(super) async fn close(&self) {
        {
            let mut book = self.book.lock().unwrap();
            book.closed = true;
            self.workers.close();
            for token in book.active.values() {
                token.cancel();
            }
        }
        self.workers.wait().await;
    }
}

impl Docker {
    pub(crate) fn submit_pull(
        &self,
        request: Request,
        permit: Option<Permit>,
        authorize: impl FnOnce() -> std::result::Result<(), String>,
    ) -> Result<Task> {
        self.pull_tasks()?
            .submit(self.clone(), request, permit, authorize)
    }

    pub(crate) fn pull_task(
        &self,
        reference: &Reference,
        cancel: bool,
        authorize: impl FnOnce() -> std::result::Result<(), String>,
    ) -> Result<Option<Task>> {
        self.pull_tasks()?.find(reference, cancel, authorize)
    }

    fn pull_tasks(&self) -> Result<&Arc<PullTasks>> {
        self.service()
            .and_then(|service| service.pull_tasks.as_ref())
            .ok_or_else(|| Error::rejected("镜像任务服务不可用"))
    }
}

fn storage_error(_: io::Error) -> Error {
    Error::message("持久镜像任务记录不可用")
}

fn timestamp() -> String {
    OffsetDateTime::now_utc()
        .format(&Rfc3339)
        .expect("current UTC time")
}

#[cfg(test)]
mod tests;
