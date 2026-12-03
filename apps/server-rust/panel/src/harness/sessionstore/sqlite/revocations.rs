use crate::harness::{
    sessionstore::FactPage,
    state::{chat::encode, number_cursor},
};
use rusqlite::{Connection, params};
use serde::Serialize;
use serde_json::value::RawValue;
use std::io;

pub(super) fn record(
    db: &Connection,
    kind: &str,
    id: &str,
    revision: i64,
    reason: &str,
    at: &str,
) -> io::Result<()> {
    db.execute(
        "INSERT INTO capability_revocations(kind,id,revision,reason,created_at) VALUES(?1,?2,?3,?4,?5)
         ON CONFLICT(kind,id,revision) DO NOTHING",
        params![kind, id, revision, reason, at],
    ).map_err(io::Error::other)?;
    Ok(())
}

pub(super) fn contains(db: &Connection, kind: &str, id: &str, revision: i64) -> io::Result<bool> {
    db.query_row(
        "SELECT EXISTS(SELECT 1 FROM capability_revocations
         WHERE kind=?1 AND id=?2 AND revision IN (0,?3))",
        params![kind, id, revision],
        |row| row.get(0),
    )
    .map_err(io::Error::other)
}

pub(super) fn frozen_grant(db: &Connection, snapshot: &RawValue) -> io::Result<bool> {
    db.query_row(
        "SELECT EXISTS(SELECT 1 FROM json_each(?1,'$.environment.grants') AS grant_ref
          JOIN capability_revocations AS revoked ON revoked.kind='grant'
           AND revoked.id=grant_ref.value->>'$.id'
           AND revoked.revision IN (0,grant_ref.value->>'$.revision'))",
        [snapshot.get()],
        |row| row.get(0),
    )
    .map_err(io::Error::other)
}

pub(super) fn execution(db: &Connection, plan: Option<&RawValue>) -> io::Result<bool> {
    let Some(plan) = plan else { return Ok(false) };
    db.query_row(
        "SELECT EXISTS(SELECT 1 FROM capability_revocations WHERE
          (kind='execution-profile' AND id=?1->>'$.profile.id'
           AND revision IN (0,?1->>'$.profile.revision'))
          OR (kind='grant' AND id=?1->>'$.grant.id'
           AND revision IN (0,?1->>'$.grant.revision')))",
        [plan.get()],
        |row| row.get(0),
    )
    .map_err(io::Error::other)
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Revocation {
    cursor: String,
    kind: String,
    id: String,
    revision: i64,
    reason: String,
    created_at: String,
}

pub(super) fn page(
    db: &Connection,
    kind: &str,
    id: &str,
    after: &str,
    limit: i64,
) -> io::Result<FactPage> {
    let from = if after.is_empty() {
        0
    } else {
        number_cursor(after)?
    };
    if !(1..=200).contains(&limit) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "撤销记录分页范围无效",
        ));
    }
    let mut stmt = db
        .prepare(
            "SELECT rowid,kind,id,revision,reason,created_at FROM capability_revocations
         WHERE rowid>?1 AND (?2='' OR kind=?2) AND (?3='' OR id=?3)
         ORDER BY rowid LIMIT ?4",
        )
        .map_err(io::Error::other)?;
    let rows = stmt
        .query_map(params![from, kind, id, limit + 1], |row| {
            Ok(Revocation {
                cursor: row.get::<_, i64>(0)?.to_string(),
                kind: row.get(1)?,
                id: row.get(2)?,
                revision: row.get(3)?,
                reason: row.get(4)?,
                created_at: row.get(5)?,
            })
        })
        .map_err(io::Error::other)?;
    let mut records = rows
        .collect::<rusqlite::Result<Vec<_>>>()
        .map_err(io::Error::other)?;
    let has_more = records.len() > limit as usize;
    records.truncate(limit as usize);
    let next_cursor = records
        .last()
        .map(|row| row.cursor.clone())
        .or_else(|| (!after.is_empty()).then(|| after.into()));
    let items = records
        .into_iter()
        .map(|row| Ok(RawValue::from_string(encode(&row)?)?))
        .collect::<io::Result<_>>()?;
    Ok(FactPage {
        items,
        next_cursor,
        has_more,
    })
}
