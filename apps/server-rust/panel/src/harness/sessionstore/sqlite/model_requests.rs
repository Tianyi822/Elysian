use super::invalid;
use crate::harness::state::model_request::{ModelEvent, ModelRequest};
use elysian_go_compat::escape_json_for_go;
use rusqlite::{Connection, OptionalExtension, params};
use std::io;

pub(super) fn read(db: &Connection, run_id: &str, id: &str) -> io::Result<Option<ModelRequest>> {
    let row = db.query_row(
        "SELECT request_index,state,CAST(document AS TEXT) FROM model_requests WHERE id=? AND run_id=?",
        params![id, run_id],
        |row| Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?, row.get::<_, String>(2)?)),
    ).optional().map_err(io::Error::other)?;
    row.map(|(index, status, document)| {
        let record: ModelRequest = serde_json::from_str(&document).map_err(io::Error::other)?;
        if record.id != id
            || record.run_id != run_id
            || record.index != index
            || record.status != status
        {
            return Err(invalid("模型请求索引与持久事实不符"));
        }
        Ok(record)
    })
    .transpose()
}

pub(super) fn write(db: &Connection, event: &ModelEvent, record: &ModelRequest) -> io::Result<()> {
    if record.run_id != event.run_id || record.index < 0 || event.session_id.is_empty() {
        return Err(invalid("模型请求与运行身份不符"));
    }
    let document = escape_json_for_go(&serde_json::to_string(record)?);
    // Match the Go write order. Table triggers capture each fact in the same transaction.
    let changed = match record.status.as_str() {
        "running" => db.execute(
            "INSERT INTO model_requests(id,run_id,request_index,state,document)
             SELECT ?1,?2,?3,?4,?5 WHERE NOT EXISTS(
               SELECT 1 FROM model_requests WHERE run_id=?2 AND state='running')
             ON CONFLICT DO NOTHING",
            params![
                record.id,
                record.run_id,
                record.index,
                record.status,
                document
            ],
        ),
        "succeeded" | "failed" | "cancelled" => db.execute(
            "UPDATE model_requests SET state=?1,document=?2
             WHERE id=?3 AND run_id=?4 AND request_index=?5 AND state='running'",
            params![
                record.status,
                document,
                record.id,
                record.run_id,
                record.index
            ],
        ),
        _ => return Err(invalid("模型请求状态无效")),
    }
    .map_err(io::Error::other)?;
    if changed != 1 {
        return Err(invalid("模型请求已变化"));
    }
    db.execute(
        "INSERT INTO run_events(run_id,seq,document) VALUES(?,?,?)",
        params![event.run_id, event.sequence, event.document],
    )
    .map_err(io::Error::other)?;
    let changed = db
        .execute(
            "UPDATE runs SET document=json_patch(document,?1)
         WHERE id=?2 AND session_id=?3 AND workflow_id='' AND state='running'
           AND json_extract(document,'$.lastSeq')=?4",
            params![
                event.changes,
                event.run_id,
                event.session_id,
                event.previous_sequence
            ],
        )
        .map_err(io::Error::other)?;
    if changed != 1 {
        return Err(invalid("模型请求所属运行已变化"));
    }
    Ok(())
}
