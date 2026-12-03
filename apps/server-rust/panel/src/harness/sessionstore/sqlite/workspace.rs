use super::invalid;
use crate::harness::workspace::{Error, Version};
use rusqlite::{Connection, OptionalExtension, params};

use std::io;

pub(super) fn current(
    db: &Connection,
    task: &str,
    require_idle: bool,
) -> io::Result<(Option<Version>, bool)> {
    let (kind, session): (String, String) = db
        .query_row(
            "SELECT document->>'$.kind', session_id FROM tasks WHERE id=?",
            [task],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()
        .map_err(io::Error::other)?
        .ok_or_else(|| Error::new(404, "task-not-found", "Agent 任务不存在"))?;
    if !matches!(kind.as_str(), "agent" | "workflow") || session.is_empty() {
        return Err(Error::new(
            400,
            "workspace-task-required",
            "工作区仅适用于会话内的 Agent 或工作流任务",
        )
        .into());
    }
    if require_idle {
        let active: bool = db
            .query_row(
                "SELECT active_run_id<>'' OR active_workflow_id<>'' FROM sessions WHERE id=?",
                [&session],
                |row| row.get(0),
            )
            .optional()
            .map_err(io::Error::other)?
            .ok_or_else(|| Error::new(404, "session-not-found", "Agent 会话不存在"))?;
        if active {
            return Err(Error::new(
                409,
                "session-busy",
                "会话仍有任务排队、运行或等待审批，请结束后再修改工作区",
            )
            .into());
        }
        let active: bool = db
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM runs WHERE task_id=? AND state NOT IN
            ('succeeded','failed','cancelled','interrupted'))",
                [task],
                |row| row.get(0),
            )
            .map_err(io::Error::other)?;
        if active {
            return Err(Error::new(409, "task-busy", "任务尚未结束，不能修改工作区").into());
        }
    }
    let row: Option<(i64, String)> = db
        .query_row(
            "SELECT revision,CAST(document AS TEXT) FROM workspace_versions WHERE task_id=?",
            [task],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()
        .map_err(io::Error::other)?;
    let version = row
        .map(|(revision, document)| {
            let version: Version = serde_json::from_str(&document).map_err(io::Error::other)?;
            if version.task_id != task || version.revision != revision || !version.valid() {
                return Err(invalid("工作区数据库版本指针损坏"));
            }
            Ok(version)
        })
        .transpose()?;
    let key = format!("{task}:{}", version.as_ref().map_or(0, |v| v.revision));
    let quarantined = db
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM context_exclusions WHERE kind='workspace' AND id=?)",
            [&key],
            |row| row.get(0),
        )
        .map_err(io::Error::other)?;
    Ok((version, quarantined))
}

pub(super) fn commit(db: &Connection, version: &Version, require_idle: bool) -> io::Result<()> {
    if !version.valid() {
        return Err(Error::new(400, "invalid-workspace-version", "工作区候选版本无效").into());
    }
    let (current, quarantined) = current(db, &version.task_id, require_idle)?;
    if current.as_ref().map_or(0, |current| current.revision) != version.base_revision {
        return Err(Error::conflict().into());
    }
    let document = serde_json::to_string(version)?;
    let changed = if version.base_revision == 0 {
        db.execute(
            "INSERT INTO workspace_versions(task_id,revision,document) VALUES(?,?,?)
            ON CONFLICT(task_id) DO NOTHING",
            params![version.task_id, version.revision, document],
        )
    } else {
        db.execute(
            "UPDATE workspace_versions SET revision=?2,document=?3 WHERE task_id=?1 AND revision=?4",
            params![version.task_id, version.revision, document, version.base_revision],
        )
    }.map_err(io::Error::other)?;
    if changed != 1 {
        return Err(Error::conflict().into());
    }
    if version.file_count > 0 && quarantined {
        db.execute(
            "INSERT OR IGNORE INTO context_exclusions(kind,id) VALUES('workspace',?)",
            [format!("{}:{}", version.task_id, version.revision)],
        )
        .map_err(io::Error::other)?;
    }
    Ok(())
}

pub(super) fn queue_orphan(db: &Connection, task: &str) -> io::Result<()> {
    db.execute(
        "INSERT OR IGNORE INTO workspace_cleanup(task_id)
        SELECT ?1 WHERE NOT EXISTS(SELECT 1 FROM tasks WHERE id=?1)",
        [task],
    )
    .map_err(io::Error::other)?;
    Ok(())
}
