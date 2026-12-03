use super::{super::ReplicaError, store::Database};
use elysian_go_compat::{compact_json_for_go, escape_json_for_go};
use nix::{fcntl::OFlag, unistd::mkstemp};
use rusqlite::{Connection, OptionalExtension, params};
use serde::Serialize;
use serde_json::value::RawValue;
use sha2::{Digest, Sha256};
use std::{
    fs::{self, File, OpenOptions, Permissions},
    io::{self, BufReader, Read, Seek, SeekFrom, Write},
    os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt},
    path::{Path, PathBuf},
    sync::{Arc, mpsc},
    thread::{self, JoinHandle},
    time::Duration,
};
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;

type Result<T> = std::result::Result<T, ReplicaError>;

impl From<io::Error> for ReplicaError {
    fn from(error: io::Error) -> Self {
        Self::Unavailable(error.to_string())
    }
}

impl From<rusqlite::Error> for ReplicaError {
    fn from(error: rusqlite::Error) -> Self {
        Self::Unavailable(error.to_string())
    }
}

#[derive(Clone)]
enum Status {
    Checking,
    Ready,
    Failed(ReplicaError),
}

pub(super) struct Replica {
    wake: Option<mpsc::SyncSender<()>>,
    progress: watch::Receiver<Status>,
    worker: Option<JoinHandle<()>>,
}

impl Replica {
    pub(super) fn start(db: Arc<Database>, root: PathBuf) -> io::Result<Self> {
        let (wake, requests) = mpsc::sync_channel(1);
        let (status, progress) = watch::channel(Status::Checking);
        let worker = thread::Builder::new()
            .name("harness-records".into())
            .spawn(move || run(&db, &root, requests, status))?;
        Ok(Self {
            wake: Some(wake),
            progress,
            worker: Some(worker),
        })
    }

    pub(super) fn wake(&self) {
        if let Some(wake) = &self.wake {
            let _ = wake.try_send(());
        }
    }

    pub(super) fn failure(&self) -> Option<ReplicaError> {
        match &*self.progress.borrow() {
            Status::Failed(error) => Some(error.clone()),
            _ if self.progress.has_changed().is_err() => {
                Some(ReplicaError::Unavailable("记录副本 worker 已退出".into()))
            }
            _ => None,
        }
    }

    pub(super) async fn await_replicated(
        &self,
        db: &Arc<Database>,
        target: i64,
        cancel: &CancellationToken,
    ) -> Result<()> {
        let mut progress = self.progress.clone();
        self.wake();
        loop {
            if cancel.is_cancelled() {
                return Err(ReplicaError::Cancelled);
            }
            if db.write_faulted() {
                return Err(ReplicaError::WriteUnavailable);
            }
            let current = progress.borrow_and_update().clone();
            match current {
                Status::Failed(error) => return Err(error),
                Status::Checking => {}
                Status::Ready => {
                    let database = db.clone();
                    let pending = tokio::select! {
                        biased;
                        _ = cancel.cancelled() => return Err(ReplicaError::Cancelled),
                        result = tokio::task::spawn_blocking(move || pending(&database, target)) => {
                            result.map_err(io::Error::other)??
                        }
                    };
                    if !pending {
                        if db.write_faulted() {
                            return Err(ReplicaError::WriteUnavailable);
                        }
                        if let Status::Failed(error) = &*progress.borrow() {
                            return Err(error.clone());
                        }
                        return Ok(());
                    }
                }
            }
            tokio::select! {
                biased;
                _ = cancel.cancelled() => return Err(ReplicaError::Cancelled),
                result = progress.changed() => {
                    result.map_err(|_| ReplicaError::Unavailable("记录副本 worker 已退出".into()))?;
                }
            }
        }
    }
}

impl Drop for Replica {
    fn drop(&mut self) {
        self.wake.take();
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

fn pending(db: &Database, target: i64) -> Result<bool> {
    Ok(db.connection()?.query_row(
        "SELECT EXISTS(
           SELECT 1 FROM agent_record_outbox o
           LEFT JOIN agent_record_watermarks w ON w.owner_kind=o.owner_kind AND w.owner_id=o.owner_id
           WHERE o.seq<=? AND o.seq>COALESCE(w.last_seq,0)
         )",
        [target],
        |row| row.get(0),
    )?)
}

fn run(db: &Database, root: &Path, requests: mpsc::Receiver<()>, status: watch::Sender<Status>) {
    let mut verify_all = true;
    let delays = [1, 2, 5, 10, 30].map(Duration::from_secs);
    let mut attempts = 0;
    loop {
        let delay = match reconcile(db, root, verify_all) {
            Ok(()) => {
                verify_all = false;
                attempts = 0;
                status.send_replace(Status::Ready);
                delays[delays.len() - 1]
            }
            Err(error) => {
                let permanent = matches!(error, ReplicaError::Integrity(_));
                status.send_replace(Status::Failed(error));
                if permanent {
                    return;
                }
                let delay = delays[attempts];
                attempts = (attempts + 1).min(delays.len() - 1);
                delay
            }
        };
        if matches!(
            requests.recv_timeout(delay),
            Err(mpsc::RecvTimeoutError::Disconnected)
        ) {
            if matches!(*status.borrow(), Status::Ready) {
                let _ = reconcile(db, root, false);
            }
            return;
        }
    }
}

const OWNER_DIRS: [(&str, &str); 3] = [
    ("session", "sessions"),
    ("batch-run", "batch-runs"),
    ("mcp-probe", "mcp-probes"),
];

struct Owner {
    kind: String,
    id: String,
}

impl Owner {
    fn path(&self, root: &Path) -> Result<PathBuf> {
        let directory = OWNER_DIRS
            .iter()
            .find(|(kind, _)| *kind == self.kind)
            .map(|(_, directory)| directory)
            .ok_or_else(|| integrity("记录归属类型无效"))?;
        if self.id.is_empty() {
            return Err(integrity("记录归属标识为空"));
        }
        let digest = Sha256::digest(self.id.as_bytes());
        Ok(root.join(directory).join(format!("{digest:x}.jsonl")))
    }
}

fn integrity(message: &str) -> ReplicaError {
    ReplicaError::Integrity(message.into())
}

fn prepare_dir(path: &Path) -> Result<()> {
    match fs::DirBuilder::new().mode(0o700).create(path) {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
        Err(error) => return Err(error.into()),
    }
    if !fs::symlink_metadata(path)?.is_dir() {
        return Err(integrity("记录目录必须是真实目录"));
    }
    let dir = OpenOptions::new()
        .read(true)
        .custom_flags((OFlag::O_DIRECTORY | OFlag::O_NOFOLLOW).bits())
        .open(path)?;
    dir.set_permissions(Permissions::from_mode(0o700))?;
    Ok(())
}

fn open_record(path: &Path) -> Result<(File, bool)> {
    let created = match fs::symlink_metadata(path) {
        Ok(info) if info.is_file() => false,
        Ok(_) => return Err(integrity("记录文件必须是普通文件")),
        Err(error) if error.kind() == io::ErrorKind::NotFound => true,
        Err(error) => return Err(error.into()),
    };
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .custom_flags((OFlag::O_NOFOLLOW | OFlag::O_NONBLOCK).bits())
        .open(path)?;
    if !file.metadata()?.is_file() {
        return Err(integrity("记录文件必须是普通文件"));
    }
    file.set_permissions(Permissions::from_mode(0o600))?;
    Ok((file, created))
}

fn owners(db: &Database, sql: &str) -> Result<Vec<Owner>> {
    let db = db.connection()?;
    let mut stmt = db.prepare(sql)?;
    Ok(stmt
        .query_map([], |row| {
            Ok(Owner {
                kind: row.get(0)?,
                id: row.get(1)?,
            })
        })?
        .collect::<std::result::Result<_, _>>()?)
}

fn prepare_records(root: &Path) -> Result<()> {
    prepare_dir(root)?;
    for (_, directory) in OWNER_DIRS {
        prepare_dir(&root.join(directory))?;
    }
    File::open(root)?.sync_all()?;
    File::open(root.parent().expect("agent-records has a parent"))?.sync_all()?;
    Ok(())
}

fn reconcile(db: &Database, root: &Path, verify_all: bool) -> Result<()> {
    prepare_records(root)?;
    cleanup(db, root)?;
    let selection = if verify_all {
        "SELECT DISTINCT owner_kind,owner_id FROM agent_record_outbox ORDER BY owner_kind,owner_id"
    } else {
        "SELECT owner_kind,owner_id FROM agent_record_dirty ORDER BY owner_kind,owner_id"
    };
    for owner in owners(db, selection)? {
        reconcile_owner(db, root, &owner, verify_all)?;
    }
    Ok(())
}

pub(super) fn verify_retiring_owners(
    db: &Database,
    root: &Path,
    retired: &str,
) -> Result<Vec<(String, String, String)>> {
    reconcile(db, root, true)?;
    let mut rebuilds = Vec::new();
    for owner in owners(
        db,
        &format!(
            "SELECT DISTINCT owner_kind,owner_id FROM agent_record_outbox WHERE {retired} ORDER BY owner_kind,owner_id"
        ),
    )? {
        let path = owner.path(root)?;
        let (_, _, expected) = snapshot(db, &owner, &mut io::sink())?;
        if file_digest(&path)?.as_deref() != Some(&expected) {
            return Err(integrity("待迁移的记录文件与已提交的数据库事实不一致"));
        }
        rebuilds.push((owner.kind, owner.id, expected));
    }
    Ok(rebuilds)
}

fn snapshot(db: &Database, owner: &Owner, dst: &mut impl Write) -> Result<(i64, u64, String)> {
    let mut hash = Sha256::new();
    let mut sequence = 0;
    let mut size = 0;
    loop {
        let entries = batch(db, owner, sequence)?;
        if entries.is_empty() {
            break;
        }
        for entry in entries {
            let line = encode(owner, &entry)?;
            dst.write_all(&line)?;
            hash.update(&line);
            sequence = entry.sequence;
            size += line.len() as u64;
        }
    }
    Ok((sequence, size, format!("{:x}", hash.finalize())))
}

pub(super) fn recover_rebuilds(db: &Database, root: &Path) -> Result<()> {
    let pending = {
        let db = db.connection()?;
        let mut stmt = db.prepare(
            "SELECT owner_kind,owner_id,old_digest FROM agent_record_rebuild ORDER BY owner_kind,owner_id",
        )?;
        stmt.query_map([], |row| {
            let owner = Owner {
                kind: row.get(0)?,
                id: row.get(1)?,
            };
            Ok((owner, row.get::<_, String>(2)?))
        })?
        .collect::<std::result::Result<Vec<_>, _>>()?
    };
    if !pending.is_empty() {
        prepare_records(root)?;
    }
    for (owner, old_digest) in pending {
        recover_owner(db, root, &owner, &old_digest)?;
    }
    Ok(())
}

fn recover_owner(db: &Database, root: &Path, owner: &Owner, old_digest: &str) -> Result<()> {
    let path = owner.path(root)?;
    let template = path.with_file_name(".retirement-XXXXXX");
    let (fd, temporary) = mkstemp(&template).map_err(io::Error::other)?;
    let outcome = (|| {
        let mut replacement = File::from(fd);
        let (sequence, size, expected) = snapshot(db, owner, &mut replacement)?;
        replacement.sync_all()?;
        drop(replacement);

        let published = file_digest(&path)?;
        if (size == 0 && published.is_none())
            || (size != 0 && published.as_deref() == Some(&expected))
        {
            // The last process published the replacement and exited before ack.
        } else if published.as_deref() != Some(old_digest) {
            return Err(integrity("待迁移的记录文件与已核验内容不一致"));
        } else if size == 0 {
            fs::remove_file(&path)?;
        } else {
            fs::rename(&temporary, &path)?;
        }
        sync_parent(&path)?;
        let mut db = db.connection()?;
        let tx = db.transaction()?;
        persist_watermark(&tx, owner, sequence, size)?;
        tx.execute(
            "DELETE FROM agent_record_rebuild WHERE owner_kind=? AND owner_id=?",
            params![owner.kind, owner.id],
        )?;
        tx.commit()?;
        Ok(())
    })();
    let _ = fs::remove_file(temporary);
    outcome
}

fn file_digest(path: &Path) -> Result<Option<String>> {
    let mut file = match OpenOptions::new()
        .read(true)
        .custom_flags((OFlag::O_NOFOLLOW | OFlag::O_NONBLOCK).bits())
        .open(path)
    {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    if !file.metadata()?.is_file() {
        return Err(integrity("待迁移的记录文件不是普通文件"));
    }
    let mut digest = Sha256::new();
    io::copy(&mut file, &mut digest)?;
    Ok(Some(format!("{:x}", digest.finalize())))
}

pub(super) fn purge_owner(db: &Connection, kind: &str, id: &str) -> io::Result<()> {
    db.execute(
        "INSERT OR IGNORE INTO agent_record_cleanup(owner_kind,owner_id) VALUES(?1,?2)",
        params![kind, id],
    )
    .map_err(io::Error::other)?;
    for table in [
        "agent_record_outbox",
        "agent_record_dirty",
        "agent_record_watermarks",
    ] {
        db.execute(
            &format!("DELETE FROM {table} WHERE owner_kind=?1 AND owner_id=?2"),
            params![kind, id],
        )
        .map_err(io::Error::other)?;
    }
    Ok(())
}

fn cleanup(db: &Database, root: &Path) -> Result<()> {
    for owner in owners(
        db,
        "SELECT owner_kind,owner_id FROM agent_record_cleanup ORDER BY owner_kind,owner_id",
    )? {
        let path = owner.path(root)?;
        let live: bool = db.connection()?.query_row(
            "SELECT EXISTS(SELECT 1 FROM agent_record_outbox WHERE owner_kind=? AND owner_id=?)",
            params![owner.kind, owner.id],
            |row| row.get(0),
        )?;
        if live {
            return Err(integrity("待清理的记录仍有已提交事实"));
        }
        match fs::symlink_metadata(&path) {
            Ok(info) if info.is_file() => fs::remove_file(&path)?,
            Ok(_) => return Err(integrity("待清理的记录文件不是普通文件")),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
        sync_parent(&path)?;
        let mut db = db.connection()?;
        let tx = db.transaction()?;
        tx.execute(
            "DELETE FROM agent_record_watermarks WHERE owner_kind=? AND owner_id=?",
            params![owner.kind, owner.id],
        )?;
        tx.execute(
            "DELETE FROM agent_record_cleanup WHERE owner_kind=? AND owner_id=?",
            params![owner.kind, owner.id],
        )?;
        tx.commit()?;
    }
    Ok(())
}

fn reconcile_owner(db: &Database, root: &Path, owner: &Owner, verify_all: bool) -> Result<()> {
    let path = owner.path(root)?;
    let (mut file, created) = open_record(&path)?;
    let mut last_seq = 0;
    let mut offset = 0;
    if !verify_all && !created {
        let watermark: Option<(i64, i64)> = db.connection()?.query_row(
            "SELECT last_seq,file_bytes FROM agent_record_watermarks WHERE owner_kind=? AND owner_id=?",
            params![owner.kind, owner.id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        ).optional()?;
        if let Some((seq, size)) = watermark
            && seq > 0
            && let Ok(size) = u64::try_from(size)
            && file.metadata()?.len() == size
        {
            last_seq = seq;
            offset = size;
        }
        file.seek(SeekFrom::Start(offset))?;
    }

    let mut file = BufReader::new(file);
    let mut appending = false;
    let mut actual = Vec::new();
    loop {
        let entries = batch(db, owner, last_seq)?;
        if entries.is_empty() {
            break;
        }
        for entry in entries {
            let bytes = encode(owner, &entry)?;
            if !appending {
                actual.clear();
                file.by_ref()
                    .take(bytes.len() as u64)
                    .read_to_end(&mut actual)?;
                if actual != bytes {
                    if actual.len() == bytes.len() || !bytes.starts_with(&actual) {
                        return Err(integrity("记录文件与已提交的数据库事实不一致"));
                    }
                    // A torn append is recoverable when it matches the committed prefix.
                    file.get_mut().set_len(offset)?;
                    file.seek(SeekFrom::Start(offset))?;
                    appending = true;
                }
            }
            if appending {
                file.get_mut().write_all(&bytes)?;
            }
            offset += bytes.len() as u64;
            last_seq = entry.sequence;
        }
    }
    if !appending && file.read(&mut [0])? != 0 {
        let purged: bool = db.connection()?.query_row(
            "SELECT EXISTS(SELECT 1 FROM agent_record_cleanup WHERE owner_kind=? AND owner_id=?)",
            params![owner.kind, owner.id],
            |row| row.get(0),
        )?;
        if purged {
            return Ok(());
        }
        return Err(integrity("记录文件含有数据库外的额外内容"));
    }
    file.get_ref().sync_all()?;
    // A previous attempt can have created the file without syncing its directory.
    sync_parent(&path)?;
    save_watermark(db, owner, last_seq, offset)?;
    Ok(())
}

fn sync_parent(path: &Path) -> io::Result<()> {
    File::open(path.parent().expect("record file has a parent"))?.sync_all()
}

fn save_watermark(db: &Database, owner: &Owner, last_seq: i64, bytes: u64) -> Result<()> {
    let mut db = db.connection()?;
    let tx = db.transaction()?;
    persist_watermark(&tx, owner, last_seq, bytes)?;
    tx.commit()?;
    Ok(())
}

fn persist_watermark(
    tx: &rusqlite::Transaction<'_>,
    owner: &Owner,
    last_seq: i64,
    bytes: u64,
) -> Result<()> {
    let bytes = i64::try_from(bytes).map_err(|_| integrity("记录文件长度超出水位范围"))?;
    if last_seq == 0 {
        tx.execute(
            "DELETE FROM agent_record_watermarks WHERE owner_kind=? AND owner_id=?",
            params![owner.kind, owner.id],
        )?;
    } else {
        tx.execute(
            "INSERT INTO agent_record_watermarks(owner_kind,owner_id,last_seq,file_bytes)
         SELECT ?1,?2,?3,?4 WHERE EXISTS(SELECT 1 FROM agent_record_outbox WHERE owner_kind=?1 AND owner_id=?2)
         AND NOT EXISTS(SELECT 1 FROM agent_record_cleanup WHERE owner_kind=?1 AND owner_id=?2)
         ON CONFLICT(owner_kind,owner_id) DO UPDATE SET last_seq=excluded.last_seq,file_bytes=excluded.file_bytes",
            params![owner.kind, owner.id, last_seq, bytes],
        )?;
    }
    tx.execute(
        "DELETE FROM agent_record_dirty WHERE owner_kind=?1 AND owner_id=?2
         AND NOT EXISTS(SELECT 1 FROM agent_record_outbox WHERE owner_kind=?1 AND owner_id=?2 AND seq>?3)",
        params![owner.kind, owner.id, last_seq],
    )?;
    Ok(())
}

struct Entry {
    sequence: i64,
    fact: String,
    key: String,
    action: String,
    raw: String,
}

fn batch(db: &Database, owner: &Owner, after: i64) -> Result<Vec<Entry>> {
    let db = db.connection()?;
    let mut stmt = db.prepare(
        "SELECT seq,fact_type,fact_key,action,CAST(document AS TEXT) FROM agent_record_outbox
         WHERE owner_kind=? AND owner_id=? AND seq>? ORDER BY seq LIMIT 64",
    )?;
    let mut rows = stmt.query(params![owner.kind, owner.id, after])?;
    let mut bytes = 0;
    let mut items = Vec::new();
    while let Some(row) = rows.next()? {
        let raw: String = row.get(4)?;
        if !items.is_empty() && bytes + raw.len() > 256 * 1024 {
            break;
        }
        bytes += raw.len();
        items.push(Entry {
            sequence: row.get(0)?,
            fact: row.get(1)?,
            key: row.get(2)?,
            action: row.get(3)?,
            raw,
        });
    }
    Ok(items)
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Line<'a> {
    version: u8,
    sequence: String,
    owner: &'a str,
    owner_id: &'a str,
    #[serde(rename = "type")]
    fact: &'a str,
    key: &'a str,
    action: &'a str,
    document: &'a RawValue,
    document_sha256: String,
}

fn encode(owner: &Owner, entry: &Entry) -> Result<Vec<u8>> {
    let raw: &RawValue =
        serde_json::from_str(&entry.raw).map_err(|_| integrity("记录中的文档不是有效 JSON"))?;
    // Match Go's RawMessage compaction without changing numbers or object member order.
    let document = compact_json_for_go(raw.get());
    let digest = Sha256::digest(document.as_bytes());
    let line = Line {
        version: 1,
        sequence: entry.sequence.to_string(),
        owner: &owner.kind,
        owner_id: &owner.id,
        fact: &entry.fact,
        key: &entry.key,
        action: &entry.action,
        document: serde_json::from_str(&document)
            .map_err(|_| integrity("记录中的文档不是有效 JSON"))?,
        document_sha256: format!("{digest:x}"),
    };
    let encoded = serde_json::to_string(&line).map_err(io::Error::other)?;
    let mut bytes = escape_json_for_go(&encoded).into_bytes();
    bytes.push(b'\n');
    Ok(bytes)
}
