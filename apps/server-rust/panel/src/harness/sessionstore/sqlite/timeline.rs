use super::{
    chat::continuation,
    history::{self, documents},
    retirement_report,
};
use crate::harness::state::chat_timeline::{Blocker, Run, Snapshot};
use rusqlite::Connection;
use std::io;

pub(super) fn read(db: &Connection, id: &str) -> io::Result<Snapshot> {
    let raw = history::run(db, id)?
        .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "运行记录不存在"))?;
    let run: Run = serde_json::from_str(raw.get())?;
    let continuation = continuation::project(db, &run.session_id, id, &raw)?;
    let requests = documents(
        db,
        "SELECT document FROM model_requests WHERE run_id=? ORDER BY request_index",
        id,
    )?;
    let operations = documents(
        db,
        "SELECT json_remove(document,'$.pendingResult') FROM operations WHERE run_id=? ORDER BY rowid",
        id,
    )?;
    let calls = documents(
        db,
        "SELECT json_remove(document,'$.result','$.args','$.argumentsJson','$.modelContent') FROM calls WHERE run_id=? ORDER BY step_index",
        id,
    )?;
    let approvals = documents(
        db,
        "SELECT json_remove(document,'$.operation') FROM approvals WHERE run_id=? ORDER BY rowid",
        id,
    )?;
    let questions = documents::<Box<serde_json::value::RawValue>>(
        db,
        "SELECT document FROM user_inputs WHERE run_id=? ORDER BY rowid",
        id,
    )?
    .into_iter()
    .map(|raw| Ok((serde_json::from_str(raw.get())?, raw)))
    .collect::<io::Result<_>>()?;
    let blockers = blockers(db, id)?;
    let terminal_result = retirement_report::terminal_result(db, &run, raw.get())?;
    Ok(Snapshot {
        run,
        requests,
        operations,
        calls,
        approvals,
        questions,
        blockers,
        continuation,
        terminal_result,
    })
}

fn blockers(db: &Connection, id: &str) -> io::Result<Vec<Blocker>> {
    let sql = [continuation::WAITERS, "
    , blockers AS (
      SELECT b.run_id,b.operation_id,'' AS lease_id FROM waiters w CROSS JOIN execution_barriers b
      WHERE b.state='unknown' AND (w.global_fence OR b.operation_id=json_extract(w.doc,'$.resourceWait.operationId'))
      UNION
      SELECT l.run_id,l.operation_id,CASE WHEN l.operation_id='' THEN l.id ELSE '' END
      FROM waiters w CROSS JOIN resource_leases l WHERE l.state='unknown' AND (w.global_fence OR
    ", continuation::CLAIMS_CONFLICT, ")
    )
    SELECT b.run_id,b.operation_id,b.lease_id,COALESCE(o.document->>'$.capability.name',''),o.id IS NOT NULL
    FROM blockers b LEFT JOIN operations o ON o.id=b.operation_id AND o.run_id=b.run_id
    WHERE b.run_id<>?2 ORDER BY b.run_id,b.operation_id,b.lease_id"].concat();
    let mut stmt = db.prepare(&sql).map_err(io::Error::other)?;
    let mut rows = stmt
        .query(rusqlite::params!["", id])
        .map_err(io::Error::other)?;
    let mut results = Vec::new();
    while let Some(row) = rows.next().map_err(io::Error::other)? {
        let lease_id: String = row.get(2).map_err(io::Error::other)?;
        let operation_exists: bool = row.get(4).map_err(io::Error::other)?;
        let (tool, message) = if !lease_id.is_empty() {
            (
                "资源核实".into(),
                "独立资源操作的结果尚未确认，请在对应设置中核实资源租约；本次操作未执行",
            )
        } else if !operation_exists {
            (
                String::new(),
                "阻塞来源的操作记录不可用，资源保护保留，请检查原任务",
            )
        } else {
            (
                row.get(3).map_err(io::Error::other)?,
                "此前操作结果尚未确认，当前没有可用的自动核实通道；请在原任务核实实际状态",
            )
        };
        results.push(Blocker {
            run_id: row.get(0).map_err(io::Error::other)?,
            operation_id: row.get(1).map_err(io::Error::other)?,
            lease_id,
            tool,
            message,
            verifiable: false,
        });
    }
    Ok(results)
}
