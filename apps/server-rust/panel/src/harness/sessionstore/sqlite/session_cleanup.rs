use super::{history, invalid};
use crate::{harness::state::batch::reject, task_records::Reference, tools::digest};
use elysian_go_compat::escape_json_for_go;
use nix::{
    dir::Dir,
    errno::Errno,
    fcntl::{AtFlags, Flock, FlockArg, OFlag, open, openat},
    sys::stat::{Mode, SFlag, fstat, fstatat},
    unistd::{UnlinkatFlags, fsync, unlinkat},
};
use rusqlite::{Connection, params};
use std::{io, path::Path};
use tokio_util::sync::CancellationToken;

pub(super) fn delete(db: &Connection, session_id: &str) -> io::Result<Vec<String>> {
    let exists: bool = db
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM sessions WHERE id=?)",
            [session_id],
            |row| row.get(0),
        )
        .map_err(io::Error::other)?;
    if !exists {
        return Err(reject(404, "not-found", "会话不存在"));
    }
    let runs = ids(
        db,
        "SELECT id FROM runs WHERE session_id=? ORDER BY rowid",
        session_id,
    )?;
    for reference in history::documents::<Reference>(
        db,
        "SELECT document->'$.task' FROM operations
         WHERE run_id IN (SELECT id FROM runs WHERE session_id=?)
         AND state IN ('dispatched','unknown','waiting-task') AND json_type(document,'$.task')='object'
         AND COALESCE(document->>'$.capability.name','') NOT IN
             ('website_deployment_cancel','build_cancel','docker_image_pull_cancel')",
        session_id,
    )? {
        enqueue(db, &reference)?;
    }
    delete_rows(db, session_id)?;
    Ok(runs)
}

pub(super) fn prune(db: &Connection, cutoff: &str) -> io::Result<()> {
    for session_id in ids(
        db,
        "SELECT id FROM sessions WHERE active_run_id='' AND active_workflow_id=''
         AND julianday(last_activity_at)<julianday(?)
         AND NOT EXISTS(SELECT 1 FROM runs WHERE session_id=sessions.id AND state IN
             ('queued','running','waiting-input','waiting-approval','waiting-resource',
              'waiting-task','waiting-recovery','waiting-model','waiting-storage','recovery-required'))
         AND NOT EXISTS(SELECT 1 FROM resource_leases l JOIN runs r ON r.id=l.run_id
             WHERE r.session_id=sessions.id AND l.state IN ('held','unknown'))
         AND NOT EXISTS(SELECT 1 FROM execution_barriers b JOIN runs r ON r.id=b.run_id
             WHERE r.session_id=sessions.id AND b.state IN ('dispatched','unknown'))
         ORDER BY rowid",
        cutoff,
    )? {
        delete_rows(db, &session_id)?;
    }
    Ok(())
}

fn delete_rows(db: &Connection, session_id: &str) -> io::Result<()> {
    super::replica::purge_owner(db, "session", session_id)?;
    for sql in [
        "INSERT OR IGNORE INTO workspace_cleanup(task_id) SELECT id FROM tasks WHERE session_id=?",
        "DELETE FROM execution_barriers WHERE run_id IN (SELECT id FROM runs WHERE session_id=?)",
        "DELETE FROM resource_leases WHERE run_id IN (SELECT id FROM runs WHERE session_id=?)",
        "DELETE FROM runs WHERE session_id=?",
        // V2 scopes reference Tasks, so their owning instances must be deleted first.
        "DELETE FROM workflow_instances WHERE session_id=?",
        "DELETE FROM tasks WHERE session_id=?",
        "DELETE FROM sessions WHERE id=?",
    ] {
        db.execute(sql, [session_id]).map_err(io::Error::other)?;
    }
    Ok(())
}

pub(super) fn enqueue(db: &Connection, reference: &Reference) -> io::Result<()> {
    if reference.domain.is_empty() || (reference.id.is_empty() && reference.request_id.is_empty()) {
        return Ok(());
    }
    let document = escape_json_for_go(&serde_json::to_string(reference)?);
    let id = digest(document.as_bytes());
    db.execute(
        "INSERT INTO session_task_cleanup(id,document) VALUES(?1,?2)
         ON CONFLICT(id) DO UPDATE SET retry_at=''",
        params![id, document],
    )
    .map_err(io::Error::other)?;
    Ok(())
}

// Claim the attempt before contacting the domain so restarts preserve the backoff.
pub(super) fn claim(
    db: &Connection,
    now: &str,
    retry_at: &str,
) -> io::Result<Vec<(String, Reference)>> {
    let mut query = db
        .prepare(
            "SELECT id,document FROM session_task_cleanup WHERE retry_at<=?
         ORDER BY retry_at,id LIMIT 32",
        )
        .map_err(io::Error::other)?;
    let rows: Vec<(String, String)> = query
        .query_map([now], |row| Ok((row.get(0)?, row.get(1)?)))
        .and_then(|rows| rows.collect())
        .map_err(io::Error::other)?;
    drop(query);
    let mut claimed = Vec::with_capacity(rows.len());
    for (id, document) in rows {
        let reference: Reference = serde_json::from_str(&document)?;
        let canonical = escape_json_for_go(&serde_json::to_string(&reference)?);
        if id != digest(canonical.as_bytes()) {
            return Err(invalid("任务取消账本与登记身份不符"));
        }
        db.execute(
            "UPDATE session_task_cleanup SET retry_at=?2 WHERE id=?1",
            params![id, retry_at],
        )
        .map_err(io::Error::other)?;
        claimed.push((id, reference));
    }
    Ok(claimed)
}

pub(super) fn clean_workspaces(
    db: &Connection,
    path: &Path,
    cancel: &CancellationToken,
) -> io::Result<()> {
    let tasks = ids(
        db,
        "SELECT task_id FROM workspace_cleanup WHERE NOT EXISTS
         (SELECT 1 FROM tasks WHERE tasks.id=workspace_cleanup.task_id) AND task_id<>?
         ORDER BY rowid",
        "",
    )?;
    if tasks.is_empty() || cancel.is_cancelled() {
        return Ok(());
    }
    let directory = OFlag::O_DIRECTORY | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC;
    let root = match open(path, directory, Mode::empty()) {
        Ok(root) => Some(root),
        Err(Errno::ENOENT) => None,
        Err(error) => return Err(error.into()),
    };
    for task in tasks {
        if cancel.is_cancelled() {
            return Ok(());
        }
        if !valid_task(&task) {
            return Err(invalid("Invalid workspace cleanup identity"));
        }
        if let Some(root) = &root {
            let lock = openat(
                root,
                ".lock",
                OFlag::O_RDWR
                    | OFlag::O_CREAT
                    | OFlag::O_NOFOLLOW
                    | OFlag::O_NONBLOCK
                    | OFlag::O_CLOEXEC,
                Mode::S_IRUSR | Mode::S_IWUSR,
            )?;
            let lock = match Flock::lock(lock, FlockArg::LockExclusiveNonblock) {
                Ok(lock) => lock,
                Err((_, Errno::EWOULDBLOCK)) => return Ok(()),
                Err((_, error)) => return Err(error.into()),
            };
            let opened = fstat(&*lock)?;
            let current = fstatat(root, ".lock", AtFlags::AT_SYMLINK_NOFOLLOW)?;
            if opened.st_nlink != 1
                || SFlag::from_bits_truncate(opened.st_mode) & SFlag::S_IFMT != SFlag::S_IFREG
                || opened.st_dev != current.st_dev
                || opened.st_ino != current.st_ino
            {
                return Err(invalid("Workspace cleanup lock identity changed"));
            }
            let prefix = format!("{task}.");
            let sequence = format!("{task}.sequence");
            let mut directory = Dir::openat(root, ".", directory, Mode::empty())?;
            for entry in directory.iter() {
                if cancel.is_cancelled() {
                    return Ok(());
                }
                let entry = entry?;
                let name = entry.file_name();
                let bytes = name.to_bytes();
                if bytes == sequence.as_bytes()
                    || (bytes.starts_with(prefix.as_bytes()) && bytes.ends_with(b".tar"))
                {
                    match unlinkat(root, name, UnlinkatFlags::NoRemoveDir) {
                        Ok(()) | Err(Errno::ENOENT) => (),
                        Err(error) => return Err(error.into()),
                    }
                }
            }
            fsync(root)?;
        }
        db.execute("DELETE FROM workspace_cleanup WHERE task_id=?", [&task])
            .map_err(io::Error::other)?;
    }
    Ok(())
}

fn valid_task(task: &str) -> bool {
    let mut bytes = task.bytes();
    task.len() <= 128
        && bytes
            .next()
            .is_some_and(|byte| byte.is_ascii_alphanumeric())
        && bytes.all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
}

fn ids(db: &Connection, sql: &str, parameter: &str) -> io::Result<Vec<String>> {
    let mut query = db.prepare(sql).map_err(io::Error::other)?;
    query
        .query_map([parameter], |row| row.get(0))
        .and_then(|rows| rows.collect())
        .map_err(io::Error::other)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::harness::{
        reconciliation::database_reference,
        sessionstore::sqlite::{seed_waiting_receipt, tool_execution},
        state::tool_execution::{ExecutedTool, ToolOutcome},
    };
    use serde_json::{json, value::to_raw_value};

    const NOW: &str = "2026-12-02T00:00:00Z";
    const RETRY: &str = "2026-12-02T00:00:30Z";

    #[test]
    fn deletion_rolls_back_all_ledgers_together_then_survives_retry() {
        let mut db = Connection::open_in_memory().unwrap();
        db.pragma_update(None, "foreign_keys", true).unwrap();
        db.execute_batch(include_str!(concat!(
            env!("OUT_DIR"),
            "/harness-schema.sql"
        )))
        .unwrap();
        let original = seed_waiting_receipt(&db);
        prune(&db, NOW).unwrap();
        let tx = db.transaction().unwrap();
        assert_eq!(delete(&tx, "session").unwrap(), ["run"]);
        tx.rollback().unwrap();
        assert!(claim(&db, NOW, RETRY).unwrap().is_empty());
        assert_eq!(
            ids(&db, "SELECT id FROM sessions WHERE id=?", "session").unwrap(),
            ["session"]
        );

        let tx = db.transaction().unwrap();
        assert_eq!(delete(&tx, "session").unwrap(), ["run"]);
        tx.commit().unwrap();
        assert!(delete(&db, "session").is_err());
        for table in [
            "sessions",
            "runs",
            "tasks",
            "operations",
            "execution_barriers",
            "resource_leases",
        ] {
            let count: i64 = db
                .query_row(&format!("SELECT count(*) FROM {table}"), [], |row| {
                    row.get(0)
                })
                .unwrap();
            assert_eq!(count, 0, "{table}");
        }
        assert_eq!(
            ids(
                &db,
                "SELECT task_id FROM workspace_cleanup WHERE task_id=?",
                "task"
            )
            .unwrap(),
            ["task"]
        );
        assert_eq!(
            ids(
                &db,
                "SELECT owner_id FROM agent_record_cleanup WHERE owner_kind=?",
                "session"
            )
            .unwrap(),
            ["session"]
        );
        let claimed = claim(&db, NOW, RETRY).unwrap();
        assert_eq!(claimed.len(), 1);
        assert!(claimed[0].1 == original);
        assert!(claim(&db, NOW, RETRY).unwrap().is_empty());
        assert!(claim(&db, RETRY, RETRY).unwrap() == claimed);
    }

    #[test]
    fn late_acceptance_is_moved_to_cleanup_without_recreating_chat_facts() {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch(include_str!(concat!(
            env!("OUT_DIR"),
            "/harness-schema.sql"
        )))
        .unwrap();
        let arguments = json!({
            "engine":"Redis","version":"7","database":"cache","requestId":"a".repeat(64)
        })
        .to_string();
        let expected = database_reference(&arguments).unwrap();
        let mut original = expected.clone();
        original.id.clear();
        let operation = to_raw_value(&json!({
            "id":"removed-operation","runId":"removed-run","taskId":"removed-task",
            "modelRequestId":"removed-model","callIndex":0,"modelCallId":"model-call",
            "argumentsJson":arguments,"capability":{"name":"database_provision"},
            "snapshotDigest":"frozen","workspaceRevision":0,"policy":"direct",
            "status":"dispatched","task":original,"callId":"removed-call","createdAt":NOW
        }))
        .unwrap();
        let mismatched = ToolOutcome::Accepted(
            to_raw_value(&json!({
                "value":{"id":"unexpected","requestId":expected.request_id},"task":expected
            }))
            .unwrap(),
        );
        assert!(tool_execution::finish(&db, &operation, &mismatched, NOW).is_err());
        assert!(claim(&db, NOW, RETRY).unwrap().is_empty());
        let receipt = ToolOutcome::Accepted(
            to_raw_value(&json!({
                "value":{"id":expected.id,"requestId":expected.request_id},"task":expected
            }))
            .unwrap(),
        );
        assert!(matches!(
            tool_execution::finish(&db, &operation, &receipt, NOW).unwrap(),
            ExecutedTool::WaitingTask
        ));
        assert_eq!(claim(&db, NOW, RETRY).unwrap().len(), 1);
        let runs: i64 = db
            .query_row("SELECT count(*) FROM runs", [], |row| row.get(0))
            .unwrap();
        assert_eq!(runs, 0);
    }
}
