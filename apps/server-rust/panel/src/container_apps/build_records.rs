use super::{Error, Result, Service};
use crate::task_records;
use nix::fcntl::OFlag;
use serde::Serialize;
use serde_json::Value;
use std::{
    fs::{self, OpenOptions},
    io::{self, Read, Seek, SeekFrom, Write},
    os::unix::fs::{DirBuilderExt, OpenOptionsExt},
    path::{Path, PathBuf},
};

const LOG_WINDOW: usize = 64 << 10;
const RECORD_LIMIT: u64 = 256 << 10;

pub(super) struct Ledger {
    tasks: PathBuf,
    logs: PathBuf,
    spool: PathBuf,
}

impl Ledger {
    pub(super) fn new(root: &Path) -> Self {
        Self {
            tasks: root.join("state/container-app-builds"),
            logs: root.join("logs/container-app-builds"),
            spool: root.join("tmp/container-app-builds"),
        }
    }

    pub(super) fn visit(&self, mut visit: impl FnMut(Value) -> Result<()>) -> Result<()> {
        task_records::visit(&self.tasks, RECORD_LIMIT, |document| {
            let row: Value = document.decode()?;
            let id = row["id"]
                .as_str()
                .filter(|id| valid_id(id))
                .ok_or_else(|| io::Error::other("构建任务标识无效"))?;
            if !document.matches_filename(id) {
                return Err(io::Error::other("构建任务标识与账本文件不一致"));
            }
            visit(row).map_err(io::Error::other)
        })?;
        Ok(())
    }

    pub(super) fn blocks(&self, slug: &str) -> Result<bool> {
        let mut blocked = false;
        self.visit(|row| {
            blocked |= row["slug"] == slug && unconfirmed(&row);
            Ok(())
        })?;
        Ok(blocked)
    }

    pub(super) fn list(&self, slug: &str) -> Result<Vec<Value>> {
        let mut rows = Vec::new();
        self.visit(|row| {
            if row["slug"] == slug {
                rows.push(project(row));
            }
            Ok(())
        })?;
        rows.sort_by(|left, right| {
            right["createdAt"]
                .as_str()
                .cmp(&left["createdAt"].as_str())
                .then_with(|| right["id"].as_str().cmp(&left["id"].as_str()))
        });
        Ok(rows)
    }

    pub(super) fn get(&self, slug: &str, id: &str) -> Result<Value> {
        let mut found = None;
        if valid_id(id) {
            self.visit(|row| {
                if row["slug"] == slug && row["id"] == id {
                    found = Some(project(row));
                }
                Ok(())
            })?;
        }
        found.ok_or_else(|| Error::Missing(format!("构建任务不存在：{id}")))
    }

    pub(super) fn save(&self, row: &Value) -> Result<()> {
        let id = row["id"]
            .as_str()
            .filter(|id| valid_id(id))
            .ok_or_else(|| io::Error::other("构建任务标识无效"))?;
        let bytes = serde_json::to_vec(row).map_err(io::Error::other)?;
        task_records::write(&self.tasks.join(format!("{id}.json")), &bytes)?;
        Ok(())
    }

    pub(super) fn archive(&self, id: &str) -> PathBuf {
        self.spool.join(format!("{id}.tar"))
    }

    pub(super) fn append(&self, id: &str, line: &[u8], limit: u64) -> io::Result<bool> {
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&self.logs)?;
        let mut file = OpenOptions::new()
            .append(true)
            .create(true)
            .mode(0o600)
            .custom_flags((OFlag::O_NOFOLLOW | OFlag::O_NONBLOCK).bits())
            .open(self.logs.join(format!("{id}.log")))?;
        let info = file.metadata()?;
        if !info.is_file() {
            return Err(io::Error::other("构建日志不是普通文件"));
        }
        let remaining = limit.saturating_sub(info.len());
        let line = &line[..line.len().min(128 << 10)];
        if line.len() as u64 >= remaining {
            let notice = "构建输出已截断，结果以任务终态为准\n".as_bytes();
            if notice.len() as u64 <= remaining {
                file.write_all(notice)?;
            }
            return Ok(false);
        }
        file.write_all(line)?;
        file.write_all(b"\n")?;
        Ok(true)
    }

    pub(super) fn prune(&self, id: &str) -> Result<()> {
        remove_if_present(&self.tasks.join(format!("{id}.json")))?;
        remove_if_present(&self.logs.join(format!("{id}.log")))?;
        self.clear_archive(id)
    }

    pub(super) fn clear_archive(&self, id: &str) -> Result<()> {
        Ok(remove_if_present(&self.archive(id))?)
    }

    fn logs(&self, id: &str, offset: &str) -> Result<LogPage> {
        let requested = offset
            .parse::<i64>()
            .ok()
            .filter(|offset| *offset >= 0)
            .ok_or_else(|| Error::Invalid("日志偏移无效".into()))? as u64;
        let mut page = LogPage {
            lines: Vec::new(),
            total: 0,
            next: requested,
        };
        let file = OpenOptions::new()
            .read(true)
            .custom_flags((OFlag::O_NOFOLLOW | OFlag::O_NONBLOCK).bits())
            .open(self.logs.join(format!("{id}.log")));
        let mut file = match file {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(page),
            Err(error) => return Err(error.into()),
        };
        let metadata = file.metadata()?;
        if !metadata.is_file() {
            return Err(io::Error::other("构建日志不是普通文件").into());
        }
        page.total = metadata.len();
        page.next = requested.min(page.total);
        file.seek(SeekFrom::Start(page.next))?;
        let mut bytes = Vec::with_capacity(LOG_WINDOW);
        file.take(LOG_WINDOW as u64).read_to_end(&mut bytes)?;
        for raw in bytes.split_inclusive(|byte| *byte == b'\n') {
            if !raw.ends_with(b"\n") && (!page.lines.is_empty() || raw.len() < LOG_WINDOW) {
                break;
            }
            page.next += raw.len() as u64;
            let line = raw.strip_suffix(b"\n").unwrap_or(raw);
            let line = line.strip_suffix(b"\r").unwrap_or(line);
            page.lines.push(elysian_go_compat::repair_utf8(line));
        }
        Ok(page)
    }
}

#[derive(Serialize)]
pub(crate) struct LogPage {
    lines: Vec<String>,
    next: u64,
    total: u64,
}

impl Service {
    pub(crate) fn list_builds(&self, slug: &str) -> Result<Vec<Value>> {
        self.directory(slug)?;
        self.builds.list(slug)
    }

    pub(crate) fn get_build(&self, slug: &str, id: &str) -> Result<Value> {
        self.directory(slug)?;
        self.builds.get(slug, id)
    }

    pub(crate) fn build_logs(&self, slug: &str, id: &str, offset: &str) -> Result<LogPage> {
        self.get_build(slug, id)?;
        self.builds.logs(id, offset)
    }
}

pub(super) fn valid_id(id: &str) -> bool {
    // The Go ledger accepts the historical 36-character ID shape.
    id.len() == 36
        && id
            .bytes()
            .all(|byte| byte.is_ascii_digit() || matches!(byte, b'a'..=b'f' | b'-'))
}

fn project(mut row: Value) -> Value {
    if row["results"].as_array().is_some_and(Vec::is_empty) || row.get("results").is_none() {
        row["results"] = Value::Null;
    }
    row
}

pub(crate) fn active(row: &Value) -> bool {
    matches!(row["state"].as_str(), Some("queued" | "building"))
}

pub(crate) fn unconfirmed(row: &Value) -> bool {
    let state = row["state"].as_str().unwrap_or_default();
    let dispatch = row["dispatchStatus"].as_str().unwrap_or_default();
    active(row)
        || row["mayStillRun"] == true
        || dispatch == "dispatched"
        || (dispatch.is_empty() && matches!(state, "failed" | "cancelled" | "interrupted"))
}

fn remove_if_present(path: &Path) -> io::Result<()> {
    match fs::remove_file(path) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        result => result,
    }
}
