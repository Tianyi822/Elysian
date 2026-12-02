//! Synchronous IPC for the managed database subprocess.
pub mod process;
use rusqlite::{Connection, OpenFlags, params};
use serde::{Deserialize, Serialize};
use std::{
    fs,
    io::{self, BufRead, Write},
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
};

#[derive(Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct Request {
    id: i64,
    kind: String,
    target: Option<String>,
    #[serde(rename = "sql")]
    _sql: Option<String>,
    #[serde(rename = "limitBytes")]
    _limit_bytes: Option<i64>,
}

#[derive(Serialize)]
#[serde(untagged)]
enum Frame {
    Ready {
        id: i64,
        #[serde(rename = "type")]
        kind: &'static str,
    },
    Value {
        id: i64,
        ok: bool,
        value: WorkerValue,
    },
    Error {
        id: i64,
        ok: bool,
        error: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        code: Option<String>,
    },
}

#[derive(Serialize)]
#[serde(untagged)]
enum WorkerValue {
    Probe {
        #[serde(rename = "tableCount")]
        table_count: i64,
        version: String,
        bytes: u64,
    },
    Export {
        bytes: u64,
    },
}

#[derive(Debug)]
enum WorkerError {
    Sql(rusqlite::Error),
    Io(io::Error),
    Invalid(&'static str),
}

impl From<rusqlite::Error> for WorkerError {
    fn from(error: rusqlite::Error) -> Self {
        Self::Sql(error)
    }
}

impl From<io::Error> for WorkerError {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

impl WorkerError {
    fn frame(self, id: i64) -> Frame {
        let (error, code) = match self {
            Self::Sql(rusqlite::Error::SqliteFailure(_, Some(message))) => (message, None),
            Self::Sql(error) => (error.to_string(), None),
            Self::Io(error) => (error.to_string(), error.raw_os_error().map(errno)),
            Self::Invalid(message) => (message.into(), None),
        };
        Frame::Error {
            id,
            ok: false,
            error,
            code,
        }
    }
}

pub(crate) fn errno(raw: i32) -> String {
    use nix::errno::Errno::*;
    match nix::errno::Errno::from_raw(raw) {
        ENOENT | EACCES | EPERM | ENOTDIR | EISDIR | ENOSPC | EDQUOT | EROFS | ELOOP
        | ENAMETOOLONG | EIO | EMFILE | ENFILE => format!("{:?}", nix::errno::Errno::from_raw(raw)),
        _ => format!("ERRNO_{raw}"),
    }
}

fn open(file: &Path, create: bool) -> Result<Connection, WorkerError> {
    let file = canonical_parent(file)?;
    let mut flags = OpenFlags::SQLITE_OPEN_READ_WRITE
        | OpenFlags::SQLITE_OPEN_NO_MUTEX
        | OpenFlags::SQLITE_OPEN_NOFOLLOW;
    if create {
        flags |= OpenFlags::SQLITE_OPEN_CREATE;
    } else {
        fs::metadata(&file)?;
    }
    let db = Connection::open_with_flags(file, flags)?;
    db.execute_batch("PRAGMA trusted_schema=OFF; PRAGMA hard_heap_limit=134217728; PRAGMA busy_timeout=3000; PRAGMA foreign_keys=ON;")?;
    let page_size: i64 = db.pragma_query_value(None, "page_size", |row| row.get(0))?;
    db.pragma_update(None, "max_page_count", 1_073_741_824 / page_size)?;
    Ok(db)
}

fn canonical_parent(path: &Path) -> io::Result<PathBuf> {
    let name = path
        .file_name()
        .ok_or_else(|| io::Error::other("SQLite 文件位置无效"))?;
    let parent = path
        .parent()
        .filter(|path| !path.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    Ok(parent.canonicalize()?.join(name))
}

fn probe(db: &Connection, file: &Path, full: bool) -> Result<WorkerValue, WorkerError> {
    if full {
        let check: Option<String> = db.pragma_query_value(None, "quick_check", |row| row.get(0))?;
        if check.as_deref() != Some("ok") {
            return Err(WorkerError::Invalid("SQLite 文件完整性校验失败"));
        }
    }
    Ok(WorkerValue::Probe {
        table_count: db.query_row("SELECT count(*) AS count FROM sqlite_master WHERE type='table' AND name NOT LIKE 'sqlite_%'", [], |row| row.get(0))?,
        version: db.query_row("SELECT sqlite_version() AS version", [], |row| row.get(0))?,
        bytes: fs::metadata(file)?.len(),
    })
}

fn dispatch(db: &Connection, file: &Path, request: Request) -> Frame {
    let outcome = match (request.kind.as_str(), request.target) {
        ("init", _) => db
            .execute_batch("CREATE TABLE __elysian_init (id INTEGER); DROP TABLE __elysian_init;")
            .map_err(WorkerError::from)
            .and_then(|()| probe(db, file, true)),
        ("probe", _) => probe(db, file, false),
        ("validate", _) => probe(db, file, true),
        ("export", Some(target)) => export(db, Path::new(&target)),
        _ => Err(WorkerError::Invalid("SQLite 操作无效")),
    };
    match outcome {
        Ok(value) => Frame::Value {
            id: request.id,
            ok: true,
            value,
        },
        Err(error) => error.frame(request.id),
    }
}

fn export(db: &Connection, target: &Path) -> Result<WorkerValue, WorkerError> {
    let target = canonical_parent(target)?;
    let target_name = target
        .to_str()
        .ok_or(WorkerError::Invalid("SQLite 文件位置无效"))?;
    db.execute("VACUUM INTO ?", params![target_name])?;
    fs::set_permissions(&target, fs::Permissions::from_mode(0o600))?;
    Ok(WorkerValue::Export {
        bytes: fs::metadata(target)?.len(),
    })
}

pub(crate) fn enter_configured_jail() -> io::Result<()> {
    let Some(directory) = std::env::var_os("ELYSIAN_SQLITE_JAIL") else {
        return Ok(());
    };
    #[cfg(target_os = "linux")]
    {
        use nix::unistd::{Gid, Uid, chdir, chroot, fchdir, setgid, setgroups, setuid};
        use std::os::unix::fs::{MetadataExt, OpenOptionsExt};

        let uid = std::env::var("ELYSIAN_SQLITE_UID")
            .ok()
            .and_then(|value| value.parse::<u32>().ok());
        let gid = std::env::var("ELYSIAN_SQLITE_GID")
            .ok()
            .and_then(|value| value.parse::<u32>().ok());
        let (Some(uid @ 1..), Some(gid @ 1..)) = (uid, gid) else {
            return Err(io::Error::other("SQLite Worker 身份无效"));
        };
        let directory = fs::OpenOptions::new()
            .read(true)
            .custom_flags(nix::libc::O_DIRECTORY | nix::libc::O_NOFOLLOW)
            .open(directory)?;
        let info = directory.metadata()?;
        if info.uid() != uid || info.gid() != gid || info.mode() & 0o7777 != 0o700 {
            return Err(io::Error::other("SQLite Worker 管理目录权限无效"));
        }
        fchdir(&directory)?;
        chroot(".")?;
        chdir("/")?;
        drop(directory);
        setgroups(&[])?;
        setgid(Gid::from_raw(gid))?;
        setuid(Uid::from_raw(uid))?;
        nix::sys::stat::umask(nix::sys::stat::Mode::from_bits_truncate(0o077));
        Ok(())
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = directory;
        Err(io::Error::other("SQLite Worker 目录隔离仅支持 Linux"))
    }
}

fn send(mut output: impl Write, frame: &Frame) -> io::Result<()> {
    serde_json::to_writer(&mut output, frame)?;
    output.write_all(b"\n")?;
    output.flush()
}

pub fn run(mut input: impl BufRead, mut output: impl Write, file: &Path, create: bool) -> i32 {
    if file.as_os_str().is_empty() {
        return 2;
    }
    let Ok(db) = open(file, create) else {
        return 2;
    };
    if send(
        &mut output,
        &Frame::Ready {
            id: 0,
            kind: "ready",
        },
    )
    .is_err()
    {
        return 2;
    }
    let mut line = Vec::new();
    while let Ok(1..) = input.read_until(b'\n', &mut line) {
        if let Ok(request) = serde_json::from_slice::<Request>(&line)
            && send(&mut output, &dispatch(&db, file, request)).is_err()
        {
            break;
        }
        line.clear();
    }
    0
}
