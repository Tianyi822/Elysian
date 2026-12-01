use crate::harness::{
    sessionstore::{AcceptedRequest, EnvironmentRevision, FactPage, RunQuery},
    state::{
        ActivityCursor, ChatMessage, MessageRunConfig, SessionOrder, model_request::ModelRequest,
        number_cursor, page_size,
    },
};
use rusqlite::{Connection, OptionalExtension, Rows, params};
use serde::Deserialize;
use serde_json::value::{RawValue, to_raw_value};
use std::{collections::BTreeMap, io};

pub(super) fn environment(db: &Connection, id: &str) -> io::Result<Option<EnvironmentRevision>> {
    let record: Option<(i64, String)> = db
        .query_row(
            "SELECT revision,CAST(document AS TEXT) FROM environments WHERE session_id=?
             ORDER BY revision DESC LIMIT 1",
            [id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()
        .map_err(io::Error::other)?;
    record
        .map(|(revision, raw)| {
            Ok(EnvironmentRevision {
                revision,
                document: decode(raw)?,
            })
        })
        .transpose()
}

pub(super) fn session_messages(
    db: &Connection,
    id: &str,
    after: i64,
    limit: i64,
) -> io::Result<FactPage> {
    let session = super::store::read_session(db, id)?
        .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "Agent 会话不存在"))?;
    let last = number_cursor(&session.last_seq).map_err(io::Error::other)?;
    if after > last {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "消息游标超过当前会话进度",
        ));
    }
    let limit = page_size(limit, 100).map_err(io::Error::other)?;
    let mut statement = db.prepare(
        "SELECT m.seq,CAST(m.document AS TEXT),r.state,
           json_extract(r.document,'$.model.model'),json_extract(r.document,'$.model.service.name'),
           json_extract(r.document,'$.model.id'),json_extract(r.document,'$.model.revision'),
           json_extract(r.document,'$.selection.reasoningLevel'),
           EXISTS(SELECT 1 FROM context_exclusions x WHERE x.kind='message' AND x.id=m.id)
         FROM messages m JOIN runs r ON r.id=m.run_id
         WHERE m.session_id=?1 AND m.seq>?2 AND COALESCE(json_extract(r.document,'$.supersededByRunId'),'')=''
         ORDER BY m.seq LIMIT ?3"
    ).map_err(io::Error::other)?;
    let mut rows = statement
        .query(params![id, after, limit + 1])
        .map_err(io::Error::other)?;
    let mut items = Vec::new();
    let mut last = after;
    let mut has_more = false;
    while let Some(row) = rows.next().map_err(io::Error::other)? {
        if items.len() as i64 == limit {
            has_more = true;
            break;
        }
        last = row.get(0).map_err(io::Error::other)?;
        let raw: String = row.get(1).map_err(io::Error::other)?;
        let mut message: ChatMessage = serde_json::from_str(&raw).map_err(io::Error::other)?;
        let get_text = |index| {
            row.get::<_, Option<String>>(index)
                .map(Option::unwrap_or_default)
                .map_err(io::Error::other)
        };
        message.run_status = row.get(2).map_err(io::Error::other)?;
        message.run_config = Some(MessageRunConfig {
            model_name: get_text(3)?,
            model_service: get_text(4)?,
            model_profile_id: get_text(5)?,
            model_revision: row
                .get::<_, Option<i64>>(6)
                .map_err(io::Error::other)?
                .unwrap_or_default(),
            reasoning_level: get_text(7)?,
        });
        message.quarantined = row.get(8).map_err(io::Error::other)?;
        items.push(serde_json::value::to_raw_value(&message).map_err(io::Error::other)?);
    }
    Ok(FactPage {
        items,
        next_cursor: Some(last.to_string()),
        has_more,
    })
}

pub(super) fn list_sessions(
    db: &Connection,
    order: &SessionOrder,
    limit: i64,
) -> io::Result<FactPage> {
    let limit = page_size(limit, 50)?;
    match order {
        SessionOrder::Created(cursor) => {
            let mut statement = db.prepare(
                "SELECT rowid, CAST(document AS TEXT) FROM sessions WHERE (?1=0 OR rowid<?1) ORDER BY rowid DESC LIMIT ?2"
            ).map_err(io::Error::other)?;
            let rows = statement
                .query(params![cursor, limit + 1])
                .map_err(io::Error::other)?;
            let (items, last, has_more) = page(rows, limit)?;
            Ok(FactPage {
                items,
                next_cursor: last.filter(|_| has_more).map(|value| value.to_string()),
                has_more,
            })
        }
        SessionOrder::Activity(cursor) => {
            // The Go cursor uses truncated integer milliseconds. SQLite's
            // fractional timestamp conversion can round to the next second.
            let mut statement = db.prepare(
                "WITH activity_sessions AS (
                   SELECT id, document,
                     CAST(strftime('%s', substr(last_activity_at,1,19) || 'Z') AS INTEGER) * 1000
                      + CASE WHEN substr(last_activity_at,20,1)='.'
                        THEN CAST(substr(rtrim(substr(last_activity_at,21),'Z') || '000',1,3) AS INTEGER)
                        ELSE 0 END AS activity_ms
                   FROM sessions
                 ) SELECT activity_ms,id,CAST(document AS TEXT) FROM activity_sessions
                 WHERE (?1 IS NULL OR activity_ms<?1 OR (activity_ms=?1 AND id<?2))
                 ORDER BY activity_ms DESC,id DESC LIMIT ?3"
            ).map_err(io::Error::other)?;
            let (ms, id) = cursor
                .as_ref()
                .map_or((None, ""), |cursor| (Some(cursor.ms), cursor.id.as_str()));
            let mut rows = statement
                .query(params![ms, id, limit + 1])
                .map_err(io::Error::other)?;
            let mut items = Vec::new();
            let mut last = None;
            while let Some(row) = rows.next().map_err(io::Error::other)? {
                if items.len() as i64 == limit {
                    let next_cursor = last
                        .map(|(ms, id)| ActivityCursor::encode(ms, id))
                        .transpose()?;
                    return Ok(FactPage {
                        items,
                        next_cursor,
                        has_more: true,
                    });
                }
                last = Some((
                    row.get(0).map_err(io::Error::other)?,
                    row.get(1).map_err(io::Error::other)?,
                ));
                items.push(decode(row.get(2).map_err(io::Error::other)?)?);
            }
            Ok(FactPage {
                items,
                next_cursor: None,
                has_more: false,
            })
        }
    }
}

pub(super) fn request(db: &Connection, id: &str) -> io::Result<Option<AcceptedRequest>> {
    let record = db
        .query_row(
            "SELECT CAST(r.document AS TEXT),CAST(t.document AS TEXT),r.canonical_input
        FROM runs r JOIN tasks t ON t.id=r.task_id WHERE r.request_id=?",
            [id],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                ))
            },
        )
        .optional()
        .map_err(io::Error::other)?;
    record
        .map(|(run, task, canonical)| {
            Ok(AcceptedRequest {
                run: decode(run)?,
                task: decode(task)?,
                canonical,
            })
        })
        .transpose()
}

pub(super) fn list_runs(db: &Connection, query: &RunQuery) -> io::Result<FactPage> {
    let limit = page_size(query.limit, 50)?;
    let cursor = number_cursor(&query.cursor)?;
    let mut stmt = db
        .prepare(
            "SELECT rowid, CAST(document AS TEXT) FROM runs
         WHERE (?1='' OR state=?1) AND (?2='' OR request_id=?2) AND (?3='' OR session_id=?3)
           AND (?4='' OR task_id=?4) AND (?5='' OR workflow_id=?5) AND (?6=0 OR rowid<?6)
         ORDER BY rowid DESC LIMIT ?7",
        )
        .map_err(io::Error::other)?;
    let rows = stmt
        .query(params![
            query.status,
            query.request_id,
            query.session_id,
            query.task_id,
            query.workflow_id,
            cursor,
            limit + 1
        ])
        .map_err(io::Error::other)?;
    let (items, last, has_more) = page(rows, limit)?;
    Ok(FactPage {
        items,
        next_cursor: last.filter(|_| has_more).map(|value| value.to_string()),
        has_more,
    })
}

pub(super) fn run_with_task(db: &Connection, id: &str) -> io::Result<Option<Box<RawValue>>> {
    let document: Option<(String, String, String)> = db
        .query_row(
            "SELECT r.session_id,CAST(r.document AS TEXT),CAST(t.document AS TEXT)
             FROM runs r JOIN tasks t ON t.id=r.task_id WHERE r.id=?",
            [id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .optional()
        .map_err(io::Error::other)?;
    document
        .map(|(session, run, task)| {
            project_run(db, &session, id, &decode(run)?, Some(decode(task)?))
        })
        .transpose()
}

pub(super) fn project_run(
    db: &Connection,
    session: &str,
    id: &str,
    raw: &RawValue,
    task: Option<Box<RawValue>>,
) -> io::Result<Box<RawValue>> {
    let continuation = super::chat::continuation::project(db, session, id, raw)?;
    let mut fields: BTreeMap<String, Box<RawValue>> =
        serde_json::from_str(raw.get()).map_err(io::Error::other)?;
    fields.remove("task");
    fields.remove("continuation");
    if let Some(task) = task {
        fields.insert("task".into(), task);
    }
    if let Some(continuation) = continuation {
        fields.insert("continuation".into(), continuation);
    }
    to_raw_value(&fields).map_err(io::Error::other)
}

pub(super) fn queued_count(db: &Connection) -> io::Result<usize> {
    let count: i64 = db
        .query_row(
            "SELECT COUNT(*) FROM runs WHERE state='queued'",
            [],
            |row| row.get(0),
        )
        .map_err(io::Error::other)?;
    usize::try_from(count).map_err(io::Error::other)
}

pub(super) fn run(db: &Connection, id: &str) -> io::Result<Option<Box<RawValue>>> {
    let raw = db
        .query_row(
            "SELECT CAST(document AS TEXT) FROM runs WHERE id=?",
            [id],
            |row| row.get::<_, String>(0),
        )
        .optional()
        .map_err(io::Error::other)?;
    raw.map(decode).transpose()
}

pub(super) fn events(db: &Connection, id: &str, after: &str, limit: i64) -> io::Result<FactPage> {
    let limit = page_size(limit, 100)?;
    let after = number_cursor(after)?;
    let record = run(db, id)?.ok_or_else(run_missing)?;
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct RunCursor {
        #[serde(default)]
        last_seq: String,
    }
    let run: RunCursor = serde_json::from_str(record.get()).map_err(io::Error::other)?;
    if after > number_cursor(&run.last_seq)? {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "事件游标超过当前运行进度",
        ));
    }
    let mut query = db
        .prepare(
            "SELECT seq,CAST(document AS TEXT) FROM run_events WHERE run_id=? AND seq>? ORDER BY seq LIMIT ?",
        )
        .map_err(io::Error::other)?;
    let rows = query
        .query(params![id, after, limit + 1])
        .map_err(io::Error::other)?;
    let (items, last, has_more) = page(rows, limit)?;
    Ok(FactPage {
        items,
        next_cursor: Some(last.unwrap_or(after).to_string()),
        has_more,
    })
}

pub(super) fn calls(db: &Connection, id: &str, from: &str, limit: i64) -> io::Result<FactPage> {
    let limit = page_size(limit, 50)?;
    let from = number_cursor(from)?;
    run(db, id)?.ok_or_else(run_missing)?;
    let mut query = db.prepare(
        "SELECT step_index,CAST(document AS TEXT) FROM calls WHERE run_id=? AND step_index>=? ORDER BY step_index LIMIT ?"
    ).map_err(io::Error::other)?;
    let rows = query
        .query(params![id, from, limit + 1])
        .map_err(io::Error::other)?;
    indexed_page(rows, limit)
}

pub(super) fn model_requests(
    db: &Connection,
    id: &str,
    from: &str,
    limit: i64,
) -> io::Result<FactPage> {
    run(db, id)?.ok_or_else(run_missing)?;
    let limit = page_size(limit, 50)?;
    let from = number_cursor(from)?;
    let mut query = db
        .prepare(
            "SELECT request_index,CAST(document AS TEXT) FROM model_requests
         WHERE run_id=? AND request_index>=? ORDER BY request_index LIMIT ?",
        )
        .map_err(io::Error::other)?;
    let rows = query
        .query(params![id, from, limit + 1])
        .map_err(io::Error::other)?;
    let mut result = indexed_page(rows, limit)?;
    for item in &mut result.items {
        let fact: ModelRequest = serde_json::from_str(item.get()).map_err(io::Error::other)?;
        *item = serde_json::value::to_raw_value(&fact).map_err(io::Error::other)?;
    }
    Ok(result)
}

fn indexed_page(rows: Rows<'_>, limit: i64) -> io::Result<FactPage> {
    let (items, last, has_more) = page(rows, limit)?;
    let next_cursor = if has_more {
        Some(
            last.and_then(|seq| seq.checked_add(1))
                .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "分页游标超出范围"))?
                .to_string(),
        )
    } else {
        None
    };
    Ok(FactPage {
        items,
        next_cursor,
        has_more,
    })
}

pub(super) fn operations(db: &Connection, id: &str) -> io::Result<Vec<Box<RawValue>>> {
    documents(
        db,
        "SELECT document FROM operations WHERE run_id=? ORDER BY rowid",
        id,
    )
}

pub(super) fn context_items(db: &Connection, id: &str) -> io::Result<Vec<Box<RawValue>>> {
    documents(
        db,
        "SELECT document FROM context_items WHERE run_id=? ORDER BY rowid",
        id,
    )
}

pub(super) fn execution_barriers(
    db: &Connection,
    workflow_id: &str,
) -> io::Result<Vec<Box<RawValue>>> {
    documents(
        db,
        "SELECT document FROM execution_barriers
        WHERE (?1='' OR run_id IN (SELECT id FROM runs WHERE workflow_id=?1))
        ORDER BY rowid DESC LIMIT 200",
        workflow_id,
    )
}

pub(super) fn documents<T: serde::de::DeserializeOwned>(
    db: &Connection,
    sql: &str,
    key: &str,
) -> io::Result<Vec<T>> {
    let mut stmt = db.prepare(sql).map_err(io::Error::other)?;
    let mut rows = stmt.query([key]).map_err(io::Error::other)?;
    let mut results = Vec::new();
    while let Some(row) = rows.next().map_err(io::Error::other)? {
        let document: String = row.get(0).map_err(io::Error::other)?;
        results.push(serde_json::from_str(&document)?);
    }
    Ok(results)
}

fn page(mut rows: Rows<'_>, limit: i64) -> io::Result<(Vec<Box<RawValue>>, Option<i64>, bool)> {
    let mut documents = Vec::new();
    let mut last = None;
    while let Some(row) = rows.next().map_err(io::Error::other)? {
        if documents.len() as i64 == limit {
            return Ok((documents, last, true));
        }
        last = Some(row.get(0).map_err(io::Error::other)?);
        documents.push(decode(row.get(1).map_err(io::Error::other)?)?);
    }
    Ok((documents, last, false))
}

fn decode(raw: String) -> io::Result<Box<RawValue>> {
    RawValue::from_string(raw).map_err(io::Error::other)
}

fn run_missing() -> io::Error {
    io::Error::new(io::ErrorKind::NotFound, "Agent 运行不存在")
}
