pub(super) mod analysis;
pub(super) mod archive;
mod git;
pub(crate) use git::Input as GitSourceInput;

use super::Error;
use crate::{
    atomic_file::atomic_write, docker::Docker, random_id::uuid_v4, task_records::Reservations,
};
use axum::body::Bytes;
use futures_util::{Stream, StreamExt};
use serde::{Deserialize, Serialize};
use std::{
    collections::HashMap,
    fs, io,
    os::unix::fs::DirBuilderExt,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};
use time::{Duration, OffsetDateTime, format_description::well_known::Rfc3339};
use tokio::io::AsyncWriteExt;
use tokio_util::sync::CancellationToken;

#[derive(Clone, Copy)]
pub(super) struct Limits {
    upload: u64,
    pub(super) expanded: u64,
    pub(super) entries: u64,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            upload: limit("ELYSIAN_DEPLOY_ARCHIVE_BYTES", 512 << 20),
            expanded: limit("ELYSIAN_DEPLOY_EXPANDED_BYTES", 2 << 30),
            entries: limit("ELYSIAN_DEPLOY_ENTRIES", 100_000),
        }
    }
}

pub(super) fn limit(key: &str, default: u64) -> u64 {
    std::env::var(key)
        .ok()
        .and_then(|value| value.parse::<i64>().ok())
        .filter(|value| *value > 0)
        .map_or(default, |value| value as u64)
}

#[derive(Clone, Copy, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum Mode {
    Source,
    Artifact,
}

impl Mode {
    pub(crate) fn parse(value: &str) -> Result<Self, Error> {
        match value {
            "" | "source" => Ok(Self::Source),
            "artifact" => Ok(Self::Artifact),
            _ => Err(Error::Invalid("请选择源码或已构建产物".into())),
        }
    }
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Source {
    id: String,
    #[serde(rename = "type")]
    kind: String,
    pub(super) mode: Mode,
    pub(super) state: String,
    name: String,
    created_at: String,
    expires_at: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub(super) git_url: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    #[serde(rename = "ref")]
    git_ref: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub(super) commit: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    fetch_container: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    fetch_image: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    error: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) report: Option<analysis::Report>,
}

impl Source {
    pub(super) fn for_agent(mut self) -> Self {
        self.git_url.clear();
        self.fetch_container.clear();
        self.fetch_image.clear();
        if !self.error.is_empty() {
            self.error = "来源准备未成功，请在网站页查看详情".into();
        }
        self
    }
}

#[derive(Clone)]
pub(crate) struct Sources {
    root: PathBuf,
    tasks: PathBuf,
    reservations: Arc<Reservations>,
    stop: CancellationToken,
    limits: Limits,
    git_jobs: Arc<Mutex<HashMap<String, git::Job>>>,
    docker: Docker,
    owner_lock: Arc<Mutex<()>>,
}

impl Sources {
    pub(super) fn new(root: &Path, docker: Docker) -> Self {
        Self {
            root: root.join("tmp/website-sources"),
            tasks: root.join("state/website-deployments"),
            reservations: Arc::default(),
            stop: CancellationToken::new(),
            limits: Limits::default(),
            git_jobs: Arc::default(),
            docker,
            owner_lock: Arc::default(),
        }
    }

    pub(crate) fn cancellation(&self) -> CancellationToken {
        self.stop.child_token()
    }

    pub(super) fn shutdown(&self) {
        self.stop.cancel();
    }

    pub(super) async fn cleanup_loop(&self, deployments: super::deployments::Ledger) {
        let mut timer = tokio::time::interval(std::time::Duration::from_secs(3600));
        timer.tick().await;
        loop {
            tokio::select! {
                () = self.stop.cancelled() => return,
                _ = timer.tick() => {
                    let ledger = deployments.clone();
                    if let Err(error) = blocking(move || ledger.cleanup()).await {
                        eprintln!("网站部署记录清理失败：{error}");
                    }
                    if let Err(error) = self.cleanup(false).await {
                        eprintln!("网站来源清理失败：{error}");
                    }
                }
            }
        }
    }

    pub(super) async fn recover(&self) -> Result<(), Error> {
        self.cleanup(true).await?;
        self.recover_git().await?;
        self.cleanup(false).await
    }

    pub(crate) async fn get(&self, id: String) -> Result<Source, Error> {
        if !valid_id(&id) {
            return Err(Error::SourceNotFound);
        }
        let service = self.clone();
        blocking(move || {
            let mut source = service.load(&id)?;
            source.fetch_container.clear();
            Ok(source)
        })
        .await
    }

    pub(super) fn reserve(&self, id: &str) -> Result<crate::task_records::Reservation<'_>, Error> {
        if !valid_id(id) {
            return Err(Error::SourceNotFound);
        }
        self.reservations
            .try_acquire(vec![id.into()])
            .ok_or_else(|| Error::Conflict("来源正在准备".into()))
    }

    pub(super) fn content(&self, id: &str) -> PathBuf {
        self.dir(id).join("content")
    }

    pub(crate) async fn delete(&self, id: String) -> Result<(), Error> {
        if !valid_id(&id) {
            return Err(Error::Invalid("来源标识无效".into()));
        }
        let job = self
            .git_jobs
            .lock()
            .expect("website Git jobs lock")
            .get(&id)
            .cloned();
        if let Some(job) = job {
            let mut done = job.done;
            job.cancel.cancel();
            let _ = done.wait_for(|done| *done).await;
        }
        let service = self.clone();
        blocking(move || {
            let _reserved = service
                .reservations
                .try_acquire(vec![id.clone()])
                .ok_or_else(|| Error::Conflict("来源正在准备".into()))?;
            if service.protected(&id)? {
                return Err(Error::Conflict("来源正在被部署任务使用".into()));
            }
            match service.load(&id) {
                Ok(source) if !source.fetch_container.is_empty() => {
                    return Err(Error::Conflict("来源容器的清理结果未确认".into()));
                }
                Ok(_) | Err(Error::SourceNotFound) => {}
                Err(error) => return Err(error),
            }
            remove_tree(&service.dir(&id)).map_err(internal)
        })
        .await
    }

    pub(crate) async fn archive<E: std::fmt::Display>(
        &self,
        name: String,
        mode: Mode,
        mut stream: impl Stream<Item = Result<Bytes, E>> + Unpin,
        cancelled: CancellationToken,
    ) -> Result<Source, Error> {
        let name = name.trim_end_matches('/');
        let name = if name.is_empty() {
            "."
        } else {
            name.rsplit('/').next().unwrap_or(name)
        };
        let mut source = self.new_source("archive", mode, name)?;
        let id = source.id.clone();
        let _reserved = self
            .reservations
            .try_acquire(vec![id.clone()])
            .ok_or_else(|| Error::Conflict("来源标识已占用".into()))?;
        let dir = self.dir(&id);
        let service = self.clone();
        let prepared_dir = dir.clone();
        let checkpoint = source.clone();
        blocking(move || service.prepare(&prepared_dir, &checkpoint)).await?;
        let uploaded = dir.join("upload");
        let content = dir.join("content");
        let result = self.receive(&uploaded, &mut stream, &cancelled).await;
        let limits = self.limits;
        let service = self.clone();
        blocking(move || {
            let extracted = result.and_then(|()| {
                archive::extract(&uploaded, &content, limits, &cancelled)
                    .map_err(|error| Error::Invalid(error.to_string()))
            });
            if let Err(error) = fs::remove_file(&uploaded)
                && error.kind() != io::ErrorKind::NotFound
            {
                eprintln!("网站上传临时文件清理失败：{error}");
            }
            if let Err(error) = extracted {
                source.state = "failed".into();
                source.error = format!("上传或解压失败：{error}");
                remove_tree(&content).map_err(internal)?;
                service.save(&source)?;
                return Err(error);
            }
            let result = analysis::analyze(&content, matches!(source.mode, Mode::Artifact));
            match result {
                Ok(report) => {
                    source.state = "ready".into();
                    source.report = Some(report);
                    service.save(&source)?;
                    Ok(source)
                }
                Err(error) => {
                    source.state = "failed".into();
                    source.error = error.to_string();
                    service.save(&source)?;
                    Err(internal(error))
                }
            }
        })
        .await
    }

    async fn receive<E: std::fmt::Display>(
        &self,
        path: &Path,
        stream: &mut (impl Stream<Item = Result<Bytes, E>> + Unpin),
        cancelled: &CancellationToken,
    ) -> Result<(), Error> {
        let mut file = tokio::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(path)
            .await
            .map_err(internal)?;
        let mut remaining = self.limits.upload;
        loop {
            let item = tokio::select! {
                () = cancelled.cancelled() => return Err(Error::Closed),
                item = stream.next() => item,
            };
            let Some(item) = item else { break };
            let bytes = item.map_err(|error| Error::Invalid(error.to_string()))?;
            remaining = remaining
                .checked_sub(bytes.len() as u64)
                .ok_or_else(|| Error::TooLarge("压缩包超过上传上限".into()))?;
            file.write_all(&bytes).await.map_err(internal)?;
        }
        file.flush().await.map_err(internal)
    }

    fn new_source(&self, kind: &str, mode: Mode, name: &str) -> Result<Source, Error> {
        let now = OffsetDateTime::now_utc()
            .replace_nanosecond(0)
            .expect("whole second");
        Ok(Source {
            id: uuid_v4().map_err(internal)?,
            kind: kind.into(),
            mode,
            state: "preparing".into(),
            name: name.into(),
            created_at: now.format(&Rfc3339).map_err(internal)?,
            expires_at: (now + Duration::hours(24))
                .format(&Rfc3339)
                .map_err(internal)?,
            git_url: String::new(),
            git_ref: String::new(),
            commit: String::new(),
            fetch_container: String::new(),
            fetch_image: String::new(),
            error: String::new(),
            report: None,
        })
    }

    fn prepare(&self, dir: &Path, source: &Source) -> Result<(), Error> {
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&self.root)
            .map_err(internal)?;
        fs::DirBuilder::new()
            .mode(0o700)
            .create(dir)
            .map_err(internal)?;
        let result = fs::DirBuilder::new()
            .mode(0o700)
            .create(dir.join("content"))
            .map_err(internal)
            .and_then(|()| self.save(source));
        if result.is_err() {
            let _ = remove_tree(dir);
        }
        result
    }

    fn dir(&self, id: &str) -> PathBuf {
        self.root.join(id)
    }

    fn save(&self, source: &Source) -> Result<(), Error> {
        let record = serde_json::to_vec(source).map_err(internal)?;
        atomic_write(&self.dir(&source.id).join("source.json"), &record).map_err(internal)
    }

    fn load(&self, id: &str) -> Result<Source, Error> {
        let body = fs::read(self.dir(id).join("source.json")).map_err(|error| {
            if error.kind() == io::ErrorKind::NotFound {
                Error::SourceNotFound
            } else {
                internal(error)
            }
        })?;
        let source: Source = serde_json::from_slice(&body).map_err(internal)?;
        if source.id != id {
            return Err(internal("网站来源记录身份不匹配"));
        }
        Ok(source)
    }

    async fn cleanup(&self, recover: bool) -> Result<(), Error> {
        let service = self.clone();
        blocking(move || {
            let now = OffsetDateTime::now_utc();
            for entry in read_dir(&service.root)
                .map_err(internal)?
                .into_iter()
                .flatten()
            {
                let entry = entry.map_err(internal)?;
                let name = entry.file_name();
                let Some(id) = name.to_str().filter(|id| valid_id(id)) else {
                    continue;
                };
                if !entry.file_type().map_err(internal)?.is_dir() {
                    continue;
                }
                let Some(_reserved) = service.reservations.try_acquire(vec![id.into()]) else {
                    continue;
                };
                let mut source = match service.load(id) {
                    Ok(source) => source,
                    Err(Error::SourceNotFound) => continue,
                    Err(error) => return Err(error),
                };
                if recover && source.state == "preparing" {
                    source.state = "interrupted".into();
                    source.error = "面板重启中断了来源准备，请重新提交".into();
                    service.save(&source)?;
                }
                if recover && source.state == "interrupted" && source.kind == "archive" {
                    let upload = entry.path().join("upload");
                    if let Err(error) = fs::remove_file(upload)
                        && error.kind() != io::ErrorKind::NotFound
                    {
                        return Err(internal(error));
                    }
                    remove_tree(&entry.path().join("content")).map_err(internal)?;
                }
                let expired = OffsetDateTime::parse(&source.expires_at, &Rfc3339)
                    .map_or(true, |expiry| expiry < now);
                if expired
                    && !(recover && source.kind == "git")
                    && source.fetch_container.is_empty()
                    && !service.protected(id)?
                {
                    remove_tree(&entry.path()).map_err(internal)?;
                }
            }
            Ok(())
        })
        .await
    }

    fn protected(&self, id: &str) -> Result<bool, Error> {
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Task {
            #[serde(default)]
            source_id: String,
            state: String,
        }
        for entry in read_dir(&self.tasks)
            .map_err(internal)?
            .into_iter()
            .flatten()
        {
            let entry = entry.map_err(internal)?;
            let path = entry.path();
            if path.extension().is_none_or(|extension| extension != "json") {
                continue;
            }
            let task: Task =
                serde_json::from_slice(&fs::read(path).map_err(internal)?).map_err(internal)?;
            if task.source_id == id
                && matches!(
                    task.state.as_str(),
                    "queued" | "building" | "publishing" | "unknown" | "awaiting-config"
                )
            {
                return Ok(true);
            }
        }
        Ok(false)
    }
}

async fn blocking<T: Send + 'static>(
    operation: impl FnOnce() -> Result<T, Error> + Send + 'static,
) -> Result<T, Error> {
    tokio::task::spawn_blocking(operation)
        .await
        .map_err(internal)?
}

fn internal(error: impl std::fmt::Display) -> Error {
    Error::Failed(error.to_string())
}

pub(super) fn valid_id(value: &str) -> bool {
    value.len() == 36
        && value
            .bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f' | b'-'))
}

fn read_dir(path: &Path) -> io::Result<Option<fs::ReadDir>> {
    match fs::read_dir(path) {
        Ok(entries) => Ok(Some(entries)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

fn remove_tree(path: &Path) -> io::Result<()> {
    match fs::remove_dir_all(path) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        result => result,
    }
}
