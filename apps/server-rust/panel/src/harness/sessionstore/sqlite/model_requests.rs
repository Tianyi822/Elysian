use super::invalid;
use crate::harness::state::{
    batch::reject,
    model_request::{ModelEvent, ModelRequest},
};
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

pub(super) fn write(db: &Connection, event: &ModelEvent, record: &ModelRequest) -> io::Result<bool> {
    if record.run_id != event.run_id || record.index < 0 || event.session_id.is_empty() {
        return Err(invalid("模型请求与运行身份不符"));
    }
    let over_limit = !event.workflow_id.is_empty() && account_workflow(db, event, record)?;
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
         WHERE id=?2 AND session_id=?3 AND workflow_id=?5 AND state='running'
           AND json_extract(document,'$.lastSeq')=?4",
            params![
                event.changes,
                event.run_id,
                event.session_id,
                event.previous_sequence,
                event.workflow_id,
            ],
        )
        .map_err(io::Error::other)?;
    if changed != 1 {
        return Err(invalid("模型请求所属运行已变化"));
    }
    Ok(over_limit)
}

fn account_workflow(db: &Connection, event: &ModelEvent, record: &ModelRequest) -> io::Result<bool> {
    let args = params![event.workflow_id, event.workflow_token_delta];
    if record.status == "running" {
        let changed = db.execute(
            "UPDATE workflow_instances SET document=json_set(document,
               '$.usage.modelRequests',COALESCE(document->>'$.usage.modelRequests',0)+1,
               '$.usage.tokens',COALESCE(document->>'$.usage.tokens',0)+?2,
               '$.revision',document->>'$.revision'+1,'$.allowedActions',json('[]'))
             WHERE id=?1 AND COALESCE(document->>'$.usage.modelRequests',0)<document->>'$.limits.modelRequests'
               AND COALESCE(document->>'$.usage.tokens',0)<=document->>'$.limits.tokens'-?2
               AND state IN ('queued','running','waiting-approval','waiting-resource','waiting-task','ready')
               AND COALESCE(document->>'$.gateClosed',0)=0",
            args,
        ).map_err(io::Error::other)?;
        return if changed == 1 { Ok(false) } else {
            Err(reject(409, "workflow-budget", "工作流模型请求或 token 预算不足"))
        };
    }
    db.query_row(
            "UPDATE workflow_instances SET document=json_set(document,
               '$.usage.tokens',COALESCE(document->>'$.usage.tokens',0)+?2,
               '$.revision',document->>'$.revision'+1,'$.allowedActions',json('[]'))
             WHERE id=?1 AND COALESCE(document->>'$.usage.tokens',0)+?2>=0
               AND typeof(COALESCE(document->>'$.usage.tokens',0)+?2)='integer'
             RETURNING document->>'$.usage.tokens'>document->>'$.limits.tokens'",
            args, |row| row.get(0),
    ).map_err(io::Error::other)
}
