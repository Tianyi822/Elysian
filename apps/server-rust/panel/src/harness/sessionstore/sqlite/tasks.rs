use super::{chat, history, invalid, store};
use crate::harness::{
    chat::rejection,
    sessionstore::FactPage,
    state::{chat::WorkingMemory, page_size},
};
use rusqlite::{Connection, OptionalExtension, params};
use serde::Deserialize;
use serde_json::value::{RawValue, to_raw_value};
use std::{collections::BTreeMap, io};

pub(super) fn details(db: &Connection, id: &str) -> io::Result<Box<RawValue>> {
    let (raw, task) = find(db, id)?;
    project_task(db, id, &task.session_id, &raw)
}

pub(super) fn list(
    db: &Connection,
    session: &str,
    cursor: i64,
    limit: i64,
) -> io::Result<FactPage> {
    if store::read_session(db, session)?.is_none() {
        return Err(rejection(404, "session-not-found", "Agent 会话不存在"));
    }
    let limit = page_size(limit, 50)?;
    let mut statement = db
        .prepare(
            "SELECT rowid,id,CAST(document AS TEXT) FROM tasks
         WHERE session_id=?1 AND (?2=0 OR rowid<?2) ORDER BY rowid DESC LIMIT ?3",
        )
        .map_err(io::Error::other)?;
    let mut rows = statement
        .query(params![session, cursor, limit + 1])
        .map_err(io::Error::other)?;
    let mut items = Vec::new();
    let mut last: i64 = 0;
    while let Some(row) = rows.next().map_err(io::Error::other)? {
        if items.len() as i64 == limit {
            return Ok(FactPage {
                items,
                next_cursor: Some(last.to_string()),
                has_more: true,
            });
        }
        last = row.get(0).map_err(io::Error::other)?;
        let id: String = row.get(1).map_err(io::Error::other)?;
        let raw: String = row.get(2).map_err(io::Error::other)?;
        items.push(project_task(
            db,
            &id,
            session,
            &RawValue::from_string(raw)?,
        )?);
    }
    Ok(FactPage {
        items,
        next_cursor: None,
        has_more: false,
    })
}

fn project_task(
    db: &Connection,
    id: &str,
    session: &str,
    raw: &RawValue,
) -> io::Result<Box<RawValue>> {
    let mut task = fields(raw)?;
    task.remove("latestRun");
    if let Some((run_id, run)) = latest(db, id)? {
        let status = memory_status(&run)?;
        if status.is_empty() {
            task.remove("memoryStatus");
        } else {
            task.insert("memoryStatus".into(), to_raw_value(&status)?);
        }
        task.insert(
            "latestRun".into(),
            history::project_run(db, session, &run_id, &run, None)?,
        );
    }
    to_raw_value(&task).map_err(io::Error::other)
}

pub(super) fn memory(db: &Connection, id: &str, revision: i64) -> io::Result<Box<RawValue>> {
    let (_, task) = find(db, id)?;
    if !matches!(task.kind.as_str(), "agent" | "workflow") {
        return Err(rejection(
            400,
            "invalid-task",
            "该任务不包含 Agent 工作记忆",
        ));
    }
    if revision < 0 {
        return Err(rejection(400, "invalid-revision", "工作记忆版本不能为负数"));
    }
    let row: Option<(i64, String)> = db.query_row(
        "SELECT revision,CAST(document AS TEXT) FROM working_memories WHERE task_id=?1 AND (?2=0 OR revision=?2)
         ORDER BY revision DESC LIMIT 1",
        params![id, revision], |row| Ok((row.get(0)?, row.get(1)?)),
    ).optional().map_err(io::Error::other)?;
    let mut memory = match row {
        Some((stored, raw)) => {
            let memory: WorkingMemory = serde_json::from_str(&raw).map_err(io::Error::other)?;
            if memory.task_id != id || memory.revision != stored {
                return Err(invalid("工作记忆索引与持久事实不符"));
            }
            memory
        }
        None if revision == 0 => WorkingMemory::empty(id),
        None => return Err(rejection(404, "memory-not-found", "工作记忆版本不存在")),
    };
    memory.objective = task.goal;
    if let Some((_, run)) = latest(db, id)? {
        memory.memory_status = memory_status(&run)?;
    }
    let excluded: bool = db
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM context_exclusions WHERE kind='memory' AND id=?)",
            [format!("{id}:{}", memory.revision)],
            |row| row.get(0),
        )
        .map_err(io::Error::other)?;
    if excluded {
        memory.memory_status = "invalidated".into();
    }
    to_raw_value(&memory).map_err(io::Error::other)
}

#[derive(Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct Task {
    kind: String,
    session_id: String,
    goal: String,
}

fn find(db: &Connection, id: &str) -> io::Result<(Box<RawValue>, Task)> {
    let raw =
        chat::task(db, id)?.ok_or_else(|| rejection(404, "task-not-found", "Agent 任务不存在"))?;
    let task = serde_json::from_str(raw.get()).map_err(io::Error::other)?;
    Ok((raw, task))
}

fn latest(db: &Connection, id: &str) -> io::Result<Option<(String, Box<RawValue>)>> {
    let row: Option<(String, String)> = db.query_row(
        "SELECT id,CAST(document AS TEXT) FROM runs WHERE task_id=? ORDER BY run_number DESC LIMIT 1",
        [id], |row| Ok((row.get(0)?, row.get(1)?)),
    ).optional().map_err(io::Error::other)?;
    row.map(|(id, raw)| Ok((id, RawValue::from_string(raw)?)))
        .transpose()
}

fn memory_status(run: &RawValue) -> io::Result<String> {
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Run {
        #[serde(default)]
        status: String,
        #[serde(default)]
        memory_status: String,
    }
    let run: Run = serde_json::from_str(run.get()).map_err(io::Error::other)?;
    Ok(
        if matches!(
            run.status.as_str(),
            "queued"
                | "running"
                | "waiting-input"
                | "waiting-approval"
                | "waiting-resource"
                | "waiting-task"
                | "waiting-recovery"
                | "waiting-model"
                | "waiting-storage"
        ) {
            "stale".into()
        } else {
            run.memory_status
        },
    )
}

fn fields(value: &RawValue) -> io::Result<BTreeMap<String, Box<RawValue>>> {
    serde_json::from_str(value.get()).map_err(io::Error::other)
}
