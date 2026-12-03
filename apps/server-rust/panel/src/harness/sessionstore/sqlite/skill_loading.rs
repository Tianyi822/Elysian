use crate::harness::skill_loading::{Context, Loaded};
use rusqlite::Connection;
use serde::Deserialize;
use serde_json::value::RawValue;
use std::io;

pub(super) fn history(db: &Connection, run_id: &str) -> io::Result<Vec<Loaded>> {
    #[derive(Deserialize)]
    struct Receipt {
        result: Option<Box<RawValue>>,
        error: Option<Box<RawValue>>,
        #[serde(default)]
        truncated: bool,
    }
    let mut stmt = db
        .prepare(
            "SELECT CAST(ci.document AS TEXT),CAST(c.document AS TEXT)
         FROM runs current JOIN runs r ON r.task_id=current.task_id
         JOIN context_items ci ON ci.run_id=r.id AND ci.task_id=r.task_id
         JOIN calls c ON c.id=ci.document->>'$.callId' AND c.run_id=r.id
         WHERE current.id=?1 AND r.run_number<=current.run_number
           AND COALESCE(r.document->>'$.supersededByRunId','')=''
           AND r.id NOT IN (SELECT run_id FROM messages
             WHERE id=current.document->>'$.selection.replaceMessageId' AND role='user')
           AND ci.document->>'$.source'='skill-load' AND ci.document->>'$.path'='SKILL.md'
           AND c.state='succeeded'
         ORDER BY ci.rowid",
        )
        .map_err(io::Error::other)?;
    let rows = stmt
        .query_map([run_id], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })
        .map_err(io::Error::other)?;
    let mut history = Vec::new();
    for row in rows {
        let (context, receipt) = row.map_err(io::Error::other)?;
        let context: Context = serde_json::from_str(&context)?;
        let receipt: Receipt = serde_json::from_str(&receipt)?;
        if receipt.error.is_none()
            && !receipt.truncated
            && let Some(item) = receipt.result.and_then(|value| context.verified(value))
        {
            history.push(item);
        }
    }
    Ok(history)
}
