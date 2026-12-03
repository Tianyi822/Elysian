mod archive;
mod files;
pub mod script;
pub(crate) mod tool;

use super::{
    sessionstore::{SessionStore, UpdateError},
    state::tool_execution::FileChange,
};
use base64::{Engine, engine::general_purpose::STANDARD};
use serde::{Deserialize, Serialize};
use std::{
    fmt,
    io::{self, Read},
};
use tokio_util::sync::CancellationToken;

use files::Change;
pub use files::Store;

pub const TASK_BYTES: u64 = 128 << 20;
const GLOBAL_BYTES: u64 = 2 << 30;
const TASK_FILES: usize = 4096;
const VIEW_BYTES: u64 = 4 << 20;
const MANIFEST: &str = ".elysian-workspace.json";

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Version {
    pub task_id: String,
    pub revision: i64,
    pub base_revision: i64,
    pub bytes: u64,
    pub file_count: usize,
    pub digest: String,
}

#[derive(PartialEq, Eq)]
pub struct ApprovalPreview {
    pub(crate) task_id: String,
    pub(crate) base: Option<Version>,
    pub(crate) tool: tool::Tool,
    pub(crate) arguments: String,
}

pub struct PreparedApprovalPreview {
    pub(crate) preview: ApprovalPreview,
    pub(crate) changes: Vec<FileChange>,
}

impl Version {
    pub(crate) fn valid(&self) -> bool {
        valid_task(&self.task_id)
            && self.base_revision >= 0
            && self.revision > self.base_revision
            && self.bytes <= TASK_BYTES
            && self.file_count <= TASK_FILES
            && self.digest.len() == 64
            && self.digest.bytes().all(|b| b.is_ascii_hexdigit())
    }
}

#[derive(Clone, Debug, Serialize)]
pub(crate) struct Entry {
    path: String,
    size: u64,
    digest: String,
}

#[derive(Debug, Serialize)]
pub(crate) struct View {
    version: Version,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    files: Vec<Entry>,
    #[serde(skip_serializing_if = "str::is_empty")]
    path: String,
    #[serde(skip_serializing_if = "str::is_empty")]
    content: String,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    quarantined: bool,
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct Error {
    pub status: u16,
    pub code: &'static str,
    pub message: &'static str,
}

impl Error {
    pub(crate) const fn new(status: u16, code: &'static str, message: &'static str) -> Self {
        Self {
            status,
            code,
            message,
        }
    }

    pub(crate) fn conflict() -> Self {
        Self::new(
            409,
            "workspace-revision-conflict",
            "任务工作区已变化，请重新读取后重试",
        )
    }

    fn quota(message: &'static str) -> Self {
        Self::new(413, "workspace_quota_exceeded", message)
    }

    fn missing_file() -> Self {
        Self::new(404, "workspace_file_not_found", "工作区文件不存在")
    }

    pub(super) fn storage(error: io::Error) -> Self {
        if let Some(problem) = error
            .get_ref()
            .and_then(|error| error.downcast_ref::<Self>())
        {
            return *problem;
        }
        if error.kind() == io::ErrorKind::Interrupted {
            return Self::new(408, "workspace_canceled", "工作区操作已取消或超时");
        }
        Self::new(500, "workspace_storage_failed", "工作区存储操作失败")
    }

    fn update(error: UpdateError) -> Self {
        match error {
            UpdateError::NotCommitted(cause) => Self::storage(cause),
            UpdateError::CommitUnknown(_) => Self::new(
                503,
                "storage-commit-unconfirmed",
                "工作区保存结果尚未确认，请重新读取当前版本",
            ),
        }
    }
}

impl fmt::Display for Error {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.message)
    }
}

impl std::error::Error for Error {}

impl From<Error> for io::Error {
    fn from(error: Error) -> Self {
        Self::other(error)
    }
}

pub(crate) fn valid_task(task: &str) -> bool {
    let mut bytes = task.bytes();
    task.len() <= 128
        && bytes
            .next()
            .is_some_and(|byte| byte.is_ascii_alphanumeric())
        && bytes.all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
}

pub(super) fn validate_path(path: &str) -> io::Result<()> {
    let invalid = |message| Error::new(400, "workspace_invalid_path", message);
    if path.is_empty() || path.len() > 1024 || path.contains(['\\', ':']) || path.starts_with('/') {
        return Err(invalid("工作区文件路径无效").into());
    }
    if path.split('/').count() > 32 {
        return Err(invalid("工作区文件路径层级过深").into());
    }
    for part in path.split('/') {
        if part.len() > 255 || matches!(part, "" | "." | "..") {
            return Err(invalid("工作区文件路径包含非法路径段").into());
        }
        if part.chars().any(char::is_control) {
            return Err(invalid("工作区文件路径包含控制字符").into());
        }
    }
    if path == MANIFEST {
        return Err(Error::new(
            400,
            "workspace_reserved_path",
            "工作区路径是保留的元数据名称",
        )
        .into());
    }
    Ok(())
}

fn check_cancel(cancel: &CancellationToken) -> io::Result<()> {
    if cancel.is_cancelled() {
        return Err(io::Error::new(
            io::ErrorKind::Interrupted,
            "工作区操作已取消",
        ));
    }
    Ok(())
}

pub(crate) fn view(
    store: &dyn SessionStore,
    task: &str,
    path: &str,
    cancel: &CancellationToken,
) -> Result<View, Error> {
    let (current, quarantined) = store
        .workspace_current(task, false)
        .map_err(Error::storage)?;
    if !path.is_empty() {
        validate_path(path).map_err(Error::storage)?;
    }
    let (version, files, content) = store
        .workspace_files()
        .read(task, current.as_ref(), path, cancel)
        .map_err(Error::storage)?;
    Ok(View {
        version,
        files,
        path: path.to_owned(),
        content: STANDARD.encode(content),
        quarantined,
    })
}

impl Store {
    pub(crate) fn script_digest(
        &self,
        task: &str,
        version: Option<&Version>,
        path: &str,
        cancel: &CancellationToken,
    ) -> io::Result<Option<String>> {
        validate_path(path)?;
        let (_, files, _) = self.read(task, version, "", cancel)?;
        Ok(files
            .into_iter()
            .find(|file| file.path == path)
            .map(|file| file.digest))
    }
}

pub(crate) fn mutate(
    store: &dyn SessionStore,
    task: &str,
    expected: i64,
    path: &str,
    body: Option<&mut dyn Read>,
    cancel: &CancellationToken,
) -> Result<Version, Error> {
    let (current, _) = store
        .workspace_current(task, true)
        .map_err(Error::storage)?;
    if current.as_ref().map_or(0, |version| version.revision) != expected {
        return Err(Error::conflict());
    }
    if store.write_faulted() {
        return Err(Error::storage(io::Error::other("运行存储已暂停写入")));
    }
    validate_path(path).map_err(Error::storage)?;
    let change = match body {
        Some(body) => Change::Write(path, body),
        None => Change::Delete(path),
    };
    let version = store
        .workspace_files()
        .prepare(task, current.as_ref(), change, cancel)
        .map_err(Error::storage)?;
    let result = store.update(cancel, &mut |tx| {
        if store.write_faulted() {
            return Err(io::Error::other("运行存储已暂停写入"));
        }
        tx.commit_workspace(&version, true)
    });
    if let Err(error) = result {
        // A commit failure may leave a live pointer. Only queue cleanup when
        // a fresh transaction confirms that the task itself no longer exists.
        let _ = store.update(&CancellationToken::new(), &mut |tx| {
            tx.queue_orphan_workspace(task)
        });
        return Err(Error::update(error));
    }
    Ok(version)
}
