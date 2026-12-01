use super::{
    Entry, Error, Files, Parent, Protected, Result, accounts, entry, has_control, js_whitespace,
    lstat, normalize, rename_noreplace, same_node, scan,
    transfer::{PAYLOAD, Stage},
    valid_name,
};
use crate::files::downloads::Lease;
use futures_util::{Stream, StreamExt};
use hyper::body::Bytes;
use nix::{
    errno::Errno,
    fcntl::{OFlag, openat, renameat},
    sys::stat::{FileStat, Mode, SFlag, fchmod, fstat},
    unistd::{Gid, Uid, fchown, fsync},
};
use serde::Serialize;
use std::{
    collections::HashMap,
    fs::File,
    future::Future,
    io,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, Weak},
    time::Duration,
};
use time::{OffsetDateTime, format_description::well_known::Rfc3339};
use tokio::{
    io::AsyncWriteExt,
    time::{Instant, timeout_at},
};
use tokio_util::sync::CancellationToken;

pub(crate) const MAX_BYTES: u64 = 10 << 30;
const TOKEN_TTL: Duration = Duration::from_secs(10 * 60);
const TOKEN_LIMIT: usize = 128;
const CONFLICT: Error = Error::Transfer(409, "上传目标或校验已变化，请重新检查并确认");
const LENGTH_MISMATCH: &str = "上传正文长度与已检查文件大小不一致";
const CANCELLED: &str = "上传已取消";

pub(crate) struct UploadRequest {
    pub session: String,
    pub directory: String,
    pub name: String,
    pub token: String,
    pub overwrite: bool,
    pub declared_length: Option<u64>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct UploadCheck {
    state: &'static str,
    token: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    existing: Option<Entry>,
    expires_at: String,
}

#[derive(Default)]
pub(crate) struct Uploads {
    checked: Mutex<HashMap<String, Token>>,
    targets: Mutex<HashMap<PathBuf, Weak<tokio::sync::Mutex<()>>>>,
}

struct Target {
    directory: PathBuf,
    name: String,
}

struct Observed {
    resolved: PathBuf,
    parent: FileStat,
    existing: Option<FileStat>,
}

struct Token {
    session: String,
    target: Target,
    observed: Observed,
    size: u64,
    expires: Instant,
}

struct StagedUpload {
    stage: Stage,
    parent: std::os::fd::OwnedFd,
    file: File,
}

impl Files {
    pub(crate) async fn check_upload(
        &self,
        session: String,
        directory: String,
        name: String,
        size: u64,
    ) -> Result<UploadCheck> {
        let lease = self.transfers.lease(false)?;
        if size > MAX_BYTES {
            return Err(Error::Transfer(413, "单文件上传大小不能超过 10 GiB"));
        }
        let protected = self.protected.clone();
        let (target, observed) = scan(move |_| {
            let target = Target::parse(&protected, &directory, name)?;
            let parent = target.open_parent(&protected)?;
            let observed = target.observe(&parent)?;
            Ok((target, observed))
        })
        .await?;
        let existing = if let Some(stat) = observed.existing {
            let owners = accounts::owners().await.unwrap_or_default();
            Some(entry(target.name.as_ref(), &stat, &owners))
        } else {
            None
        };
        let now = Instant::now();
        let expires_at = (OffsetDateTime::now_utc() + TOKEN_TTL)
            .replace_nanosecond(0)
            .map_err(|_| Error::Internal)?
            .format(&Rfc3339)
            .map_err(|_| Error::Internal)?;
        let mut random = [0u8; 24];
        getrandom::fill(&mut random).map_err(|_| Error::Internal)?;
        let id = random
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect::<String>();
        self.transfers.publish(|| {
            if Instant::now() >= lease.deadline {
                return Err(Error::Failed(CANCELLED.into()));
            }
            self.uploads.issue(
                id.clone(),
                Token {
                    session,
                    target,
                    observed,
                    size,
                    expires: now + TOKEN_TTL,
                },
            )
        })?;
        Ok(UploadCheck {
            state: if existing.is_some() {
                "replace"
            } else {
                "create"
            },
            token: id,
            existing,
            expires_at,
        })
    }

    pub(crate) async fn upload(
        &self,
        request: UploadRequest,
        body: impl Stream<Item = io::Result<Bytes>>,
        cancel: CancellationToken,
    ) -> Result<Entry> {
        let lease = self.transfers.lease(true)?;
        let target = Target::parse(&self.protected, &request.directory, request.name)?;
        let token = self
            .uploads
            .consume(&request.token, &request.session, &target)?;
        if token.observed.existing.is_some() != request.overwrite {
            return Err(CONFLICT);
        }
        if request
            .declared_length
            .is_some_and(|length| length != token.size)
        {
            return Err(Error::Invalid(LENGTH_MISMATCH.into()));
        }

        let lock = self
            .uploads
            .lock_for(token.observed.resolved.join(&target.name));
        let _target = cancellable(&lease, &cancel, lock.lock_owned()).await?;
        let protected = self.protected.clone();
        let token = Arc::new(token);
        let prepared = token.clone();
        let setup = scan(move |_| StagedUpload::open(&protected, &prepared));
        let StagedUpload {
            stage,
            parent,
            file,
        } = cancellable(&lease, &cancel, setup).await??;
        let mut file = tokio::fs::File::from_std(file);
        let copying = write_body(&mut file, body, token.size);
        cancellable(&lease, &cancel, copying).await??;
        let file = cancellable(&lease, &cancel, file.into_std()).await?;

        let protected = self.protected.clone();
        let to_finalize = token.clone();
        let file = cancellable(
            &lease,
            &cancel,
            scan(move |_| {
                set_metadata(&file, to_finalize.observed.existing.as_ref())?;
                Ok(file)
            }),
        )
        .await??;
        let mutation = cancellable(&lease, &cancel, self.mutation.clone().lock_owned()).await?;
        let transfers = self.transfers.clone();
        let stat = scan(move |_| {
            let _mutation = mutation;
            token.verify(&protected, &parent)?;
            stage.verify()?;
            transfers.publish(|| {
                if cancel.is_cancelled() || Instant::now() >= lease.deadline {
                    return Err(Error::Failed(CANCELLED.into()));
                }
                let expected =
                    fstat(&file).map_err(|error| failure("读取上传暂存文件失败", error))?;
                let staged = lstat(&stage.fd, PAYLOAD.as_ref())
                    .map_err(|error| failure("读取上传暂存文件失败", error))?;
                if !same_version(Some(&expected), staged.as_ref()) {
                    return Err(CONFLICT);
                }
                publish(&stage, &parent, &token)
            })?;
            fsync(&parent)
                .map_err(|error| failure("上传已发布，但同步目录失败，请回读文件状态", error))?;
            let stat = fstat(&file).map_err(|error| failure("回读上传结果失败", error))?;
            if !lstat(&parent, token.target.name.as_ref())
                .map_err(|error| failure("回读上传结果失败", error))?
                .is_some_and(|current| same_node(&stat, &current))
            {
                return Err(Error::Failed(
                    "上传已发布，但目标条目在回读时发生变化".into(),
                ));
            }
            Ok((token.target.name.clone(), stat))
        })
        .await?;
        let owners = accounts::owners().await.unwrap_or_default();
        Ok(entry(stat.0.as_ref(), &stat.1, &owners))
    }
}

impl Uploads {
    fn issue(&self, id: String, token: Token) -> Result<()> {
        let mut checked = self.checked.lock().expect("upload token table");
        let now = Instant::now();
        checked.retain(|_, old| now < old.expires);
        if checked.len() >= TOKEN_LIMIT {
            return Err(Error::Transfer(429, "待处理的上传校验过多，请稍后重试"));
        }
        checked.insert(id, token);
        Ok(())
    }

    fn consume(&self, id: &str, session: &str, target: &Target) -> Result<Token> {
        let mut checked = self.checked.lock().expect("upload token table");
        if checked.get(id).is_none_or(|token| {
            token.session != session
                || token.target.directory != target.directory
                || token.target.name != target.name
        }) {
            return Err(CONFLICT);
        }
        let token = checked.remove(id).expect("matched token");
        if Instant::now() >= token.expires {
            return Err(CONFLICT);
        }
        Ok(token)
    }

    fn lock_for(&self, path: PathBuf) -> Arc<tokio::sync::Mutex<()>> {
        let mut targets = self.targets.lock().expect("upload target locks");
        targets.retain(|_, value| value.strong_count() != 0);
        let cell = targets.entry(path).or_default();
        if let Some(lock) = cell.upgrade() {
            return lock;
        }
        let lock = Arc::new(tokio::sync::Mutex::new(()));
        *cell = Arc::downgrade(&lock);
        lock
    }

    pub(crate) fn clear(&self) {
        self.checked.lock().expect("upload token table").clear();
    }
}

impl Target {
    fn parse(protected: &Protected, dir: &str, name: String) -> Result<Self> {
        let directory = normalize(dir)?;
        if has_control(&name) || !valid_name(name.trim_matches(js_whitespace)) {
            return Err(Error::Invalid(format!("无效的名称：{name}")));
        }
        let target = directory.join(&name);
        normalize(&target.to_string_lossy())?;
        check_protected(protected, &directory, &name)?;
        Ok(Self { directory, name })
    }

    fn open_parent(&self, protected: &Protected) -> Result<Parent<'_>> {
        let directory = std::fs::canonicalize(&self.directory)
            .map_err(|error| failure("读取上传目录失败", error))?;
        check_protected(protected, &directory, &self.name)?;
        let fd = crate::files::walk::open_directory(&directory)
            .map_err(|error| failure("打开上传目录失败", error))?;
        Ok(Parent {
            visible: &self.directory,
            resolved: directory,
            fd,
        })
    }

    fn observe(&self, dir: &Parent<'_>) -> Result<Observed> {
        let parent = fstat(&dir.fd).map_err(|error| failure("读取上传目录失败", error))?;
        let existing = lstat(&dir.fd, self.name.as_ref())
            .map_err(|error| failure("读取上传目标失败", error))?;
        if existing
            .as_ref()
            .is_some_and(|stat| stat.st_mode & SFlag::S_IFMT.bits() != SFlag::S_IFREG.bits())
        {
            return Err(Error::Invalid(format!(
                "同名条目为目录、符号链接或特殊文件，不能覆盖：{}",
                self.name
            )));
        }
        Ok(Observed {
            resolved: dir.resolved.clone(),
            parent,
            existing,
        })
    }
}

impl Token {
    fn verify(&self, protected: &Protected, parent: &std::os::fd::OwnedFd) -> Result<()> {
        let current = self.target.open_parent(protected).map_err(|_| CONFLICT)?;
        let observed = self.target.observe(&current).map_err(|_| CONFLICT)?;
        let original_fd = fstat(parent).map_err(|_| CONFLICT)?;
        if observed.resolved != self.observed.resolved
            || !same_node(&observed.parent, &self.observed.parent)
            || !same_node(&observed.parent, &original_fd)
            || !same_version(self.observed.existing.as_ref(), observed.existing.as_ref())
        {
            return Err(CONFLICT);
        }
        Ok(())
    }
}

impl StagedUpload {
    fn open(protected: &Protected, token: &Token) -> Result<Self> {
        let parent = token.target.open_parent(protected)?;
        token.verify(protected, &parent.fd)?;
        let stage = Stage::create_upload(&parent)?;
        let file = openat(
            &stage.fd,
            PAYLOAD,
            OFlag::O_RDWR | OFlag::O_CREAT | OFlag::O_EXCL | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC,
            Mode::S_IRUSR | Mode::S_IWUSR,
        )
        .map_err(|error| failure("创建上传暂存文件失败", error))?;
        Ok(Self {
            stage,
            parent: parent.fd,
            file: File::from(file),
        })
    }
}

async fn write_body(
    file: &mut tokio::fs::File,
    body: impl Stream<Item = io::Result<Bytes>>,
    expected: u64,
) -> Result<()> {
    let mut body = std::pin::pin!(body);
    let mut received = 0u64;
    while let Some(data) = body.next().await {
        let data = data.map_err(|error| failure("上传未完成", error))?;
        received += data.len() as u64;
        if received > expected {
            return Err(Error::Invalid(LENGTH_MISMATCH.into()));
        }
        file.write_all(&data)
            .await
            .map_err(|error| failure("上传未完成", error))?;
    }
    if received != expected {
        return Err(Error::Invalid(LENGTH_MISMATCH.into()));
    }
    file.flush()
        .await
        .map_err(|error| failure("上传未完成", error))
}

fn set_metadata(file: &File, previous: Option<&FileStat>) -> Result<()> {
    let mut mode = Mode::from_bits_truncate(0o644);
    if let Some(previous) = previous {
        mode = Mode::from_bits_truncate(previous.st_mode & 0o7777);
        let staged = fstat(file).map_err(|error| failure("读取上传暂存文件失败", error))?;
        if staged.st_uid != previous.st_uid || staged.st_gid != previous.st_gid {
            fchown(
                file,
                Some(Uid::from_raw(previous.st_uid)),
                Some(Gid::from_raw(previous.st_gid)),
            )
            .map_err(|error| failure("保留原文件属主失败", error))?;
        }
    }
    fchmod(file, mode).map_err(|error| failure("设置上传文件权限失败", error))?;
    file.sync_all()
        .map_err(|error| failure("同步上传文件失败", error))
}

fn publish(stage: &Stage, parent: &std::os::fd::OwnedFd, token: &Token) -> Result<()> {
    let name = std::ffi::OsStr::new(&token.target.name);
    let result = if token.observed.existing.is_some() {
        renameat(&stage.fd, PAYLOAD, parent, name)
    } else {
        rename_noreplace(&stage.fd, PAYLOAD.as_ref(), parent, name)
    };
    match result {
        Ok(()) => Ok(()),
        Err(Errno::EEXIST) => Err(CONFLICT),
        Err(error) => Err(failure("发布上传文件失败", error)),
    }
}

fn check_protected(protected: &Protected, dir: &Path, name: &str) -> Result<()> {
    let path = dir.join(name);
    if protected.contains(dir) || protected.contains(&path) {
        return Err(Error::Invalid(format!(
            "拒绝操作受保护路径：{}",
            path.display()
        )));
    }
    Ok(())
}

fn same_version(left: Option<&FileStat>, right: Option<&FileStat>) -> bool {
    match (left, right) {
        (None, None) => true,
        (Some(a), Some(b)) => {
            same_node(a, b)
                && a.st_size == b.st_size
                && a.st_mode == b.st_mode
                && a.st_uid == b.st_uid
                && a.st_gid == b.st_gid
                && a.st_mtime == b.st_mtime
                && a.st_mtime_nsec == b.st_mtime_nsec
                && a.st_ctime == b.st_ctime
                && a.st_ctime_nsec == b.st_ctime_nsec
        }
        _ => false,
    }
}

async fn cancellable<T>(
    lease: &Lease,
    cancel: &CancellationToken,
    operation: impl Future<Output = T>,
) -> Result<T> {
    tokio::select! {
        biased;
        _ = lease.stop.cancelled() => Err(Error::Transfer(503, "文件传输正在关闭")),
        _ = cancel.cancelled() => Err(Error::Failed(CANCELLED.into())),
        result = timeout_at(lease.deadline, operation) => result.map_err(|_| Error::Failed("上传超时".into())),
    }
}

fn failure(action: &str, error: impl std::fmt::Display) -> Error {
    Error::Failed(format!("{action}：{error}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::files::tests::Fixture;
    use futures_util::stream;
    use std::fs;

    #[tokio::test]
    async fn upload_rechecks_after_body_and_cleans_cancelled_staging() {
        let fixture = Fixture::new();
        let dir = &fixture.0;
        let path = dir.join("pending.bin");
        fs::write(&path, "old").unwrap();
        let files = Files::new(dir, dir);
        let check = |name: &str| {
            files.check_upload(
                "session".into(),
                dir.to_string_lossy().into_owned(),
                name.into(),
                3,
            )
        };
        let input = |name: &str, token, overwrite| UploadRequest {
            session: "session".into(),
            directory: dir.to_string_lossy().into_owned(),
            name: name.into(),
            token,
            overwrite,
            declared_length: None,
        };
        let checked = check("pending.bin").await.unwrap();
        let changed = path.clone();
        let body = stream::once(async move {
            fs::write(changed, "external edit").unwrap();
            Ok(Bytes::from_static(b"new"))
        });
        assert!(matches!(
            files
                .upload(
                    input("pending.bin", checked.token, true),
                    body,
                    CancellationToken::new()
                )
                .await,
            Err(Error::Transfer(409, _))
        ));
        assert_eq!(fs::read(&path).unwrap(), b"external edit");

        let checked = check("abandoned.bin").await.unwrap();
        let cancel = CancellationToken::new();
        let signal = cancel.clone();
        let body =
            stream::once(async { Ok(Bytes::from_static(b"x")) }).chain(stream::once(async move {
                signal.cancel();
                std::future::pending::<io::Result<Bytes>>().await
            }));
        let result = files
            .upload(input("abandoned.bin", checked.token, false), body, cancel)
            .await;
        assert!(matches!(result, Err(Error::Failed(message)) if message == CANCELLED));
        assert!(!dir.join("abandoned.bin").exists());
        assert!(dir.read_dir().unwrap().all(|entry| {
            !entry
                .unwrap()
                .file_name()
                .to_string_lossy()
                .starts_with(".elysian-staging-")
        }));
        files.close_transfers().await;
    }

    #[tokio::test]
    async fn upload_full_transfer_slots_leave_ticket_usable() {
        let fixture = Fixture::new();
        let dir = fixture.0.to_string_lossy().into_owned();
        let files = Files::new(&fixture.0, &fixture.0);
        let checked = files
            .check_upload("session".into(), dir.clone(), "file".into(), 0)
            .await
            .unwrap();
        let request = || UploadRequest {
            session: "session".into(),
            directory: dir.clone(),
            name: "file".into(),
            token: checked.token.clone(),
            overwrite: false,
            declared_length: Some(0),
        };
        let slots = [
            files.transfers.lease(true).unwrap(),
            files.transfers.lease(true).unwrap(),
        ];
        assert!(matches!(
            files
                .upload(request(), stream::empty(), CancellationToken::new())
                .await,
            Err(Error::Transfer(429, _))
        ));
        drop(slots);
        let entry = files
            .upload(request(), stream::empty(), CancellationToken::new())
            .await
            .unwrap();
        assert_eq!(entry.size_bytes, Some(0));
        files.close_transfers().await;
    }
}
