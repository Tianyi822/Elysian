mod registry;
mod transfer;

pub(crate) use registry::Instance;
pub(crate) use transfer::Snapshot;

use crate::sqlite_worker::process::{Options, Worker, WorkerError};
use registry::{Record, State};
use serde_json::Value;
use std::{
    io,
    os::unix::fs::{MetadataExt, PermissionsExt},
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};
use tokio::{
    fs,
    sync::{Mutex, Semaphore},
};

const FILE_LIMIT: u64 = 1024 * 1024 * 1024;
const TOTAL_LIMIT: u64 = 4 * FILE_LIMIT;
const PROBE_TIMEOUT: Duration = Duration::from_secs(15);
const TRANSFER_TIMEOUT: Duration = Duration::from_secs(60);
const SIDECARS: [&str; 4] = ["-journal", "-wal", "-shm", ".upload"];

#[derive(Debug)]
pub(crate) struct Error {
    pub(crate) status: u16,
    pub(crate) message: String,
}

impl Error {
    fn new(status: u16, message: impl Into<String>) -> Self {
        Self {
            status,
            message: message.into(),
        }
    }

    fn unavailable() -> Self {
        Self::new(500, "SQLite 管理文件不可用")
    }
}

impl From<io::Error> for Error {
    fn from(error: io::Error) -> Self {
        let Some(errno) = error.raw_os_error() else {
            return Self::new(500, error.to_string());
        };
        Self::new(500, fs_message(&crate::sqlite_worker::errno(errno)))
    }
}

impl From<WorkerError> for Error {
    fn from(error: WorkerError) -> Self {
        Self::new(
            500,
            match error.code.as_deref() {
                Some(code) => fs_message(code).into(),
                None => error.message,
            },
        )
    }
}

fn fs_message(code: &str) -> &'static str {
    match code {
        "ENOENT" => "SQLite 管理文件不存在",
        "EACCES" | "EPERM" => "SQLite 管理文件无法访问",
        "ENOTDIR" | "EISDIR" => "SQLite 管理路径类型无效",
        "ENOSPC" | "EDQUOT" => "SQLite 管理空间不足",
        "EROFS" => "SQLite 管理目录只读",
        "ELOOP" => "SQLite 管理路径嵌套超限",
        "ENAMETOOLONG" => "SQLite 管理路径超长",
        "EIO" => "SQLite 管理存储读写失败",
        "EMFILE" | "ENFILE" => "SQLite 管理文件句柄不足",
        _ => "SQLite 管理文件不可用",
    }
}

pub(crate) struct Sqlite {
    directory: PathBuf,
    registry: PathBuf,
    worker: Options,
    writes: Mutex<()>,
    exports: Arc<Semaphore>,
}

impl Sqlite {
    pub(crate) fn new(root: &Path, worker: Options) -> Self {
        Self {
            directory: root.join("data/sqlite"),
            registry: root.join("config/sqlite-databases.json"),
            worker,
            writes: Mutex::new(()),
            exports: Arc::new(Semaphore::new(2)),
        }
    }

    async fn directory(&self) -> Result<PathBuf, Error> {
        let mut builder = fs::DirBuilder::new();
        builder.recursive(true).mode(0o700);
        builder.create(&self.directory).await?;
        let directory = fs::canonicalize(&self.directory).await?;
        let metadata = fs::symlink_metadata(&directory).await?;
        if !metadata.is_dir() {
            return Err(Error::new(500, "SQLite 管理目录无效"));
        }
        self.set_access(&directory, &metadata, 0o700).await?;
        Ok(directory)
    }

    async fn set_access(
        &self,
        path: &Path,
        info: &std::fs::Metadata,
        mode: u32,
    ) -> Result<(), Error> {
        if info.mode() & 0o7777 != mode {
            fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).await?;
        }
        if let Some((uid, gid)) = self.worker.identity
            && (info.uid(), info.gid()) != (uid, gid)
        {
            let path = path.to_owned();
            tokio::task::spawn_blocking(move || {
                nix::unistd::chown(&path, Some(uid.into()), Some(gid.into()))
                    .map_err(io::Error::from)
            })
            .await
            .map_err(|_| Error::unavailable())??;
        }
        Ok(())
    }

    async fn path(&self, record: &Record) -> Result<PathBuf, Error> {
        Ok(self.directory().await?.join(format!("{}.db", record.id)))
    }

    async fn checked_file(&self, path: &Path) -> Result<std::fs::Metadata, Error> {
        let info = fs::symlink_metadata(path).await?;
        if !info.is_file()
            || info.nlink() != 1
            || info.mode() & 0o077 != 0
            || info.len() > FILE_LIMIT
            || self
                .worker
                .identity
                .is_some_and(|(uid, _)| info.uid() != uid)
            || fs::canonicalize(path).await? != path
        {
            return Err(Error::new(500, "SQLite 文件权限、类型或位置无效"));
        }
        Ok(info)
    }

    async fn worker(
        &self,
        path: &Path,
        create: bool,
        operation: &str,
        target: Option<&Path>,
        timeout: Duration,
    ) -> Result<Value, Error> {
        let worker = Worker::spawn_managed(path, create, self.worker.clone()).await?;
        let result = worker.request(operation, target, timeout).await;
        worker.close().await;
        Ok(result?)
    }

    pub(crate) async fn list(&self) -> Result<Vec<Instance>, Error> {
        let mut instances = Vec::new();
        for row in self.records().await? {
            instances.push(self.project(row).await?);
        }
        Ok(instances)
    }

    pub(crate) async fn create(&self, name: &str) -> Result<Instance, Error> {
        let _write = self.writes.lock().await;
        if self.total_bytes().await? >= TOTAL_LIMIT {
            return Err(Error::new(413, "SQLite 托管空间已达 4 GiB 上限"));
        }
        let mut row = self.reserve(registry::valid_name(name)?, "created").await?;
        let result = self.initialize(&mut row).await;
        self.record_failure(&mut row, &result).await;
        result
    }

    async fn initialize(&self, row: &mut Record) -> Result<Instance, Error> {
        let path = self.path(row).await?;
        let file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&path)
            .await?;
        self.set_access(&path, &file.metadata().await?, 0o600)
            .await?;
        drop(file);
        self.worker(&path, true, "init", None, PROBE_TIMEOUT)
            .await?;
        sync_parent(&path).await?;
        if self.total_bytes().await? > TOTAL_LIMIT {
            let _ = self.remove_files(row).await;
            return Err(Error::new(413, "SQLite 托管空间超过 4 GiB"));
        }
        self.activate(row).await
    }

    async fn activate(&self, row: &mut Record) -> Result<Instance, Error> {
        let mut active = row.clone();
        active.state = State::Active;
        active.error.clear();
        self.change(&active).await?;
        *row = active;
        self.project(row.clone()).await
    }

    async fn remove_files(&self, row: &Record) -> Result<(), Error> {
        let path = self.path(row).await?;
        let mut removed = false;
        for suffix in std::iter::once("").chain(SIDECARS) {
            let file = sibling(&path, suffix);
            let info = match fs::symlink_metadata(&file).await {
                Err(err) if err.kind() == io::ErrorKind::NotFound => continue,
                result => result?,
            };
            if !info.is_file() || info.nlink() != 1 {
                return Err(Error::new(500, "SQLite 文件类型无效，无法自动删除"));
            }
            match fs::remove_file(&file).await {
                Ok(()) => removed = true,
                Err(err) if err.kind() == io::ErrorKind::NotFound => (),
                Err(err) => return Err(err.into()),
            }
        }
        if removed {
            sync_parent(&path).await?;
        }
        Ok(())
    }

    pub(crate) async fn remove(&self, id: &str) -> Result<(), Error> {
        let _write = self.writes.lock().await;
        let mut row = self.record(id).await?;
        row.state = State::Deleting;
        self.change(&row).await?;
        let result = self.remove_files(&row).await;
        self.record_failure(&mut row, &result).await;
        result?;
        self.drop_registration(id).await
    }

    pub(crate) async fn reconcile(&self, id: &str) -> Result<Option<Instance>, Error> {
        let _write = self.writes.lock().await;
        let mut row = self.record(id).await?;
        if row.state == State::Deleting {
            self.remove_files(&row).await?;
            self.drop_registration(id).await?;
            return Ok(None);
        }
        let result = self.reconcile_file(&mut row).await;
        if result.is_err() {
            row.state = State::Pending;
            self.record_failure(&mut row, &result).await;
        }
        result.map(Some)
    }

    async fn reconcile_file(&self, row: &mut Record) -> Result<Instance, Error> {
        let path = self.path(row).await?;
        if let Err(err) = fs::symlink_metadata(&path).await {
            if err.kind() != io::ErrorKind::NotFound {
                return Err(err.into());
            }
            self.promote_upload(&sibling(&path, ".upload"), &path)
                .await?;
        }
        self.checked_file(&path).await?;
        self.worker(&path, false, "validate", None, TRANSFER_TIMEOUT)
            .await?;
        self.activate(row).await
    }

    pub(crate) async fn forget(&self, id: &str) -> Result<(), Error> {
        let _write = self.writes.lock().await;
        let row = self.record(id).await?;
        if row.state == State::Active && self.project(row.clone()).await?.status == "running" {
            return Err(Error::new(409, "必须先删除 SQLite 文件"));
        }
        self.remove_files(&row).await?;
        self.drop_registration(id).await
    }
}

fn sibling(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(suffix);
    name.into()
}

async fn sync_parent(path: &Path) -> Result<(), Error> {
    let directory = path
        .parent()
        .expect("database paths have parent directories");
    fs::File::open(directory).await?.sync_all().await?;
    Ok(())
}
