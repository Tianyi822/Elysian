use super::{
    Kind, format_bytes, iso,
    query::Query,
    record::{MAX_BYTES, Operation, Record},
};
use rusqlite::{Connection, Row, params, params_from_iter, types::Value as SqlValue};
use serde::Serialize;
use serde_json::{Value, json};
use std::path::Path;
use time::OffsetDateTime;

pub(super) struct Store {
    db: Connection,
    failed_writes: u64,
    dropped_records: u64,
    sweeps: [Sweep; 3],
}

#[derive(Default)]
struct Sweep {
    at: Option<String>,
    trimmed: bool,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct Page {
    entries: Vec<Value>,
    total: i64,
    truncated: bool,
    skipped_lines: i64,
    skipped_files: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    storage: Option<Storage>,
}

impl Page {
    pub(super) fn into_agent(self, kind: Kind) -> Value {
        let entries: Vec<_> = self
            .entries
            .into_iter()
            .map(|row| agent_entry(kind, row))
            .collect();
        json!({
            "category": kind.name(), "entries": entries, "total": self.total,
            "truncated": self.truncated, "textOmitted": true,
        })
    }
}

#[derive(Default, Serialize)]
#[serde(rename_all = "camelCase")]
struct Storage {
    total_bytes: i64,
    runtime_bytes: i64,
    operation_bytes: i64,
    runtime_row_count: i64,
    operation_row_count: i64,
    row_count: i64,
    oldest_at: Option<String>,
    last_sweep_at: Option<String>,
    trimmed_by_size: bool,
    dropped_records: u64,
    failed_writes: u64,
}

#[derive(Default)]
struct Stats {
    rows: i64,
    bytes: i64,
    oldest: Option<String>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct Cleared {
    category: &'static str,
    row_count: i64,
    total_bytes: i64,
    oldest_at: Option<String>,
    cleared_at: String,
}

impl Store {
    pub(super) fn open(path: &Path) -> rusqlite::Result<Self> {
        let connection = Connection::open(path)?;
        connection.execute_batch(include_str!("schema.sql"))?;
        Ok(Self {
            db: connection,
            failed_writes: 0,
            dropped_records: 0,
            sweeps: Default::default(),
        })
    }

    pub(super) fn write(&mut self, record: Record) {
        let bytes = record.bytes();
        if bytes > MAX_BYTES {
            self.dropped_records += 1;
        } else if let Err(error) = insert(&self.db, record, bytes, None) {
            self.failed_writes += 1;
            eprintln!("Elysian 日志写入失败：{error}");
        }
    }

    pub(super) fn import(
        &mut self,
        reader: impl std::io::BufRead,
        kind: Kind,
    ) -> Result<(), Box<dyn std::error::Error>> {
        use sha2::{Digest, Sha256};
        let transaction = self.db.transaction()?;
        for line in reader.split(b'\n') {
            let line = line?;
            if line.is_empty() {
                continue;
            }
            let Some(record) = Record::parse(kind, &line) else {
                eprintln!("Elysian 日志导入跳过坏行（{}）", kind.name());
                continue;
            };
            let bytes = record.bytes();
            if bytes > MAX_BYTES {
                return Err("日志记录超过大小上限，导入中止".into());
            }
            let source_key = format!("{:x}", Sha256::digest(&line));
            insert(&transaction, record, bytes, Some(&source_key))?;
        }
        transaction.commit()?;
        Ok(())
    }

    pub(super) fn page(&self, kind: Kind, query: Query) -> rusqlite::Result<Page> {
        let mut clauses = Vec::new();
        let mut bindings = Vec::new();
        for (column, value) in query.filters {
            clauses.push(format!("{column} = ?"));
            bindings.push(SqlValue::Text(value));
        }
        if let Some(pattern) = query.pattern {
            let searchable: &[&str] = match kind {
                Kind::Runtime => &["source", "message"],
                Kind::Operation => &["action", "summary", "IFNULL(target, '')"],
                Kind::Login => &["ip", "location", "user_agent"],
            };
            let searches = searchable
                .iter()
                .map(|col| format!("{col} LIKE ? ESCAPE '\\'"))
                .collect::<Vec<_>>();
            clauses.push(format!("({})", searches.join(" OR ")));
            bindings.extend((0..searchable.len()).map(|_| SqlValue::Text(pattern.clone())));
        }
        let total = self.count(kind, &clauses, &bindings)?;
        let remaining = if let Some((at, id)) = query.cursor {
            clauses.push("(at < ? OR (at = ? AND id < ?))".into());
            bindings.extend([
                SqlValue::Text(at.clone()),
                SqlValue::Text(at),
                SqlValue::Integer(id),
            ]);
            self.count(kind, &clauses, &bindings)?
        } else {
            total
        };
        bindings.push(SqlValue::Integer(query.limit));
        let columns = match kind {
            Kind::Runtime => "id,at,level,source,message",
            Kind::Operation => {
                "id,at,category,action,target,summary,result,method,path,http_status"
            }
            Kind::Login => "id,at,ip,location,user_agent,status",
        };
        let mut statement = self.db.prepare(&format!(
            "SELECT {columns} FROM {}{} ORDER BY at DESC, id DESC LIMIT ?",
            kind.table(),
            where_clause(&clauses),
        ))?;
        let entries = statement
            .query_map(params_from_iter(bindings), |row| read_entry(kind, row))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let storage = (kind != Kind::Login)
            .then(|| self.storage(kind))
            .transpose()?;
        Ok(Page {
            truncated: remaining > entries.len() as i64,
            entries,
            total,
            skipped_lines: 0,
            skipped_files: 0,
            storage,
        })
    }

    fn count(&self, kind: Kind, parts: &[String], bindings: &[SqlValue]) -> rusqlite::Result<i64> {
        self.db.query_row(
            &format!(
                "SELECT COUNT(*) FROM {}{}",
                kind.table(),
                where_clause(parts)
            ),
            params_from_iter(bindings),
            |row| row.get(0),
        )
    }

    fn storage(&self, kind: Kind) -> rusqlite::Result<Storage> {
        let runtime = stats(&self.db, Kind::Runtime)?;
        let operation = stats(&self.db, Kind::Operation)?;
        let oldest_at = runtime.oldest.into_iter().chain(operation.oldest).min();
        let sweep = &self.sweeps[kind as usize];
        Ok(Storage {
            total_bytes: runtime.bytes + operation.bytes,
            runtime_bytes: runtime.bytes,
            operation_bytes: operation.bytes,
            runtime_row_count: runtime.rows,
            operation_row_count: operation.rows,
            row_count: runtime.rows + operation.rows,
            oldest_at,
            last_sweep_at: sweep.at.clone(),
            trimmed_by_size: sweep.trimmed,
            dropped_records: self.dropped_records,
            failed_writes: self.failed_writes,
        })
    }

    pub(super) fn clear(&mut self, kind: Kind, now: OffsetDateTime) -> rusqlite::Result<Cleared> {
        let transaction = self.db.transaction()?;
        let before = stats(&transaction, kind)?;
        transaction.execute(&format!("DELETE FROM {}", kind.table()), [])?;
        transaction.commit()?;
        let at = iso(now);
        let summary = format!(
            "删除 {} 条记录，释放 {}",
            before.rows,
            format_bytes(before.bytes)
        );
        self.write(Record::runtime(
            &at,
            "warning",
            "logs.clear",
            &format!("{}已清空：{summary}", kind.label()),
        ));
        self.write(Record::Operation(Operation {
            at: at.clone(),
            category: "logs".into(),
            action: format!("清空{}", kind.label()),
            target: None,
            result: "success".into(),
            http_status: None,
            method: None,
            path: None,
            summary,
        }));
        if let Err(error) = self.sweep(kind, now) {
            eprintln!("Elysian 日志巡检失败（{}）：{error}", kind.name());
            self.sweeps[kind as usize] = Sweep {
                at: Some(at.clone()),
                trimmed: false,
            };
        }
        Ok(Cleared {
            category: kind.name(),
            row_count: before.rows,
            total_bytes: before.bytes,
            oldest_at: before.oldest,
            cleared_at: at,
        })
    }

    fn sweep(&mut self, kind: Kind, now: OffsetDateTime) -> rusqlite::Result<()> {
        let (days, size) = match kind {
            Kind::Runtime => (7, 256_i64 * 1024 * 1024),
            Kind::Operation => (30, 64_i64 * 1024 * 1024),
            Kind::Login => (30, 16_i64 * 1024 * 1024),
        };
        let cutoff = iso(now - time::Duration::days(days));
        let table = kind.table();
        let transaction = self.db.transaction()?;
        transaction.execute(&format!("DELETE FROM {table} WHERE at < ?"), [cutoff])?;
        let trimmed = if stats(&transaction, kind)?.bytes > size {
            transaction.execute(
                &format!(
                    "DELETE FROM {table} WHERE id IN (
                    SELECT id FROM (SELECT id, SUM(bytes) OVER (
                        ORDER BY at DESC, id DESC ROWS UNBOUNDED PRECEDING
                    ) AS retained FROM {table}) WHERE retained > ?
                )"
                ),
                [size],
            )? > 0
        } else {
            false
        };
        transaction.commit()?;
        self.sweeps[kind as usize] = Sweep {
            at: Some(iso(now)),
            trimmed,
        };
        Ok(())
    }
}

fn where_clause(parts: &[String]) -> String {
    if parts.is_empty() {
        String::new()
    } else {
        format!(" WHERE {}", parts.join(" AND "))
    }
}

fn stats(db: &Connection, kind: Kind) -> rusqlite::Result<Stats> {
    db.query_row(
        &format!(
            "SELECT COUNT(*),COALESCE(SUM(bytes),0),MIN(at) FROM {}",
            kind.table()
        ),
        [],
        |row| {
            Ok(Stats {
                rows: row.get(0)?,
                bytes: row.get(1)?,
                oldest: row.get(2)?,
            })
        },
    )
}

fn read_entry(kind: Kind, row: &Row<'_>) -> rusqlite::Result<Value> {
    let id = row.get::<_, i64>(0)?.to_string();
    let at: String = row.get(1)?;
    let text = |column| row.get::<_, String>(column);
    let optional = |column| row.get::<_, Option<String>>(column);
    Ok(match kind {
        Kind::Runtime => json!({
            "id": id, "at": at, "level": text(2)?, "source": text(3)?, "message": text(4)?
        }),
        Kind::Operation => json!({
            "id": id, "at": at, "category": text(2)?, "action": text(3)?, "target": optional(4)?,
            "summary": text(5)?, "result": text(6)?, "method": optional(7)?, "path": optional(8)?,
            "httpStatus": row.get::<_, Option<i64>>(9)?
        }),
        Kind::Login => json!({
            "id": id, "time": at, "ip": text(2)?, "location": text(3)?, "userAgent": text(4)?, "status": text(5)?
        }),
    })
}

fn agent_entry(kind: Kind, row: Value) -> Value {
    match kind {
        Kind::Runtime => {
            let (source, event) = match row["source"].as_str() {
                Some("server.http") => ("server.http", "request-failed"),
                Some("logs.operation") => ("logs.operation", "panel-operation"),
                Some("server.lifecycle") => ("server.lifecycle", "service-lifecycle"),
                Some("logs.sweep") => ("logs.sweep", "log-retention"),
                _ => ("other", "runtime-event"),
            };
            json!({"id": row["id"], "at": row["at"], "level": row["level"], "source": source, "event": event})
        }
        Kind::Operation => {
            let action = row["action"].as_str().unwrap_or_default();
            let action = include_str!("agent-actions.txt")
                .lines()
                .find(|label| *label == action)
                .unwrap_or("操作");
            json!({"id": row["id"], "at": row["at"], "category": row["category"], "action": action,
                "result": row["result"], "httpStatus": row["httpStatus"]})
        }
        Kind::Login => {
            json!({"id": row["id"], "time": row["time"], "status": row["status"], "ip": row["ip"]})
        }
    }
}

fn insert(
    db: &Connection,
    record: Record,
    bytes: usize,
    source_key: Option<&str>,
) -> rusqlite::Result<()> {
    let bytes = bytes as i64;
    match record {
        Record::Runtime(row) => db.execute(
            "INSERT INTO runtime_logs (at,level,source,message,source_key,bytes)
             VALUES (?,?,?,?,?,?) ON CONFLICT(source_key) DO NOTHING",
            params![row.at, row.level, row.source, row.message, source_key, bytes],
        ),
        Record::Operation(row) => db.execute(
            "INSERT INTO operation_logs (at,category,action,target,summary,result,method,path,http_status,source_key,bytes)
             VALUES (?,?,?,?,?,?,?,?,?,?,?) ON CONFLICT(source_key) DO NOTHING",
            params![row.at, row.category, row.action, row.target, row.summary, row.result, row.method, row.path, row.http_status, source_key, bytes],
        ),
        Record::Login(row) => db.execute(
            "INSERT INTO login_logs (at,ip,location,user_agent,status,source_key,bytes)
             VALUES (?,?,?,?,?,?,?) ON CONFLICT(source_key) DO NOTHING",
            params![row.at, row.ip, row.location, row.user_agent, row.status, source_key, bytes],
        ),
    }?;
    Ok(())
}

#[cfg(test)]
mod agent_tests {
    use super::*;

    #[test]
    fn agent_entries_keep_the_frozen_fields_and_omit_free_text() {
        assert_eq!(
            agent_entry(
                Kind::Runtime,
                json!({"id":"r", "at":"now", "level":"warning", "source":"server.http", "message":"private"})
            ),
            json!({"id":"r", "at":"now", "level":"warning", "source":"server.http", "event":"request-failed"})
        );
        for (action, visible) in [("登录面板", "登录面板"), ("private", "操作")] {
            assert_eq!(
                agent_entry(
                    Kind::Operation,
                    json!({"id":"o", "at":"now", "category":"auth", "action":action, "result":"failure", "httpStatus":401, "target":"private", "summary":"private", "path":"/private"})
                ),
                json!({"id":"o", "at":"now", "category":"auth", "action":visible, "result":"failure", "httpStatus":401})
            );
        }
        assert_eq!(
            agent_entry(
                Kind::Login,
                json!({"id":"l", "time":"now", "status":"success", "ip":"192.0.2.1", "location":"private", "userAgent":"private"})
            ),
            json!({"id":"l", "time":"now", "status":"success", "ip":"192.0.2.1"})
        );
    }
}
