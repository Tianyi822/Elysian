use super::{Error, FILE_LIMIT, Record, Sqlite, State, TOTAL_LIMIT, TRANSFER_TIMEOUT, sibling};
use futures_util::{Stream, StreamExt, stream};
use std::{
    io,
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
};
use tokio::{
    fs,
    io::{AsyncReadExt, AsyncWriteExt},
    sync::OwnedSemaphorePermit,
};

const UPLOAD_LIMIT: u64 = 256 * 1024 * 1024;
const SQLITE_HEADER: &[u8] = b"SQLite format 3\0";

pub(crate) struct Snapshot {
    pub(crate) name: String,
    pub(crate) bytes: u64,
    file: fs::File,
    _permit: OwnedSemaphorePermit,
}

impl Snapshot {
    pub(crate) fn stream(self) -> impl Stream<Item = io::Result<Vec<u8>>> {
        stream::try_unfold(self, |mut snapshot| async move {
            let mut chunk = vec![0; 32 * 1024];
            let size = snapshot.file.read(&mut chunk).await?;
            chunk.truncate(size);
            Ok((size != 0).then_some((chunk, snapshot)))
        })
    }
}

struct UnlinkOnDrop(PathBuf);

impl Drop for UnlinkOnDrop {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

impl Sqlite {
    pub(crate) async fn import(
        &self,
        name: &str,
        body: impl Stream<Item = Result<impl AsRef<[u8]>, impl std::fmt::Display>>,
        declared: u64,
        content_type: &str,
    ) -> Result<super::Instance, Error> {
        let _write = self.writes.lock().await;
        let name = super::registry::valid_name(name)?;
        if !content_type
            .to_ascii_lowercase()
            .starts_with("application/octet-stream")
        {
            return Err(Error::new(415, "上传类型必须为 application/octet-stream"));
        }
        if declared > UPLOAD_LIMIT {
            return Err(Error::new(413, "SQLite 文件超过 256 MiB"));
        }
        let baseline = self.total_bytes().await?;
        if baseline.saturating_add(declared) > TOTAL_LIMIT {
            return Err(Error::new(413, "SQLite 托管空间超过 4 GiB"));
        }
        let mut row = self.reserve(name, "uploaded").await?;
        let result = self.store_upload(&mut row, body, baseline, declared).await;
        self.record_failure(&mut row, &result).await;
        result
    }

    async fn store_upload(
        &self,
        row: &mut Record,
        body: impl Stream<Item = Result<impl AsRef<[u8]>, impl std::fmt::Display>>,
        baseline: u64,
        declared: u64,
    ) -> Result<super::Instance, Error> {
        let path = self.path(row).await?;
        let staging = sibling(&path, ".upload");
        let mut file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&staging)
            .await?;
        let cleanup = UnlinkOnDrop(staging);
        tokio::pin!(body);
        let mut size = 0u64;
        while let Some(chunk) = body.next().await {
            let chunk = chunk.map_err(|error| Error::new(500, error.to_string()))?;
            let bytes = chunk.as_ref();
            size = size.saturating_add(bytes.len() as u64);
            if size > UPLOAD_LIMIT || baseline.saturating_add(size) > TOTAL_LIMIT {
                return Err(Error::new(413, "SQLite 上传超过空间上限"));
            }
            file.write_all(bytes).await?;
        }
        file.sync_all().await?;
        drop(file);
        if size < 100 || (declared != 0 && declared != size) {
            return Err(Error::new(400, "SQLite 文件为空或上传不完整"));
        }
        self.promote_upload(&cleanup.0, &path).await?;
        self.activate(row).await
    }

    pub(super) async fn promote_upload(&self, staging: &Path, path: &Path) -> Result<(), Error> {
        let mut file = fs::OpenOptions::new()
            .read(true)
            .custom_flags(nix::libc::O_NOFOLLOW | nix::libc::O_NONBLOCK)
            .open(staging)
            .await?;
        let info = file.metadata().await?;
        if !info.is_file() || info.nlink() != 1 || info.len() > FILE_LIMIT {
            return Err(Error::new(500, "SQLite 文件权限、类型或位置无效"));
        }
        let mut header = [0; 20];
        file.read_exact(&mut header).await?;
        if !header.starts_with(SQLITE_HEADER) {
            return Err(Error::new(400, "上传文件不是 SQLite 数据库"));
        }
        if header[18] == 2 || header[19] == 2 {
            return Err(Error::new(400, "WAL 数据库请先导出独立快照再上传"));
        }
        self.set_access(staging, &info, 0o600).await?;
        drop(file);
        self.checked_file(staging).await?;
        self.worker(staging, false, "validate", None, TRANSFER_TIMEOUT)
            .await?;
        fs::rename(staging, path).await?;
        super::sync_parent(path).await
    }

    pub(crate) async fn download(&self, id: &str) -> Result<Snapshot, Error> {
        let permit = self
            .exports
            .clone()
            .try_acquire_owned()
            .map_err(|_| Error::new(503, "SQLite 快照导出并发已达上限，请稍后重试"))?;
        let row = self.record(id).await?;
        if row.state != State::Active {
            return Err(Error::new(409, "SQLite 文件尚未就绪"));
        }
        let path = self.path(&row).await?;
        self.checked_file(&path).await?;
        let nonce = crate::random_id::uuid_v4()?;
        let target = UnlinkOnDrop(path.with_file_name(format!(".{}.{}.export", row.id, nonce)));
        let reply = self
            .worker(&path, false, "export", Some(&target.0), TRANSFER_TIMEOUT)
            .await?;
        let info = self.checked_file(&target.0).await?;
        if reply.get("bytes").and_then(serde_json::Value::as_u64) != Some(info.len()) {
            return Err(Error::unavailable());
        }
        let file = fs::OpenOptions::new()
            .read(true)
            .custom_flags(nix::libc::O_NOFOLLOW)
            .open(&target.0)
            .await?;
        let opened = file.metadata().await?;
        if (opened.dev(), opened.ino(), opened.len()) != (info.dev(), info.ino(), info.len()) {
            return Err(Error::unavailable());
        }
        fs::remove_file(&target.0).await?;
        Ok(Snapshot {
            name: row.download_name(),
            bytes: info.len(),
            file,
            _permit: permit,
        })
    }
}
