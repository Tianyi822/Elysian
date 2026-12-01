mod archive;

use super::{Error, Result, missing, normalize, virtual_path, walk::open_directory};
use archive::{ArchiveDir, Budget, TOTAL_ARCHIVE_LIMIT};
use elysian_go_compat::repair_utf8;
use futures_util::{Stream, stream};
use nix::{
    fcntl::{OFlag, openat},
    sys::stat::Mode,
};
use serde::Serialize;
use std::{
    collections::HashMap,
    fs::{self, File, Metadata},
    io,
    os::unix::{ffi::OsStrExt, fs::MetadataExt},
    path::Path,
    sync::{Arc, Mutex, atomic::AtomicU64},
    time::Duration,
};
use time::{OffsetDateTime, format_description::well_known::Rfc3339};
use tokio::{
    io::AsyncReadExt,
    sync::{OwnedSemaphorePermit, Semaphore},
    time::{Instant, timeout, timeout_at},
};
use tokio_util::{
    sync::CancellationToken,
    task::{TaskTracker, task_tracker::TaskTrackerToken},
};

const TTL: Duration = Duration::from_secs(10 * 60);
const PREPARE_TIMEOUT: Duration = Duration::from_secs(30 * 60);
const TRANSFER_TIMEOUT: Duration = Duration::from_secs(2 * 60 * 60);
const CHUNK: usize = 64 * 1024;
const STOPPING: Error = Error::Transfer(503, "文件传输正在关闭");
const PREPARE_CHANGED: Error = Error::Transfer(409, "下载路径在准备期间发生变化，请重试");

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Ticket {
    id: String,
    name: String,
    size_bytes: u64,
    expires_at: String,
}

struct Prepared {
    ticket: Ticket,
    session: String,
    expiration: Instant,
    payload: Payload,
    _pending: OwnedSemaphorePermit,
}

struct Payload {
    file: File,
    original: Option<Metadata>,
    budget: Option<Budget>,
    size: u64,
    name: String,
}

#[derive(Clone)]
pub(crate) struct Transfers(Arc<State>);

struct State {
    prepared: Mutex<HashMap<String, Prepared>>,
    ready_slots: Arc<Semaphore>,
    transfer_slots: Arc<Semaphore>,
    packing: Semaphore,
    archive_dir: io::Result<ArchiveDir>,
    archive_bytes: Arc<AtomicU64>,
    stop: CancellationToken,
    tasks: TaskTracker,
}

pub(crate) struct Download {
    pub ticket: Ticket,
    pub archive: bool,
    body: DownloadBody,
}

struct DownloadBody {
    file: tokio::fs::File,
    remaining: u64,
    _budget: Option<Budget>,
    lease: Lease,
}

pub(super) struct Lease {
    pub(super) stop: CancellationToken,
    pub(super) deadline: Instant,
    _slot: Option<OwnedSemaphorePermit>,
    _task: TaskTrackerToken,
}

impl Transfers {
    pub(crate) fn new(root: &Path) -> Self {
        let state = Arc::new(State {
            prepared: Mutex::new(HashMap::new()),
            ready_slots: Arc::new(Semaphore::new(8)),
            transfer_slots: Arc::new(Semaphore::new(2)),
            packing: Semaphore::new(1),
            archive_dir: ArchiveDir::open(&root.join("tmp/files-downloads")),
            archive_bytes: Arc::new(AtomicU64::new(0)),
            stop: CancellationToken::new(),
            tasks: TaskTracker::new(),
        });
        let weak = Arc::downgrade(&state);
        let stop = state.stop.clone();
        state.tasks.spawn(async move {
            let mut interval = tokio::time::interval(Duration::from_secs(60));
            loop {
                tokio::select! {
                    _ = stop.cancelled() => return,
                    _ = interval.tick() => {
                        let Some(state) = weak.upgrade() else { return };
                        expire(&mut state.prepared.lock().expect("download table"));
                    }
                }
            }
        });
        Self(state)
    }

    pub(crate) async fn prepare(&self, session: String, path: String) -> Result<Ticket> {
        let (pending, task, cancel) = {
            let mut prepared = self.0.prepared.lock().expect("download table");
            if self.0.stop.is_cancelled() {
                return Err(STOPPING);
            }
            expire(&mut prepared);
            let pending = self
                .0
                .ready_slots
                .clone()
                .try_acquire_owned()
                .map_err(|_| Error::Transfer(429, "待下载文件已达上限，请完成已有下载后重试"))?;
            (pending, self.0.tasks.token(), self.0.stop.child_token())
        };
        let _cancel = cancel.clone().drop_guard();
        let state = self.0.clone();
        timeout(
            PREPARE_TIMEOUT,
            tokio::task::spawn_blocking(move || {
                let _task = task;
                let payload = state.open_payload(&path, &cancel)?;
                let expires_at = (OffsetDateTime::now_utc() + TTL)
                    .replace_nanosecond(0)
                    .map_err(|_| Error::Internal)?
                    .format(&Rfc3339)
                    .map_err(|_| Error::Internal)?;
                let mut raw = [0; 24];
                getrandom::fill(&mut raw).map_err(|_| Error::Internal)?;
                let id = raw
                    .iter()
                    .map(|byte| format!("{byte:02x}"))
                    .collect::<String>();
                let ticket = Ticket {
                    id: id.clone(),
                    name: payload.name.clone(),
                    size_bytes: payload.size,
                    expires_at,
                };
                let mut prepared = state.prepared.lock().expect("download table");
                if cancel.is_cancelled() {
                    return Err(Error::Failed("下载准备已取消".into()));
                }
                prepared.insert(
                    id,
                    Prepared {
                        ticket: ticket.clone(),
                        payload,
                        session,
                        _pending: pending,
                        expiration: Instant::now() + TTL,
                    },
                );
                Ok(ticket)
            }),
        )
        .await
        .map_err(|_| Error::Failed("下载准备已取消".into()))?
        .map_err(|_| Error::Internal)?
    }

    pub(crate) async fn claim(&self, id: &str, session: &str) -> Result<Download> {
        let lease = self.lease(true)?;
        let prepared = {
            let mut table = self.0.prepared.lock().expect("download table");
            if self.0.stop.is_cancelled() {
                return Err(STOPPING);
            }
            expire(&mut table);
            if table
                .get(id)
                .is_none_or(|prepared| prepared.session != session)
            {
                return Err(Error::Transfer(404, "下载链接无效或已过期，请重新下载"));
            }
            table.remove(id).expect("verified ticket")
        };
        let Prepared {
            ticket, payload, ..
        } = prepared;
        let file = tokio::fs::File::from_std(payload.file);
        let archive = payload.original.is_none();
        if let Some(original) = payload.original {
            let changed = Error::Transfer(409, "文件在下载准备后发生变化，请重新下载");
            let current = file.metadata().await.map_err(|_| changed)?;
            if !unchanged(&original, &current) {
                return Err(Error::Transfer(409, "文件在下载准备后发生变化，请重新下载"));
            }
        }
        Ok(Download {
            ticket,
            archive,
            body: DownloadBody {
                file,
                remaining: payload.size,
                _budget: payload.budget,
                lease,
            },
        })
    }

    pub(super) fn lease(&self, reserve_slot: bool) -> Result<Lease> {
        let _lock = self.0.prepared.lock().expect("transfer lifecycle");
        if self.0.stop.is_cancelled() {
            return Err(STOPPING);
        }
        let slot = if reserve_slot {
            Some(
                self.0
                    .transfer_slots
                    .clone()
                    .try_acquire_owned()
                    .map_err(|_| Error::Transfer(429, "已有两个文件正在传输，请稍后重试"))?,
            )
        } else {
            None
        };
        Ok(Lease {
            stop: self.0.stop.clone(),
            deadline: Instant::now() + TRANSFER_TIMEOUT,
            _slot: slot,
            _task: self.0.tasks.token(),
        })
    }

    pub(super) fn publish<T>(&self, operation: impl FnOnce() -> Result<T>) -> Result<T> {
        let _lock = self.0.prepared.lock().expect("transfer lifecycle");
        if self.0.stop.is_cancelled() {
            return Err(STOPPING);
        }
        operation()
    }

    pub(crate) async fn close(&self) {
        {
            let mut prepared = self.0.prepared.lock().expect("download table");
            self.0.stop.cancel();
            prepared.clear();
            self.0.tasks.close();
        }
        self.0.tasks.wait().await;
    }
}

impl Drop for State {
    fn drop(&mut self) {
        self.stop.cancel();
    }
}

impl State {
    fn open_payload(&self, input: &str, cancel: &CancellationToken) -> Result<Payload> {
        let path = normalize(input)?;
        let name = path
            .file_name()
            .ok_or_else(|| Error::Invalid("根目录不能下载".into()))?;
        let resolved = fs::canonicalize(&path).map_err(|error| {
            if error
                .raw_os_error()
                .map(nix::errno::Errno::from_raw)
                .is_some_and(missing)
            {
                Error::Invalid(format!("下载路径不存在：{}", path.display()))
            } else {
                Error::Failed(format!("无法读取下载路径：{error}"))
            }
        })?;
        if virtual_path(&path) || virtual_path(&resolved) {
            return Err(Error::Invalid("拒绝下载系统虚拟目录或文件".into()));
        }
        let parent = resolved
            .parent()
            .ok_or_else(|| Error::Invalid("根目录不能下载".into()))?;
        let initial = fs::symlink_metadata(&resolved)
            .map_err(|error| Error::Failed(format!("无法读取下载路径：{error}")))?;
        if !initial.is_file() && !initial.is_dir() {
            return Err(Error::Invalid(
                "只能下载普通文件或目录，不能下载设备、管道或套接字".into(),
            ));
        }
        let parent = open_directory(parent)
            .map_err(|error| Error::Failed(format!("无法打开下载文件：{error}")))?;
        let flags = OFlag::O_RDONLY | OFlag::O_CLOEXEC | OFlag::O_NOFOLLOW | OFlag::O_NONBLOCK;
        let file = File::from(
            openat(
                &parent,
                resolved.file_name().expect("non-root path"),
                flags,
                Mode::empty(),
            )
            .map_err(|error| Error::Failed(format!("无法打开下载文件：{error}")))?,
        );
        let actual = file.metadata().map_err(|_| Error::Internal)?;
        if !same_file(&initial, &actual) {
            return Err(PREPARE_CHANGED);
        }
        let name_text = repair_utf8(name.as_bytes());
        if actual.is_file() {
            return Ok(Payload {
                file,
                name: name_text,
                size: actual.len(),
                original: Some(actual),
                budget: None,
            });
        }
        let _packing = self
            .packing
            .try_acquire()
            .map_err(|_| Error::Transfer(429, "已有目录正在打包，请稍后重试"))?;
        let dir = self
            .archive_dir
            .as_ref()
            .map_err(|error| Error::Failed(format!("无法准备下载临时目录：{error}")))?;
        let budget = Budget::new(self.archive_bytes.clone(), TOTAL_ARCHIVE_LIMIT);
        let (file, budget) = dir.pack(&file, &actual, &resolved, name, cancel, budget)?;
        Ok(Payload {
            file,
            name: format!("{name_text}.tar.gz"),
            size: budget.used(),
            original: None,
            budget: Some(budget),
        })
    }
}

impl Ticket {
    pub(crate) fn name(&self) -> &str {
        &self.name
    }
    pub(crate) fn size(&self) -> u64 {
        self.size_bytes
    }
}

impl Download {
    pub(crate) fn stream(self) -> impl Stream<Item = io::Result<Vec<u8>>> {
        stream::unfold(Some(self.body), |body| async move {
            let mut body = body?;
            if body.remaining == 0 {
                return None;
            }
            let size = body.remaining.min(CHUNK as u64) as usize;
            let mut buffer = vec![0; size];
            let result = tokio::select! {
                biased;
                _ = body.lease.stop.cancelled() => Err(io::Error::new(io::ErrorKind::Interrupted, "文件传输正在关闭")),
                result = timeout_at(body.lease.deadline, body.file.read(&mut buffer)) => {
                    result.unwrap_or_else(|_| Err(io::Error::new(io::ErrorKind::TimedOut, "文件传输超时")))
                }
            };
            match result {
                Ok(0) => Some((
                    Err(io::Error::new(
                        io::ErrorKind::UnexpectedEof,
                        "下载文件提前结束",
                    )),
                    None,
                )),
                Ok(count) => {
                    buffer.truncate(count);
                    body.remaining -= count as u64;
                    let next = (body.remaining != 0).then_some(body);
                    Some((Ok(buffer), next))
                }
                Err(error) => Some((Err(error), None)),
            }
        })
    }
}

fn expire(prepared: &mut HashMap<String, Prepared>) {
    let now = Instant::now();
    prepared.retain(|_, item| now < item.expiration);
}

fn same_file(before: &Metadata, now: &Metadata) -> bool {
    before.dev() == now.dev() && before.ino() == now.ino()
}

fn unchanged(before: &Metadata, now: &Metadata) -> bool {
    same_file(before, now)
        && before.len() == now.len()
        && before.mtime() == now.mtime()
        && before.mtime_nsec() == now.mtime_nsec()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::files::tests::Fixture;
    use futures_util::{StreamExt, pin_mut};

    #[tokio::test]
    async fn download_slots_expiration_changes_and_shutdown() {
        let fixture = Fixture::new();
        let file = fixture.0.join("backup.bin");
        fs::write(&file, "bytes").unwrap();
        let manager = Transfers::new(&fixture.0);
        let prepare = || manager.prepare("session".into(), file.to_string_lossy().into_owned());
        let mut tickets = Vec::new();
        for _ in 0..8 {
            tickets.push(prepare().await.unwrap());
        }
        assert!(matches!(prepare().await, Err(Error::Transfer(429, _))));
        manager
            .0
            .prepared
            .lock()
            .unwrap()
            .get_mut(&tickets[0].id)
            .unwrap()
            .expiration = Instant::now();
        assert!(matches!(
            manager.claim(&tickets[0].id, "session").await,
            Err(Error::Transfer(404, _))
        ));
        assert!(matches!(
            manager.claim(&tickets[1].id, "other").await,
            Err(Error::Transfer(404, _))
        ));
        let replaced_slot = prepare().await.unwrap();
        let first = manager.claim(&tickets[1].id, "session").await.unwrap();
        let second = manager.claim(&tickets[2].id, "session").await.unwrap();
        assert!(matches!(
            manager.claim(&tickets[3].id, "session").await,
            Err(Error::Transfer(429, _))
        ));
        drop(first);
        fs::write(&file, "new bytes").unwrap();
        assert!(matches!(
            manager.claim(&replaced_slot.id, "session").await,
            Err(Error::Transfer(409, _))
        ));
        let stream = second.stream();
        pin_mut!(stream);
        let front = async {
            manager.0.stop.cancelled().await;
            assert!(stream.next().await.unwrap().is_err());
            assert!(stream.next().await.is_none());
        };
        tokio::join!(front, manager.close());
        assert!(manager.0.prepared.lock().unwrap().is_empty());
        assert!(matches!(prepare().await, Err(Error::Transfer(503, _))));
    }

    #[tokio::test]
    async fn archive_disk_budget_is_released_when_ticket_expires() {
        let fixture = Fixture::new();
        let folder = fixture.0.join("sample");
        fs::create_dir(&folder).unwrap();
        fs::write(folder.join("member.txt"), "content").unwrap();
        let manager = Transfers::new(&fixture.0);
        let receipt = manager
            .prepare("session".into(), folder.to_string_lossy().into_owned())
            .await
            .unwrap();
        assert!(receipt.size() > 0);
        assert_eq!(
            manager
                .0
                .archive_bytes
                .load(std::sync::atomic::Ordering::Acquire),
            receipt.size()
        );
        assert_eq!(
            fs::read_dir(fixture.0.join("tmp/files-downloads"))
                .unwrap()
                .count(),
            0
        );
        manager
            .0
            .prepared
            .lock()
            .unwrap()
            .get_mut(&receipt.id)
            .unwrap()
            .expiration = Instant::now();
        assert!(matches!(
            manager.claim(&receipt.id, "session").await,
            Err(Error::Transfer(404, _))
        ));
        assert_eq!(
            manager
                .0
                .archive_bytes
                .load(std::sync::atomic::Ordering::Acquire),
            0
        );
        manager.close().await;
    }
}
