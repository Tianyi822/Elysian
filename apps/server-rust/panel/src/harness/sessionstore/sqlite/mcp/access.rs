use super::{read_request, revoked, verify_probe};
use crate::harness::{sessionstore::ProbeUpdate, state::batch::reject};
use rusqlite::{Connection, OptionalExtension, params};
use serde_json::{
    Value, json,
    value::{RawValue, to_raw_value},
};
use std::io;

pub(in crate::harness::sessionstore::sqlite) fn find(
    db: &Connection,
    server: &str,
    revision: i32,
    request: &str,
) -> io::Result<Option<Box<RawValue>>> {
    let id: Option<String> = db.query_row(
        "SELECT id FROM resource_leases WHERE run_id='' AND operation_id='' AND document->>'$.source'='mcp-probe'
           AND document->>'$.probe.requestId'=?1 ORDER BY sequence DESC LIMIT 1",
        [request], |row| row.get(0),
    ).optional().map_err(io::Error::other)?;
    let Some(id) = id else {
        return Ok(None);
    };
    let (_, probe) = read_request(db, &id)?;
    if probe["serverId"] != server || probe["serverRevision"] != revision {
        return Err(reject(
            409,
            "probe-request-conflict",
            "探测请求编号已用于另一服务修订",
        ));
    }
    raw(&probe).map(Some)
}

pub(in crate::harness::sessionstore::sqlite) fn create(
    db: &Connection,
    probe: Value,
) -> io::Result<Box<RawValue>> {
    let (server, revision) = server(&probe)?;
    let request = probe["requestId"].as_str().ok_or_else(invalid)?;
    if revoked(db, server, revision)? {
        return Err(reject(
            400,
            "capability-revoked",
            "该 MCP 服务修订已显式撤销",
        ));
    }
    if let Some(old) = find(db, server, revision, request)? {
        return Ok(old);
    }
    let pending: i64 = db
        .query_row(
            "SELECT COUNT(*) FROM resource_leases WHERE state='awaiting-approval'
        AND run_id='' AND operation_id='' AND document->>'$.source'='mcp-probe'",
            [],
            |row| row.get(0),
        )
        .map_err(io::Error::other)?;
    if pending >= 64 {
        return Err(reject(
            429,
            "probe-request-limit",
            "等待确认的 MCP 探测达到上限，请先处理已有申请",
        ));
    }
    let id = probe["id"].as_str().ok_or_else(invalid)?;
    let doc = json!({"id":id,"source":"mcp-probe","scopeId":id,"serverId":server,"serverRevision":revision,
        "state":"awaiting-approval","createdAt":probe["createdAt"],
        "claims":[{"kind":"global","authority":"external","key":"*","access":"write"}],"probe":probe});
    db.execute(
        "INSERT INTO resource_leases(id,state,document) VALUES(?1,'awaiting-approval',?2)",
        params![id, doc.to_string()],
    )
    .map_err(io::Error::other)?;
    raw(&probe)
}

pub(in crate::harness::sessionstore::sqlite) fn update(
    db: &Connection,
    id: &str,
    action: ProbeUpdate,
    at: &str,
) -> io::Result<(Box<RawValue>, bool)> {
    let (state, mut probe) = read_request(db, id)?;
    let (server, revision) = server(&probe)?;
    let revoked = revoked(db, server, revision)?;
    let next = match action {
        ProbeUpdate::Decision {
            request,
            version,
            digest,
            decision,
        } => {
            if probe["version"] != version || probe["digest"] != digest {
                return Err(reject(
                    409,
                    "probe-request-changed",
                    "MCP 探测申请已变化，请重新读取",
                ));
            }
            if let Some(previous) = probe["decisionRequestId"]
                .as_str()
                .filter(|value| !value.is_empty())
            {
                if previous == request && probe["decision"] == decision {
                    return raw(&probe).map(|doc| (doc, false));
                }
                return Err(reject(
                    409,
                    "probe-decision-conflict",
                    "MCP 探测申请已经决定",
                ));
            }
            if state != "awaiting-approval" || probe["state"] != "waiting" {
                return Err(reject(
                    409,
                    "probe-state-conflict",
                    "MCP 探测申请不再等待确认",
                ));
            }
            if revoked {
                return Err(reject(
                    400,
                    "capability-revoked",
                    "该 MCP 服务修订已显式撤销",
                ));
            }
            let allow = match decision.as_str() {
                "allow-once" => true,
                "deny" => false,
                _ => return Err(invalid()),
            };
            if allow {
                let busy: bool = db.query_row(
                    "SELECT EXISTS(SELECT 1 FROM resource_leases WHERE state IN ('held','unknown','waiting'))
                      OR EXISTS(SELECT 1 FROM execution_barriers WHERE state IN ('dispatched','unknown'))",
                    [], |row| row.get(0),
                ).map_err(io::Error::other)?;
                if busy {
                    return Err(reject(
                        409,
                        "resource-busy",
                        "存在冲突执行或未核实结果，暂不能启动 MCP 探测",
                    ));
                }
            }
            probe["decisionRequestId"] = json!(request);
            probe["decision"] = json!(decision);
            probe["state"] = json!(if allow { "preparing" } else { "denied" });
            return save(db, id, if allow { "held" } else { "released" }, &probe, at)
                .map(|doc| (doc, allow));
        }
        ProbeUpdate::Progress(progress) => {
            if state != "held" || !matches!(probe["state"].as_str(), Some("preparing" | "running"))
            {
                return Err(io::ErrorKind::Interrupted.into());
            }
            verify_probe(db, id, server, revision)?;
            if progress["state"] == "ready" {
                probe["state"] = json!("running");
            }
            probe["progress"] = progress;
            "held"
        }
        ProbeUpdate::Finished {
            unknown,
            cancelled,
            error,
            catalog,
        } => {
            if state != "held" {
                return Err(invalid());
            }
            if unknown {
                probe["state"] = json!("unknown");
                probe["error"] = json!("探测结果未确认，需要先核实已有执行");
                "unknown"
            } else {
                if probe["state"] == "cancelled" {
                    probe["error"] = json!("MCP 探测已取消");
                } else if revoked {
                    probe["state"] = json!("failed");
                    probe["error"] = json!("该 MCP 服务修订已显式撤销");
                } else if cancelled {
                    probe["state"] = json!("cancelled");
                    probe["error"] = json!("MCP 探测已取消");
                } else if let Some(catalog) = catalog {
                    probe["state"] = json!("completed");
                    probe["catalog"] = catalog;
                } else {
                    probe["state"] = json!("failed");
                    probe["error"] = json!(error.unwrap_or("MCP 探测或镜像准备失败"));
                }
                "released"
            }
        }
    };
    save(db, id, next, &probe, at).map(|doc| (doc, false))
}

pub(super) fn save(
    db: &Connection,
    id: &str,
    state: &str,
    probe: &Value,
    at: &str,
) -> io::Result<Box<RawValue>> {
    let end = (state == "released").then_some(at);
    db.execute(
        "UPDATE resource_leases SET state=?2,document=json_patch(json_set(document,'$.state',?2,'$.probe',json(?3)),json_object('endedAt',?4)) WHERE id=?1",
        params![id,state,probe.to_string(),end],
    ).map_err(io::Error::other)?;
    raw(probe)
}

fn server(probe: &Value) -> io::Result<(&str, i32)> {
    let id = probe["serverId"].as_str().ok_or_else(invalid)?;
    let revision = probe["serverRevision"]
        .as_i64()
        .and_then(|value| i32::try_from(value).ok())
        .ok_or_else(invalid)?;
    Ok((id, revision))
}

fn raw(value: &Value) -> io::Result<Box<RawValue>> {
    to_raw_value(value).map_err(io::Error::other)
}

fn invalid() -> io::Error {
    io::Error::other("MCP 探测申请的持久化身份无效")
}
