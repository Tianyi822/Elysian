use crate::harness::state::batch::reject;
use rusqlite::{Connection, OptionalExtension, params};
use serde_json::{Value, json, value::RawValue};
use std::io;

pub(super) mod access;
pub(super) fn begin_probe(
    db: &Connection,
    lease: &str,
    server: &str,
    revision: i32,
    at: &str,
) -> io::Result<()> {
    if revoked(db, server, revision)? {
        return Err(reject(
            400,
            "capability-revoked",
            "该 MCP 服务修订已显式撤销",
        ));
    }
    let busy: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM resource_leases WHERE state IN ('held','unknown','waiting'))
           OR EXISTS(SELECT 1 FROM execution_barriers WHERE state IN ('dispatched','unknown'))",
        [], |row| row.get(0),
    ).map_err(io::Error::other)?;
    if busy {
        return Err(reject(
            409,
            "resource-busy",
            "存在冲突执行或未核实的执行结果，暂不能启动 MCP 探测",
        ));
    }
    let doc = json!({
        "id":lease, "scopeId":lease, "source":"mcp-probe", "serverId":server, "serverRevision":revision,
        "state":"held", "createdAt":at,
        "claims":[{"kind":"global","authority":"external","key":"*","access":"write"}],
    });
    db.execute(
        "INSERT INTO resource_leases(id,state,document) VALUES(?1,'held',?2)",
        params![lease, doc.to_string()],
    )
    .map_err(io::Error::other)?;
    Ok(())
}

pub(super) fn finish_probe(
    db: &Connection,
    lease: &str,
    server: &str,
    revision: i32,
    unknown: bool,
    at: &str,
) -> io::Result<bool> {
    let (state, end) = if unknown {
        ("unknown", None)
    } else {
        ("released", Some(at))
    };
    let changed = db.execute(
        "UPDATE resource_leases SET state=?2,document=json_patch(document,json_object('state',?2,'endedAt',?3))
         WHERE id=?1 AND run_id='' AND operation_id='' AND state='held'
           AND json_extract(document,'$.source')='mcp-probe'
           AND json_extract(document,'$.serverId')=?4 AND json_extract(document,'$.serverRevision')=?5",
        params![lease,state,end,server,revision],
    ).map_err(io::Error::other)?;
    if changed != 1 {
        return Err(io::Error::other("无法确认 MCP 探测租约身份"));
    }
    Ok(!revoked(db, server, revision)?)
}

fn revoked(db: &Connection, server: &str, revision: i32) -> io::Result<bool> {
    super::revocations::contains(db, "mcp", server, revision.into())
}

pub(super) fn verify_probe(
    db: &Connection,
    lease: &str,
    server: &str,
    revision: i32,
) -> io::Result<()> {
    let (held, revoked): (bool, bool) = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM resource_leases WHERE id=?1 AND state='held'
          AND run_id='' AND operation_id='' AND document->>'$.source'='mcp-probe'
          AND document->>'$.scopeId'=?1 AND document->>'$.serverId'=?2
          AND document->>'$.serverRevision'=?3),
          EXISTS(SELECT 1 FROM capability_revocations WHERE kind='mcp' AND id=?2 AND revision IN (0,?3))",
        params![lease, server, revision],
        |row| Ok((row.get(0)?, row.get(1)?)),
    ).map_err(io::Error::other)?;
    if revoked {
        return Err(reject(
            400,
            "capability-revoked",
            "该 MCP 服务修订已显式撤销",
        ));
    }
    if !held {
        return Err(reject(
            400,
            "probe-lease-changed",
            "MCP 探测授权与持久化租约不符",
        ));
    }
    Ok(())
}

pub(super) fn leases(db: &Connection) -> io::Result<Vec<Box<RawValue>>> {
    let mut statement = db.prepare(
        "SELECT CAST(document AS TEXT) FROM resource_leases
         ORDER BY CASE WHEN state IN ('waiting','held','unknown') THEN 0 ELSE 1 END,sequence DESC LIMIT 200",
    ).map_err(io::Error::other)?;
    let rows = statement
        .query_map([], |row| row.get(0))
        .map_err(io::Error::other)?;
    rows.map(|row| RawValue::from_string(row.map_err(io::Error::other)?).map_err(io::Error::other))
        .collect()
}

fn read_request(db: &Connection, id: &str) -> io::Result<(String, Value)> {
    let record: Option<(String, String)> = db
        .query_row(
            "SELECT state, CAST(document->'$.probe' AS TEXT) FROM resource_leases
         WHERE id=?1 AND run_id='' AND operation_id='' AND document->>'$.source'='mcp-probe'
           AND json_type(document,'$.probe')='object'",
            [id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()
        .map_err(io::Error::other)?;
    let (state, raw) =
        record.ok_or_else(|| reject(404, "probe-request-not-found", "MCP 探测申请不存在"))?;
    let mut probe: Value = serde_json::from_str(&raw).map_err(io::Error::other)?;
    if probe["id"] != id {
        return Err(io::Error::other("MCP 探测申请与租约身份不一致"));
    }
    if state == "unknown" {
        probe["state"] = json!("unknown");
        probe["error"] = json!("探测结果未确认，需要先核实已有执行");
    }
    Ok((state, probe))
}

pub(super) fn request(db: &Connection, id: &str) -> io::Result<Box<RawValue>> {
    let (_, probe) = read_request(db, id)?;
    serde_json::value::to_raw_value(&probe).map_err(io::Error::other)
}

pub(super) fn cancel_request(
    db: &Connection,
    id: &str,
    request_id: &str,
    at: &str,
) -> io::Result<Box<RawValue>> {
    let (state, probe) = read_request(db, id)?;
    let previous = probe["cancelRequestId"].as_str().unwrap_or_default();
    if !previous.is_empty() {
        return if previous == request_id {
            serde_json::value::to_raw_value(&probe).map_err(io::Error::other)
        } else {
            Err(reject(
                409,
                "probe-cancel-conflict",
                "探测已经由另一请求取消",
            ))
        };
    }
    let waiting = state == "awaiting-approval" && probe["state"] == "waiting";
    let active = state == "held" && matches!(probe["state"].as_str(), Some("preparing" | "running"));
    if !waiting && !active {
        return Err(reject(
            409,
            "probe-state-conflict",
            "MCP 探测已结束或结果未知",
        ));
    }
    let mut probe = probe;
    probe["state"] = json!("cancelled");
    probe["cancelRequestId"] = json!(request_id);
    access::save(db, id, if waiting { "released" } else { "held" }, &probe, at)
}

pub(super) fn reconcile_probe(
    db: &Connection,
    lease: &str,
    evidence: &str,
    decision: &str,
    at: &str,
) -> io::Result<Box<RawValue>> {
    let record: Option<(bool, String, String)> = db.query_row(
        "SELECT COALESCE(run_id='' AND operation_id='' AND document->>'$.source'='mcp-probe',0),
             state,CAST(document AS TEXT) FROM resource_leases WHERE id=?1",
        [lease], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
    ).optional().map_err(io::Error::other)?;
    let (probe, state, raw) = record.ok_or_else(|| reject(404, "not-found", "资源租约不存在"))?;
    if !probe {
        return Err(reject(
            409,
            "lease-reconciliation-denied",
            "操作租约须通过对应执行屏障核实",
        ));
    }
    if state == "released" {
        let stored: Value = serde_json::from_str(&raw).map_err(io::Error::other)?;
        if stored["evidence"] == evidence && stored["decision"] == decision {
            return RawValue::from_string(raw).map_err(io::Error::other);
        }
    }
    if state != "unknown" {
        return Err(reject(
            409,
            "lease-state-conflict",
            "只能核实停止结果未知的探测租约",
        ));
    }
    let updated = db.query_row(
        "UPDATE resource_leases SET state='released',document=json_set(document,'$.state','released',
         '$.endedAt',?2,'$.evidence',?3,'$.decision',?4) WHERE id=?1 RETURNING CAST(document AS TEXT)",
        params![lease, at, evidence, decision], |row| row.get(0),
    ).map_err(io::Error::other)?;
    RawValue::from_string(updated).map_err(io::Error::other)
}
