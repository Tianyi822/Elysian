//! Upgrades an existing pre-outbox or historical outbox database under the panel lock.
//! The intermediate v11 commit lets either implementation resume before replacing JSONL.
use super::{invalid, replica, store::Database};
use elysian_go_compat::{escape_json_for_go, repair_json};
use rusqlite::{Connection, Transaction, params};
use serde_json::Value;
use std::{io, path::Path};

type RecordSpec = (&'static str, &'static str, &'static str, &'static str);
const SPECS: &[RecordSpec] = include!("migrations/record_specs.rs");
const BATCH_TRIGGER: &str =
    "CREATE TRIGGER agent_record_batch_task AFTER INSERT ON runs WHEN NEW.session_id='' BEGIN
 INSERT INTO agent_record_outbox(owner_kind,owner_id,fact_type,fact_key,action,document)
 SELECT 'batch-run',NEW.id,'tasks',id,'insert',document FROM tasks WHERE id=NEW.task_id;
 END";

pub(super) fn upgrade_to_11(db: &mut Connection, version: i64) -> io::Result<()> {
    let tx = db.transaction().map_err(io::Error::other)?;
    if version == 1 {
        tx.execute_batch(include_str!("migrations/sessions.sql"))
            .map_err(io::Error::other)?;
        migrate_run_requests(&tx)?;
    }
    install_schema(&tx, version).map_err(io::Error::other)?;
    super::store::validate_objects(&tx, 11)?;
    tx.pragma_update(None, "user_version", 11)
        .map_err(io::Error::other)?;
    tx.commit().map_err(io::Error::other)
}

fn install_schema(tx: &Transaction<'_>, version: i64) -> rusqlite::Result<()> {
    if version < 3 {
        tx.execute_batch(include_str!("migrations/capabilities.sql"))?;
    }
    if version < 4 {
        tx.execute_batch(include_str!("migrations/workflows.sql"))?;
    }
    tx.execute_batch(include_str!("migrations/legacy_domains.sql"))?;
    if version < 8 {
        tx.execute_batch(include_str!("migrations/user_inputs.sql"))?;
    }
    if version < 9 {
        tx.execute_batch(include_str!("migrations/authorizations.sql"))?;
    }
    if version < 6 {
        tx.execute_batch(include_str!("migrations/outbox.sql"))?;
        for spec in SPECS {
            let from = format!("FROM {} AS x", spec.0);
            tx.execute_batch(&(insert_sql(spec, "x", "snapshot", &from) + " ORDER BY x.rowid"))?;
            install_trigger(tx, spec, "insert")?;
            install_trigger(tx, spec, "update")?;
        }
        tx.execute_batch(BATCH_TRIGGER)?;
    } else if version < 9 {
        widen_probe_owners(tx)?;
    }
    if version < 7 {
        tx.execute_batch(include_str!("migrations/attachments.sql"))?;
    }
    if version < 10 {
        tx.execute_batch(include_str!("migrations/task_cleanup.sql"))?;
    }
    // v11 updates only the changed document. Reinstall after the inserts and batch trigger
    // in baseline order, including the historical knowledge triggers retired in v12.
    for spec in SPECS {
        tx.execute_batch(&format!(
            "DROP TRIGGER IF EXISTS agent_record_{}_update",
            spec.0
        ))?;
        install_trigger(tx, spec, "update")?;
    }
    Ok(())
}

fn widen_probe_owners(tx: &Transaction<'_>) -> rusqlite::Result<()> {
    let previous: i64 = tx.query_row(
        "SELECT COALESCE(MAX(seq),0) FROM sqlite_sequence WHERE name='agent_record_outbox'",
        [],
        |row| row.get(0),
    )?;
    for &(table, ..) in SPECS {
        tx.execute_batch(&format!(
            "DROP TRIGGER IF EXISTS agent_record_{table}_insert;
                                  DROP TRIGGER IF EXISTS agent_record_{table}_update"
        ))?;
    }
    tx.execute_batch(include_str!("migrations/probe_owners.sql"))?;
    for spec in SPECS {
        install_trigger(tx, spec, "insert")?;
        install_trigger(tx, spec, "update")?;
    }
    tx.execute_batch(BATCH_TRIGGER)?;
    if tx.execute(
        "UPDATE sqlite_sequence SET seq=MAX(seq,?) WHERE name='agent_record_outbox'",
        [previous],
    )? == 0
    {
        tx.execute(
            "INSERT INTO sqlite_sequence(name,seq) VALUES('agent_record_outbox',?)",
            [previous],
        )?;
    }
    let spec = SPECS
        .iter()
        .find(|s| s.0 == "resource_leases")
        .expect("frozen resource lease spec");
    tx.execute_batch(&insert_sql(spec, "x", "snapshot",
        "FROM (SELECT * FROM resource_leases l WHERE l.run_id='' AND l.operation_id='' AND json_extract(l.document,'$.source')='mcp-probe'
         AND NOT EXISTS(SELECT 1 FROM agent_record_outbox o WHERE o.owner_kind='mcp-probe' AND o.owner_id=l.id)) AS x"))
}

fn document(table: &str, row: &str) -> String {
    let columns: &[&str] = match table {
        "wiki_task_contexts" => &["task_id", "generation"],
        "wiki_visible_pages" => &["owner_kind", "owner_id", "page_id", "revision", "digest"],
        "wiki_artifacts" => &[
            "kind",
            "id",
            "task_id",
            "run_id",
            "generation",
            "invalidated",
        ],
        "wiki_dependencies" => &["kind", "id", "page_id", "revision", "digest"],
        _ => return format!("{row}.document"),
    };
    let columns = columns
        .iter()
        .map(|name| format!("'{name}',{row}.{name}"))
        .collect::<Vec<_>>();
    format!("json_object({})", columns.join(","))
}

fn insert_sql(
    &(table, key, session, run): &RecordSpec,
    row: &str,
    action: &str,
    from: &str,
) -> String {
    let session = session.replace("ROW", row);
    let run = run.replace("ROW", row);
    let key = key.replace("ROW", row);
    let probe = if table == "resource_leases" {
        format!(
            "{row}.run_id='' AND {row}.operation_id='' AND json_extract({row}.document,'$.source')='mcp-probe'"
        )
    } else {
        "0".into()
    };
    let document = document(table, row);
    format!("INSERT INTO agent_record_outbox(owner_kind,owner_id,fact_type,fact_key,action,document)
 SELECT CASE WHEN {probe} THEN 'mcp-probe' WHEN COALESCE({session},'')<>'' THEN 'session' ELSE 'batch-run' END,
 CASE WHEN {probe} THEN {key} ELSE CASE WHEN COALESCE({session},'')<>'' THEN {session} ELSE {run} END END,
 '{table}',{key},'{action}',{document} {from}
 WHERE (COALESCE({session},'')<>'' AND EXISTS(SELECT 1 FROM sessions WHERE id={session}))
 OR (COALESCE({session},'')='' AND EXISTS(SELECT 1 FROM runs WHERE id={run} AND session_id='')) OR ({probe})")
}

fn install_trigger(db: &Connection, spec: &RecordSpec, action: &str) -> rusqlite::Result<()> {
    let table = spec.0;
    let condition = if action == "update" {
        format!(
            " WHEN {} IS NOT {}",
            document(table, "NEW"),
            document(table, "OLD")
        )
    } else {
        String::new()
    };
    let statement = insert_sql(spec, "NEW", action, "");
    db.execute_batch(&format!("CREATE TRIGGER agent_record_{table}_{action} AFTER {} ON {table}{condition} BEGIN {statement}; END",action.to_uppercase()))
}

fn migrate_run_requests(tx: &Transaction<'_>) -> io::Result<()> {
    let mut last = None;
    // Page by rowid to avoid retaining every original Run or writing under an active cursor.
    loop {
        let mut stmt = tx
            .prepare(
                "SELECT rowid,request_id,CAST(document AS TEXT) FROM runs
                        WHERE ?1 IS NULL OR rowid>?1 ORDER BY rowid LIMIT 64",
            )
            .map_err(io::Error::other)?;
        let records = stmt
            .query_map([last], |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                ))
            })
            .and_then(|rows| rows.collect::<rusqlite::Result<Vec<_>>>())
            .map_err(io::Error::other)?;
        if records.is_empty() {
            return Ok(());
        }
        for (row, request, raw) in records {
            let mut doc: Value =
                serde_json::from_slice(&repair_json(raw.as_bytes())).map_err(io::Error::other)?;
            let fields = doc
                .as_object_mut()
                .ok_or_else(|| invalid("v1 运行文档必须是对象"))?;
            fields.insert("requestId".into(), Value::String(request));
            fields.insert("runNumber".into(), Value::from(1));
            let mut encoded = String::new();
            encode_v1_value(&doc, &mut encoded)?;
            tx.execute(
                "UPDATE runs SET document=? WHERE rowid=?",
                params![escape_json_for_go(&encoded), row],
            )
            .map_err(io::Error::other)?;
            last = Some(row);
        }
    }
}

// The v1 Go migration decoded into map[string]any, sorted keys and encoded binary64
// numbers with encoding/json's decimal/exponent thresholds. Later versions keep raw JSON.
fn encode_v1_value(value: &Value, out: &mut String) -> io::Result<()> {
    match value {
        Value::Number(number) => {
            let value = number.as_f64().ok_or_else(|| invalid("v1 运行数值无效"))?;
            if value != 0.0 && !(1e-6..1e21).contains(&value.abs()) {
                let text = format!("{value:e}");
                let (digits, exp) = text.split_once('e').expect("scientific notation");
                out.push_str(digits);
                out.push('e');
                if !exp.starts_with('-') {
                    out.push('+');
                }
                out.push_str(exp);
            } else {
                out.push_str(&value.to_string());
            }
        }
        Value::Array(items) => {
            out.push('[');
            for (index, item) in items.iter().enumerate() {
                if index > 0 {
                    out.push(',');
                }
                encode_v1_value(item, out)?;
            }
            out.push(']');
        }
        Value::Object(items) => {
            out.push('{');
            for (index, (key, item)) in items.iter().enumerate() {
                if index > 0 {
                    out.push(',');
                }
                out.push_str(&serde_json::to_string(key)?);
                out.push(':');
                encode_v1_value(item, out)?;
            }
            out.push('}');
        }
        scalar => out.push_str(&serde_json::to_string(scalar)?),
    }
    Ok(())
}

const RETIRED_FACTS: &str = "fact_type IN ('wiki_session_spaces','wiki_run_spaces','wiki_recalls',
    'wiki_task_contexts','wiki_visible_pages','wiki_artifacts','wiki_dependencies','wiki_jobs')";

pub(super) fn retire(db: &Database, root: &Path) -> io::Result<()> {
    let rebuilds =
        replica::verify_retiring_owners(db, root, RETIRED_FACTS).map_err(io::Error::other)?;
    let mut connection = db.connection()?;
    let tx = connection.transaction().map_err(io::Error::other)?;
    tx.execute_batch(include_str!("migrations/retirement.sql"))
        .map_err(io::Error::other)?;
    super::retirement::stop_active(&tx)?;
    for (kind, id, digest) in rebuilds {
        tx.execute(
            "INSERT INTO agent_record_rebuild VALUES(?,?,?)",
            params![kind, id, digest],
        )
        .map_err(io::Error::other)?;
    }
    tx.execute(
        &format!("DELETE FROM agent_record_outbox WHERE {RETIRED_FACTS}"),
        [],
    )
    .map_err(io::Error::other)?;
    tx.execute_batch(include_str!("migrations/drop_knowledge.sql"))
        .map_err(io::Error::other)?;
    super::store::validate_objects(&tx, 12)?;
    tx.pragma_update(None, "user_version", 12)
        .map_err(io::Error::other)?;
    tx.commit().map_err(io::Error::other)
}
