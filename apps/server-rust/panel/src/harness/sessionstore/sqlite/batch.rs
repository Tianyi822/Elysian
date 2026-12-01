use super::{invalid, retirement::save_stopped_call};
use crate::harness::state::batch_execution::{BatchCall, BatchEvent, BatchSnapshot};
use rusqlite::{Connection, OptionalExtension, params};
use std::io;

const SNAPSHOT: &str = "SELECT CAST(r.document AS TEXT),CAST(t.document AS TEXT),r.state,r.id
    FROM runs r JOIN tasks t ON t.id=r.task_id
    WHERE r.session_id='' AND r.workflow_id='' AND json_extract(t.document,'$.kind')='tool-batch'";

pub(super) fn snapshot(db: &Connection, id: &str) -> io::Result<Option<BatchSnapshot>> {
    let record = db
        .query_row(&format!("{SNAPSHOT} AND r.id=?"), [id], decode_row)
        .optional()
        .map_err(io::Error::other)?;
    record.map(decode).transpose()
}

pub(super) fn queued(db: &Connection) -> io::Result<bool> {
    db.query_row(
        "SELECT EXISTS(SELECT 1 FROM runs r JOIN tasks t ON t.id=r.task_id
         WHERE r.state='queued' AND r.session_id='' AND r.workflow_id='' AND json_extract(t.document,'$.kind')='tool-batch')",
        [], |row| row.get(0),
    ).map_err(io::Error::other)
}

pub(super) fn next(db: &Connection) -> io::Result<Option<BatchSnapshot>> {
    let record = db
        .query_row(
            &format!("{SNAPSHOT} AND r.state='queued' ORDER BY r.rowid LIMIT 1"),
            [],
            decode_row,
        )
        .optional()
        .map_err(io::Error::other)?;
    record.map(decode).transpose()
}

fn decode_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<(String, String, String, String)> {
    Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
}

fn decode((run, task, status, id): (String, String, String, String)) -> io::Result<BatchSnapshot> {
    let record = BatchSnapshot::decode(&run, &task)?;
    if record.run.status != status || record.run.id != id {
        return Err(invalid("批处理运行索引与持久事实不符"));
    }
    Ok(record)
}

pub(super) fn running(db: &Connection) -> io::Result<Vec<BatchSnapshot>> {
    let mut query = db
        .prepare(&format!(
            "{SNAPSHOT} AND r.state='running' ORDER BY r.rowid"
        ))
        .map_err(io::Error::other)?;
    let rows = query.query_map([], decode_row).map_err(io::Error::other)?;
    rows.map(|row| decode(row.map_err(io::Error::other)?))
        .collect()
}

pub(super) fn event(db: &Connection, event: &BatchEvent) -> io::Result<()> {
    db.execute(
        "INSERT INTO run_events(run_id,seq,document) VALUES(?,?,?)",
        params![event.run_id, event.sequence, event.document],
    )
    .map_err(io::Error::other)?;
    let changed=db.execute("UPDATE runs SET document=json_patch(document,?1),
        state=COALESCE(json_extract(?1,'$.status'),state), ended_at=COALESCE(json_extract(?1,'$.endedAt'),ended_at)
        WHERE id=?2 AND session_id='' AND workflow_id=''",
        params![event.changes.to_string(),event.run_id]).map_err(io::Error::other)?;
    if changed != 1 {
        return Err(invalid("批处理运行记录已变化"));
    }
    Ok(())
}

pub(super) fn read_call(db: &Connection, run: &str, index: usize) -> io::Result<Option<BatchCall>> {
    let index = i64::try_from(index).map_err(io::Error::other)?;
    let raw: Option<String> = db
        .query_row(
            "SELECT CAST(document AS TEXT) FROM calls WHERE run_id=? AND step_index=?",
            params![run, index],
            |row| row.get(0),
        )
        .optional()
        .map_err(io::Error::other)?;
    raw.map(|raw| serde_json::from_str(&raw).map_err(io::Error::other))
        .transpose()
}

pub(super) fn save_call(db: &Connection, call: &BatchCall) -> io::Result<()> {
    let index = i64::try_from(call.step_index).map_err(io::Error::other)?;
    let changed=db.execute("INSERT INTO calls(id,run_id,step_index,state,document)
        VALUES(?,?,?,?,?) ON CONFLICT(id) DO UPDATE SET state=excluded.state,document=excluded.document
        WHERE calls.run_id=excluded.run_id AND calls.step_index=excluded.step_index AND calls.state='running'",
        params![call.id,call.run_id,index,call.status,call.document()?]).map_err(io::Error::other)?;
    if changed != 1 {
        return Err(invalid("工具调用记录已变化"));
    }
    Ok(())
}

pub(super) fn count_succeeded(db: &Connection, run: &str) -> io::Result<usize> {
    let count: i64 = db
        .query_row(
            "SELECT COUNT(*) FROM calls WHERE run_id=? AND state='succeeded'",
            [run],
            |row| row.get(0),
        )
        .map_err(io::Error::other)?;
    usize::try_from(count).map_err(io::Error::other)
}

pub(super) fn interrupt_calls(db: &Connection, run: &str, at: &str) -> io::Result<()> {
    let mut query = db
        .prepare("SELECT id FROM calls WHERE run_id=? AND state='running' ORDER BY rowid")
        .map_err(io::Error::other)?;
    for row in query
        .query_map([run], |row| row.get::<_, String>(0))
        .and_then(|rows| rows.collect::<rusqlite::Result<Vec<_>>>())
        .map_err(io::Error::other)?
    {
        save_stopped_call(db, run, &row, at, "interrupted")?;
    }
    Ok(())
}

pub(super) fn prune(db: &Connection, cutoff: &str) -> io::Result<()> {
    let mut query = db.prepare(
        "SELECT r.id, r.task_id FROM runs r JOIN tasks t ON t.id=r.task_id
         WHERE r.session_id='' AND r.workflow_id='' AND json_extract(t.document,'$.kind')='tool-batch'
           AND r.state IN ('succeeded','failed','cancelled','interrupted')
           AND r.ended_at<>'' AND julianday(r.ended_at)<julianday(?)
           AND NOT EXISTS(SELECT 1 FROM resource_leases l WHERE l.run_id=r.id AND l.state IN ('held','unknown'))
           AND NOT EXISTS(SELECT 1 FROM execution_barriers b WHERE b.run_id=r.id AND b.state IN ('dispatched','unknown'))",
    ).map_err(io::Error::other)?;
    let expired = query
        .query_map([cutoff], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })
        .and_then(|rows| rows.collect::<rusqlite::Result<Vec<_>>>())
        .map_err(io::Error::other)?;
    for (id, task) in expired {
        db.execute(
            "INSERT OR IGNORE INTO agent_record_cleanup(owner_kind,owner_id) VALUES('batch-run',?)",
            [&id],
        )
        .map_err(io::Error::other)?;
        for table in [
            "agent_record_outbox",
            "agent_record_dirty",
            "agent_record_watermarks",
        ] {
            db.execute(
                &format!("DELETE FROM {table} WHERE owner_kind='batch-run' AND owner_id=?"),
                [&id],
            )
            .map_err(io::Error::other)?;
        }
        db.execute("DELETE FROM runs WHERE id=?", [&id])
            .map_err(io::Error::other)?;
        db.execute("DELETE FROM tasks WHERE id=? AND session_id='' AND NOT EXISTS(SELECT 1 FROM runs WHERE task_id=?)",
            params![task,task]).map_err(io::Error::other)?;
    }
    Ok(())
}
