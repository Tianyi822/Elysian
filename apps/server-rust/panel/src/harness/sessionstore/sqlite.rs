use super::Inspector;
use rusqlite::{Connection, OpenFlags, params};
use std::{fs, io, path::Path, time::Duration};
use tokio_util::sync::CancellationToken;

mod approvals;
mod attachments;
mod batch;
mod chat;
mod chat_context;
mod dispatch;
mod history;
mod local_tool;
mod mcp;
mod migrations;
mod model_requests;
mod reconciliation;
mod replica;
mod resource_rules;
mod retirement;
mod retirement_report;
mod retirement_workflow;
mod revocations;
mod session_cleanup;
mod skill_loading;

mod store;
mod tasks;
mod timeline;
mod tool_execution;
mod workflow_recovery;
mod workspace;
#[cfg(test)]
pub(crate) use reconciliation::tests::workflow_receipts::accepted_workflow as seed_accepted_workflow;
#[cfg(test)]
pub(crate) use reconciliation::tests::{seed as seed_database_recovery, seed_waiting_receipt};
pub use store::SqliteStore;

pub struct SqliteInspector;

impl Inspector for SqliteInspector {
    fn preserve_facts(&self, path: &Path, cancel: &CancellationToken) -> io::Result<bool> {
        let Some(mut db) = open_readonly(path, cancel)? else {
            for suffix in ["-wal", "-shm", "-journal"] {
                if !matches!(fs::symlink_metadata(path_with_suffix(path, suffix)), Err(err) if err.kind() == io::ErrorKind::NotFound)
                {
                    return Err(invalid(
                        "运行数据库缺失但仍有相关文件，无法确认未决执行屏障，已拒绝恢复",
                    ));
                }
            }
            return Ok(false);
        };
        let tx = db.transaction().map_err(io::Error::other)?;
        let version: i64 = tx
            .pragma_query_value(None, "user_version", |row| row.get(0))
            .map_err(io::Error::other)?;
        if version < 1 {
            return Err(invalid("运行数据库版本无效，已拒绝恢复"));
        }
        let integrity: String = tx
            .pragma_query_value(None, "quick_check", |row| row.get(0))
            .map_err(io::Error::other)?;
        if integrity != "ok" {
            return Err(invalid("运行数据库完整性检查未通过，已拒绝恢复"));
        }
        if !has_table(&tx, "execution_barriers")? {
            if matches!(version, 1 | 2) {
                return Ok(false);
            }
            return Err(invalid(
                "运行数据库缺少执行屏障表，无法确认未决执行，已拒绝恢复",
            ));
        }
        let pending: bool = tx
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM execution_barriers WHERE state IN ('dispatched','unknown'))",
                [],
                |row| row.get(0),
            )
            .map_err(io::Error::other)?;
        if version < 5 {
            return Ok(pending);
        }
        // Check the lease table even when a barrier already requires preservation.
        // A missing table means the database cannot be verified.
        let leased: bool = tx
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM resource_leases WHERE state IN ('held','unknown'))",
                [],
                |row| row.get(0),
            )
            .map_err(io::Error::other)?;
        Ok(pending || leased)
    }

    fn active_runs(&self, path: &Path, cancel: &CancellationToken) -> io::Result<i64> {
        let Some(mut db) = open_readonly(path, cancel)? else {
            return Ok(0);
        };
        let tx = db.transaction().map_err(io::Error::other)?;
        if !has_table(&tx, "runs")? {
            return Ok(0);
        }
        tx.query_row(
            "SELECT COUNT(*) FROM runs
             WHERE state NOT IN ('succeeded','failed','cancelled','interrupted')
             AND json_extract(document,'$.sessionId') IS NOT NULL
             AND json_extract(document,'$.sessionId') != ''",
            [],
            |row| row.get(0),
        )
        .map_err(io::Error::other)
    }
}

fn open_readonly(path: &Path, cancel: &CancellationToken) -> io::Result<Option<Connection>> {
    if cancel.is_cancelled() {
        return Err(io::Error::new(
            io::ErrorKind::Interrupted,
            "Agent 数据核对已取消",
        ));
    }
    match fs::symlink_metadata(path) {
        Ok(info) if info.is_file() => {}
        Ok(_) => return Err(invalid("运行数据库不是普通文件，已拒绝检查")),
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    }
    // The state root may be a deployment-managed link. Do not follow a link
    // replacing the database file itself.
    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."))
        .canonicalize()?;
    let filename = path
        .file_name()
        .ok_or_else(|| invalid("运行数据库路径无效"))?;
    let mut db = Connection::open_with_flags(
        parent.join(filename),
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )
    .map_err(io::Error::other)?;
    db.busy_timeout(Duration::ZERO).map_err(io::Error::other)?;
    let cancel = cancel.clone();
    db.progress_handler(100, Some(move || cancel.is_cancelled()))
        .map_err(io::Error::other)?;
    Ok(Some(db))
}

fn has_table(db: &Connection, table: &str) -> io::Result<bool> {
    db.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type='table' AND name=?)",
        params![table],
        |row| row.get(0),
    )
    .map_err(io::Error::other)
}

fn path_with_suffix(path: &Path, suffix: &str) -> std::path::PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(suffix);
    name.into()
}

fn invalid(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}
