//! The shared operation permit uses the same lock and task records as the Go worker.
mod cli;
pub(crate) mod install;
pub(crate) mod operations;
pub(crate) mod recovery;
pub(crate) mod releases;
mod snapshot;
pub(crate) mod worker;
pub(crate) mod workflow_fence;

use crate::http::Ports;
use axum::http::Method;
use nix::{
    errno::Errno,
    fcntl::{Flock, FlockArg, OFlag},
};
use serde::Deserialize;
use std::{
    fs::{self, File, OpenOptions},
    io::{self, BufReader},
    os::unix::fs::{DirBuilderExt, OpenOptionsExt},
    path::{Path, PathBuf},
    time::Duration,
};
use time::{OffsetDateTime, format_description::well_known::Rfc3339};
use tokio::time::{Instant, sleep_until};

#[derive(Clone)]
pub struct Maintenance {
    dir: PathBuf,
    system: Option<operations::System>,
}

pub(crate) type Permit = Flock<File>;

pub(crate) enum Error {
    Active,
    Busy,
    State(io::Error),
}

impl From<io::Error> for Error {
    fn from(error: io::Error) -> Self {
        Self::State(error)
    }
}

impl Maintenance {
    pub fn new(root: &Path) -> Self {
        Self {
            dir: root.join("state/panel-maintenance"),
            system: None,
        }
    }

    pub(crate) fn installed(mut self, socket: &Path) -> Self {
        self.system = Some(operations::System::new(socket));
        self
    }

    fn ensure_dir(&self) -> io::Result<()> {
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&self.dir)
    }

    pub(crate) fn check_quiescent(&self) -> io::Result<()> {
        let entries = match fs::read_dir(&self.dir) {
            Ok(entries) => entries,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(error) => return Err(error),
        };
        if has_active_record(entries)? {
            return Err(io::Error::other("维护任务尚未结束，请先完成或恢复任务"));
        }
        Ok(())
    }

    pub(crate) fn protects(method: &Method, path: &str) -> bool {
        !matches!(*method, Method::GET | Method::HEAD)
            && path.starts_with("/api/")
            && !path.starts_with("/api/panel/")
            && !matches!(
                path,
                "/api/auth/login" | "/api/auth/logout" | "/api/terminals/sessions/kill"
            )
    }

    pub(crate) fn health(&self, id: &str, ports: Ports) -> Option<Health> {
        if !valid_id(id) {
            return None;
        }
        let row = read_record(&self.dir.join(format!("{id}.json")), id).ok()?;
        if row.new_ports != ports {
            return None;
        }
        let recent = row
            .updated_at
            .as_deref()
            .and_then(|value| OffsetDateTime::parse(value, &Rfc3339).ok())
            .is_some_and(|updated| OffsetDateTime::now_utc() - updated <= Duration::from_secs(120));
        Some(Health {
            ready: row.committed && matches!(row.state, TaskState::Succeeded),
            origin: row.origin.filter(|origin| recent && !origin.is_empty()),
        })
    }

    pub(crate) async fn admit(&self) -> Result<Permit, Error> {
        self.admit_for(Duration::from_secs(90)).await
    }

    pub(crate) async fn try_admit(&self) -> Result<Permit, Error> {
        self.admit_for(Duration::ZERO).await
    }

    async fn admit_for(&self, wait: Duration) -> Result<Permit, Error> {
        let maintenance = self.clone();
        let mut file = tokio::task::spawn_blocking(move || {
            maintenance.ensure_dir()?;
            open_lock(&maintenance.dir.join("operations.lock"))
        })
        .await
        .map_err(io::Error::other)??;
        let deadline = Instant::now() + wait;
        let permit = loop {
            match Flock::lock(file, FlockArg::LockSharedNonblock) {
                Ok(permit) => break permit,
                Err((next, Errno::EINTR)) => file = next,
                Err((next, Errno::EAGAIN)) if Instant::now() < deadline => {
                    file = next;
                    sleep_until(deadline.min(Instant::now() + Duration::from_millis(20))).await;
                }
                Err(_) => return Err(Error::Busy),
            }
        };
        let dir = self.dir.clone();
        tokio::task::spawn_blocking(move || {
            if has_active_record(fs::read_dir(&dir)?)? {
                Err(Error::Active)
            } else {
                Ok(permit)
            }
        })
        .await
        .map_err(io::Error::other)?
    }
}

pub(crate) struct Health {
    pub ready: bool,
    pub origin: Option<String>,
}

fn open_lock(path: &Path) -> io::Result<File> {
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .custom_flags((OFlag::O_NOFOLLOW | OFlag::O_NONBLOCK).bits())
        .open(path)?;
    if !file.metadata()?.is_file() {
        return Err(io::Error::other("维护锁无效"));
    }
    Ok(file)
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Record {
    id: String,
    kind: TaskKind,
    state: TaskState,
    #[serde(default)]
    created_at: Option<String>,
    #[serde(default)]
    updated_at: Option<String>,
    #[serde(default)]
    origin: Option<String>,
    #[serde(default)]
    committed: bool,
    old_ports: Ports,
    new_ports: Ports,
}

#[derive(Clone, Copy, Deserialize, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "kebab-case")]
enum TaskKind {
    Ports,
    Restart,
    Update,
}

#[derive(Clone, Copy, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
enum TaskState {
    Queued,
    Running,
    Succeeded,
    Failed,
    RolledBack,
    RecoveryFailed,
}

impl TaskState {
    fn is_running(self) -> bool {
        matches!(self, Self::Queued | Self::Running)
    }

    fn needs_recovery(self) -> bool {
        self.is_running() || self == Self::RecoveryFailed
    }
}

pub(crate) fn valid_ports(ports: Ports) -> bool {
    ports.frontend_port != 0 && ports.backend_port != 0 && ports.frontend_port != ports.backend_port
}

fn valid_id(id: &str) -> bool {
    id.len() == 32
        && id
            .bytes()
            .all(|ch| ch.is_ascii_digit() || (b'a'..=b'f').contains(&ch))
}

fn read_record(path: &Path, id: &str) -> io::Result<Record> {
    let (_, record) = read_document(path, id)?;
    Ok(record)
}

fn read_document(path: &Path, id: &str) -> io::Result<(serde_json::Value, Record)> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags((OFlag::O_NOFOLLOW | OFlag::O_NONBLOCK).bits())
        .open(path)?;
    if !file.metadata()?.is_file() {
        return Err(invalid_record());
    }
    let document: serde_json::Value = serde_json::from_reader(BufReader::new(file))?;
    let record = Record::deserialize(&document).map_err(io::Error::other)?;
    let timestamp = |value: Option<&str>| {
        value.is_none_or(|text| OffsetDateTime::parse(text, &Rfc3339).is_ok())
    };
    if record.id != id
        || !valid_ports(record.old_ports)
        || !valid_ports(record.new_ports)
        || !timestamp(record.created_at.as_deref())
        || !timestamp(record.updated_at.as_deref())
    {
        return Err(invalid_record());
    }
    Ok((document, record))
}

fn has_active_record(entries: fs::ReadDir) -> io::Result<bool> {
    let mut active = false;
    for entry in entries {
        let path = entry?.path();
        if path.extension().is_none_or(|ext| ext != "json") {
            continue;
        }
        let id = path
            .file_stem()
            .and_then(|name| name.to_str())
            .unwrap_or_default();
        if path
            .file_name()
            .is_some_and(|name| name == workflow_fence::FILENAME)
        {
            // The new Harness consumes this marker after frozen recovery. Keep writes
            // protected while that fact is unresolved in the candidate.
            active = true;
            continue;
        }
        if !valid_id(id) {
            return Err(invalid_record());
        }
        let record = read_record(&path, id)?;
        active |= record.state.needs_recovery();
    }
    Ok(active)
}

fn invalid_record() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, "维护任务记录字段无效")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn permits_share_the_maintenance_workers_exclusive_lock() {
        let dir = std::env::temp_dir().join(format!("elysian-gate-{}", std::process::id()));
        let gate = Maintenance::new(&dir);
        let first = gate.admit().await.ok().unwrap();
        let second = gate.admit().await.ok().unwrap();
        let file = open_lock(&gate.dir.join("operations.lock")).unwrap();
        drop(first);
        let (file, error) = Flock::lock(file, FlockArg::LockExclusiveNonblock).unwrap_err();
        assert_eq!(error, Errno::EAGAIN);
        drop(second);

        let exclusive = Flock::lock(file, FlockArg::LockExclusiveNonblock).unwrap();
        let waiter = gate.admit();
        tokio::pin!(waiter);
        assert!(
            tokio::time::timeout(Duration::from_millis(80), &mut waiter)
                .await
                .is_err()
        );
        drop(exclusive);
        let permit = tokio::time::timeout(Duration::from_secs(3), waiter)
            .await
            .unwrap()
            .ok()
            .unwrap();
        drop(permit);
        fs::remove_dir_all(dir).unwrap();
    }
}
