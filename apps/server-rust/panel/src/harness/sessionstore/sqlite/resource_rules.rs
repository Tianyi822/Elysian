use crate::harness::{
    resource_rules::{self, Input, Rule},
    state::{batch::reject, random_id, valid_request_id},
};
use rusqlite::{Connection, OptionalExtension, params};
use serde_json::value::RawValue;
use std::io;

pub(super) fn list(db: &Connection) -> io::Result<Vec<Box<RawValue>>> {
    let mut query = db
        .prepare(
            "SELECT r.document FROM resource_rules r JOIN
            (SELECT id, MAX(revision) revision FROM resource_rules GROUP BY id) latest
          ON r.id=latest.id AND r.revision=latest.revision ORDER BY r.id",
        )
        .map_err(io::Error::other)?;
    let rows = query
        .query_map([], |row| row.get::<_, String>(0))
        .map_err(io::Error::other)?;
    rows.map(|row| Ok(RawValue::from_string(row.map_err(io::Error::other)?)?))
        .collect()
}

pub(super) fn read(db: &Connection, id: &str, revision: i64) -> io::Result<Box<RawValue>> {
    let raw = db
        .query_row(
            "SELECT document FROM resource_rules WHERE id=?1 AND (?2=0 OR revision=?2)
         ORDER BY revision DESC LIMIT 1",
            params![id, revision],
            |row| row.get::<_, String>(0),
        )
        .optional()
        .map_err(io::Error::other)?
        .ok_or_else(resource_rules::missing)?;
    Ok(RawValue::from_string(raw)?)
}

pub(super) fn put(
    db: &Connection,
    id: Option<&str>,
    expected: i64,
    input: &Input,
    at: &str,
) -> io::Result<Box<RawValue>> {
    input.validate()?;
    let id = match id {
        None if expected == 0 => random_id()?,
        Some(id) if expected > 0 && valid_request_id(id) => id.to_owned(),
        _ => {
            return Err(reject(
                400,
                "invalid-resource-rule",
                "更新资源规则必须指定编号及当前修订",
            ));
        }
    };
    let latest: i64 = db
        .query_row(
            "SELECT COALESCE(MAX(revision), 0) FROM resource_rules WHERE id=?",
            [&id],
            |row| row.get(0),
        )
        .map_err(io::Error::other)?;
    if latest != expected {
        return Err(reject(409, "revision-conflict", "资源规则修订已变化"));
    }
    let revision = latest
        .checked_add(1)
        .ok_or_else(|| io::Error::other("资源规则修订范围溢出"))?;
    let rule = Rule::new(input.clone(), id.clone(), revision, at.to_owned())?.document()?;
    db.execute(
        "INSERT INTO resource_rules (id, revision, document) VALUES (?1, ?2, ?3)",
        params![id, revision, rule.get()],
    )
    .map_err(io::Error::other)?;
    Ok(rule)
}
