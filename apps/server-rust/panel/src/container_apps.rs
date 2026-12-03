mod agent;
mod build_archive;
mod build_plan;
mod build_records;
mod build_runner;
mod compose;
mod files;
mod registry;

use std::{
    collections::HashMap,
    io,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, Weak},
    time::SystemTime,
};
use time::{OffsetDateTime, format_description::well_known::Rfc3339};
use tokio::sync::{Mutex as AsyncMutex, OwnedMutexGuard};

pub(crate) use agent::{
    BuildIntent, TOOL_DOMAIN, agent_preview, build_matches, build_reference, build_summary,
    valid_build_id,
};
pub(crate) use build_plan::BuildInput;
pub(crate) use build_records::{active as build_active, unconfirmed as build_unconfirmed};
pub(crate) use compose::CheckResult;
pub(crate) use files::{MAX_FILE_BYTES, MAX_TEXT_BYTES};

#[derive(Debug)]
pub(crate) enum Error {
    Invalid(String),
    Missing(String),
    Conflict(String),
    TooLarge(u64),
    Storage(io::Error),
}

impl Error {
    fn missing_workspace(slug: &str) -> Self {
        Self::Missing(format!("容器工作区不存在：{slug}"))
    }

    fn missing_file(path: &str) -> Self {
        Self::Missing(format!("工作区内没有该文件：{path}"))
    }
}

impl From<io::Error> for Error {
    fn from(error: io::Error) -> Self {
        Self::Storage(error)
    }
}

impl From<crate::docker::Error> for Error {
    fn from(error: crate::docker::Error) -> Self {
        if error.status().is_client_error() {
            Self::Invalid(error.to_string())
        } else {
            io::Error::other(error).into()
        }
    }
}

impl std::fmt::Display for Error {
    fn fmt(&self, out: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Invalid(message) | Self::Missing(message) | Self::Conflict(message) => {
                out.write_str(message)
            }
            Self::TooLarge(limit) => write!(out, "超过大小上限 {} MiB", limit >> 20),
            Self::Storage(error) => error.fmt(out),
        }
    }
}

impl std::error::Error for Error {}

pub(crate) type Result<T> = std::result::Result<T, Error>;

pub(crate) struct Service {
    registry: PathBuf,
    root: PathBuf,
    builds: build_records::Ledger,
    runner: build_runner::Runner,
    records: Mutex<()>,
    locks: Mutex<HashMap<String, Weak<AsyncMutex<()>>>>,
}

impl Service {
    pub(crate) fn new(state: &Path, mount: &Path) -> Self {
        Self {
            registry: state.join("config/container-apps.json"),
            root: mount.join("elysian/apps"),
            builds: build_records::Ledger::new(state),
            runner: build_runner::Runner::new(),
            records: Mutex::new(()),
            locks: Mutex::new(HashMap::new()),
        }
    }

    pub(crate) async fn lock(&self, slug: &str) -> Result<OwnedMutexGuard<()>> {
        validate_slug(slug)?;
        let gate = {
            let mut locks = self.locks.lock().map_err(lock_error)?;
            match locks.get(slug).and_then(Weak::upgrade) {
                Some(gate) => gate,
                None => {
                    locks.retain(|_, gate| gate.strong_count() > 0);
                    let gate = Arc::new(AsyncMutex::new(()));
                    locks.insert(slug.into(), Arc::downgrade(&gate));
                    gate
                }
            }
        };
        Ok(gate.lock_owned().await)
    }

    pub(crate) async fn lock_editable(self: &Arc<Self>, slug: &str) -> Result<OwnedMutexGuard<()>> {
        let guard = self.lock(slug).await?;
        let (service, slug) = (self.clone(), slug.to_owned());
        if tokio::task::spawn_blocking(move || service.builds.blocks(&slug))
            .await
            .map_err(io::Error::other)??
        {
            return Err(Error::Conflict(
                "工作区有进行中的构建任务，请先取消或等待完成".into(),
            ));
        }
        Ok(guard)
    }

    pub(crate) fn check_compose(&self, slug: &str, path: &str) -> Result<CheckResult> {
        let (directory, path) = self.resolve_path(slug, path)?;
        let content = files::read_content(&directory, path)?;
        Ok(compose::check(&directory, path, &content.content))
    }
}

fn lock_error<T>(_: std::sync::PoisonError<T>) -> io::Error {
    io::Error::other("工作区互斥锁不可用")
}

fn validate_slug(slug: &str) -> Result<()> {
    let message = if slug.is_empty() {
        "工作区名称不能为空"
    } else if slug.len() > 64 {
        "工作区名称不得超过 64 个字符"
    } else {
        let leading = |b: u8| b.is_ascii_lowercase() || b.is_ascii_digit();
        let mut bytes = slug.bytes();
        if bytes.next().is_some_and(leading)
            && bytes.all(|b| leading(b) || matches!(b, b'_' | b'-'))
        {
            return Ok(());
        }
        "工作区名称只能由小写字母、数字、下划线和连字符组成，且以字母或数字开头"
    };
    Err(Error::Invalid(message.into()))
}

fn normalize_relative(path: &str) -> Result<&str> {
    let message = if path.is_empty() {
        "文件路径不能为空"
    } else if path.len() > 512 {
        "文件路径过长"
    } else if path.starts_with('/') {
        "文件路径必须是相对路径"
    } else if path.contains('\\') {
        "文件路径不允许反斜杠"
    } else if path.contains('\0') {
        "文件路径包含非法字符"
    } else if path.chars().any(char::is_control) {
        "文件路径包含控制字符"
    } else if path.ends_with('/') {
        "文件路径必须指向文件本身"
    } else if path.split('/').count() > 8 {
        "文件路径层级过深"
    } else {
        for segment in path.split('/') {
            let message = match segment {
                "" => "文件路径包含空路径段",
                "." | ".." => "文件路径不允许 . 与 .. 段",
                _ => continue,
            };
            return Err(Error::Invalid(message.into()));
        }
        return Ok(path);
    };
    Err(Error::Invalid(message.into()))
}

fn timestamp(time: SystemTime) -> io::Result<String> {
    OffsetDateTime::from(time)
        .replace_nanosecond(0)
        .expect("whole seconds")
        .format(&Rfc3339)
        .map_err(io::Error::other)
}
