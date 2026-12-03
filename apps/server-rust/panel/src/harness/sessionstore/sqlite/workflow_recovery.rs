use super::{
    chat, invalid, retirement,
    retirement_workflow::{Flow, bound_node_state, event, read, release_session, terminal},
};
use rusqlite::{Connection, params};
use serde_json::{Value, json};
use std::io;

pub(super) mod approval;
pub(super) mod composite;
pub(super) mod control;
mod definition;
mod evaluation;
mod loading;
pub(super) mod operation;
mod progress;
pub(super) mod scheduler;
pub(super) mod task_receipt;

#[cfg(test)]
mod tests;

const MAINTENANCE: &str = "maintenance-recovery";
const BUDGET: &str = "workflow-budget";
const BUDGET_MESSAGE: &str = "工作流累计活动时间已耗尽，无法继续或恢复";
const V2: &str = "workflow/v2";

pub(super) fn expire_approval(
    db: &Connection,
    approval: &str,
    run_id: &str,
    workflow: &str,
    at: &str,
) -> io::Result<()> {
    let run = read_run(db, run_id)?;
    if run.workflow_id != workflow {
        return Err(invalid("审批的工作流归属不符"));
    }
    let changed = db
        .execute(
            "UPDATE approvals SET state='expired',
                document=json_set(document,'$.status','expired','$.decidedAt',?3)
            WHERE id=?1 AND run_id=?2 AND state IN ('pending','approved')
              AND document->>'$.id'=id AND document->>'$.runId'=run_id
              AND document->>'$.status'=state
              AND COALESCE(NULLIF(document->>'$.workflowId',''),?4)=?4",
            params![approval, run_id, at, workflow],
        )
        .map_err(io::Error::other)?;
    if changed != 1 {
        return Err(invalid("审批与持久工作流运行身份不符"));
    }
    let state: String = db
        .query_row(
            "SELECT state FROM runs WHERE id=? AND document->>'$.status'=state",
            [run_id],
            |row| row.get(0),
        )
        .map_err(io::Error::other)?;
    let flow = read(db, workflow, &json!({}))?;
    if terminal(&state) || terminal(&flow.status) {
        return Ok(());
    }
    if flow.session_id != run.session_id {
        return Err(invalid("工作流会话归属不符"));
    }

    let status = "recovery-required";
    let code = "approval-expired";
    let message = "审批已过期，运行已结束";
    let failure = json!({"code":code,"message":message});
    let seq = retirement::next_sequence(&run.last_seq)?;
    db.execute(
        "UPDATE resource_leases SET state='released',
            document=json_set(document,'$.state','released','$.endedAt',?2)
        WHERE run_id=?1 AND state='waiting'",
        params![run_id, at],
    )
    .map_err(io::Error::other)?;
    event(
        db,
        workflow,
        json!({"status":status,"error":failure}),
        "workflow/recovery-required",
        message,
        at,
    )?;
    db.execute(
        "INSERT INTO run_events(run_id,seq,document) VALUES(?1,?2,
        json_object('runId',?1,'seq',CAST(?2 AS TEXT),'type','approval/expired','at',?3,
            'data',json_object('approvalId',?4)))",
        params![run_id, seq, at, approval],
    )
    .map_err(io::Error::other)?;
    db.execute(
        "UPDATE runs SET state=?2,ended_at=?3,document=json_set(document,'$.status',?2,
            '$.endedAt',?3,'$.endReason',?4,'$.memoryStatus','stale','$.error',json(?5),'$.lastSeq',?6)
        WHERE id=?1",
        params![run_id, status, at, code, failure.to_string(), seq.to_string()],
    )
    .map_err(io::Error::other)?;

    if flow.language_version == V2 {
        let node = bound_node_state(db, &run)?;
        if !terminal(&node) && node != status {
            expire_attempt(db, &run)?;
            update_node(db, &run.workflow_step_id, status, None, None)?;
            refresh(db, &read(db, workflow, &json!({}))?, at)?;
        }
    } else if flow.active_run_id == run.id {
        expire_attempt(db, &run)?;
    }
    Ok(())
}

fn expire_attempt(db: &Connection, run: &retirement::InterruptedRun) -> io::Result<()> {
    attempt_state(db, run, "recovery-required", None)
}

fn attempt_state(
    db: &Connection,
    run: &retirement::InterruptedRun,
    status: &str,
    finished: Option<(&str, i64)>,
) -> io::Result<()> {
    let (ended, seq) = finished.map_or((None, None), |(at, seq)| (Some(at), Some(seq.to_string())));
    let changed = db
        .execute(
            "UPDATE workflow_attempts SET state=?3,document=json_set(
                CASE WHEN ?4 IS NULL THEN document ELSE json_set(document,'$.endedAt',?4,'$.eventSeq',?5) END,
                '$.status',?3)
            WHERE run_id=?1 AND workflow_id=?2 AND state<>'succeeded'",
            params![run.id, run.workflow_id, status, ended, seq],
        )
        .map_err(io::Error::other)?;
    if changed != 1 {
        return Err(invalid("历史工作流运行缺少未完成的尝试记录"));
    }
    Ok(())
}

pub(super) fn release_call_reservation(
    db: &Connection,
    workflow: &str,
    operation: &crate::harness::reconciliation::Operation,
) -> io::Result<()> {
    let run = read_run(db, &operation.run_id)?;
    if run.workflow_id != workflow {
        return Err(invalid("待核实操作与历史工作流身份不符"));
    }
    if operation.call_id.is_empty() {
        return Ok(());
    }
    // An atomic call/finished event proves the reservation was already settled.
    let (settled, reserved): (bool, Option<i64>) = db
        .query_row(
            "SELECT EXISTS (SELECT 1 FROM run_events e WHERE e.run_id=r.id
                AND e.document->>'$.type'='call/finished' AND e.document->>'$.callId'=c.id),
                r.document->>'$.limits.resultBytes'
            FROM runs r JOIN calls c ON c.run_id=r.id AND c.id=?2
            WHERE r.id=?1 AND c.document->>'$.operationId'=?3",
            params![run.id, operation.call_id, operation.id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .map_err(io::Error::other)?;
    if settled {
        return Ok(());
    }
    let reserved = reserved
        .filter(|reserved| *reserved >= 0)
        .ok_or_else(|| invalid("历史工作流的结果预留无效"))?;
    settle_result_bytes(db, workflow, reserved, 0)
}

pub(super) fn settle_result_bytes(
    db: &Connection,
    workflow: &str,
    previous: i64,
    actual: i64,
) -> io::Result<()> {
    if previous < 0 || actual < 0 {
        return Err(invalid("历史工作流的结果计量无效"));
    }
    let changed = db
        .execute(
            "UPDATE workflow_instances SET document=json_set(document,
                '$.usage.resultBytes',document->>'$.usage.resultBytes'-?2+?3,
                '$.revision',document->>'$.revision'+1,'$.allowedActions',json('[]'))
            WHERE id=?1 AND document->>'$.usage.resultBytes'>=?2
              AND typeof(document->>'$.usage.resultBytes'-?2+?3)='integer'",
            params![workflow, previous, actual],
        )
        .map_err(io::Error::other)?;
    if changed != 1 {
        return Err(invalid("历史工作流的结果计量无法核对"));
    }
    Ok(())
}

pub(super) fn recover(db: &Connection, at: &str, maintenance: bool) -> io::Result<()> {
    let restarting = strings(
        db,
        "SELECT id FROM runs WHERE workflow_id<>'' AND state='running' ORDER BY rowid",
        [],
    )?;
    let code = "panel-restarted";
    let message = "面板重启中断了运行，未自动重跑";
    let failure = json!({"code":code,"message":message});
    for id in restarting {
        let run = read_run(db, &id)?;
        retirement::interrupt_calls(db, &id, at)?;
        retirement::release_waiters(db, &id, at)?;
        chat::interrupt_models(db, &id, at)?;
        let seq = end_run(db, &id, at, "interrupted", code, &failure, &run.last_seq)?;
        super::retirement_workflow::finish_interrupted(db, &run, seq, at, &failure, code, message)?;
    }
    settle_reservations(db)?;
    let flows = strings(db,
        "SELECT w.id FROM workflow_instances w WHERE w.state NOT IN ('succeeded','failed','cancelled','interrupted')
         AND NOT EXISTS (SELECT 1 FROM context_exclusions x WHERE x.kind='workflow' AND x.id=w.id) ORDER BY w.rowid", [])?;
    for id in flows {
        let flow = read(db, &id, &json!({}))?;
        if flow.cancel_requested_at.is_empty() && budget_exhausted(db, &id)? {
            fail_budget(db, &flow, at)?;
        } else if maintenance {
            freeze(db, &flow, at)?;
        } else if flow.language_version == V2 {
            refresh(db, &flow, at)?;
        }
    }
    Ok(())
}

fn strings(db: &Connection, sql: &str, bindings: impl rusqlite::Params) -> io::Result<Vec<String>> {
    let mut stmt = db.prepare(sql).map_err(io::Error::other)?;
    stmt.query_map(bindings, |r| r.get(0))
        .and_then(|rows| rows.collect())
        .map_err(io::Error::other)
}

fn read_run(db: &Connection, id: &str) -> io::Result<retirement::InterruptedRun> {
    let raw: String = db
        .query_row(
            "SELECT CAST(document AS TEXT) FROM runs WHERE id=?",
            [id],
            |r| r.get(0),
        )
        .map_err(io::Error::other)?;
    let run: retirement::InterruptedRun = serde_json::from_str(&raw)?;
    if run.id != id || run.workflow_id.is_empty() {
        return Err(invalid("历史工作流运行身份无效"));
    }
    Ok(run)
}

fn settle_reservations(db: &Connection) -> io::Result<()> {
    let mut stmt = db
        .prepare(
            "SELECT id,workflow_id,document->>'$.workflowActiveReserved' FROM runs
        WHERE workflow_id<>'' AND document->>'$.workflowActiveReserved'>0 ORDER BY rowid",
        )
        .map_err(io::Error::other)?;
    let rows = stmt
        .query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, i64>(2)?,
            ))
        })
        .and_then(|rows| rows.collect::<rusqlite::Result<Vec<_>>>())
        .map_err(io::Error::other)?;
    for (run, flow, reserved) in rows {
        let changed = db
            .execute(
                "UPDATE workflow_instances SET document=json_set(document,
            '$.usage.reservedMilliseconds',document->>'$.usage.reservedMilliseconds'-?2,
            '$.usage.activeMilliseconds',COALESCE(document->>'$.usage.activeMilliseconds',0)+?2,
            '$.revision',document->>'$.revision'+1,'$.allowedActions',json('[]'))
            WHERE id=?1 AND document->>'$.usage.reservedMilliseconds'>=?2
            AND typeof(COALESCE(document->>'$.usage.activeMilliseconds',0)+?2)='integer'",
                params![flow, reserved],
            )
            .map_err(io::Error::other)?;
        if changed != 1 {
            return Err(invalid("历史工作流的活动时间预留无法核对"));
        }
        let changed = db.execute("UPDATE runs SET document=json_set(json_remove(document,'$.workflowActiveReserved'),
            '$.activeMilliseconds',COALESCE(document->>'$.activeMilliseconds',0)+?2)
            WHERE id=?1 AND typeof(COALESCE(document->>'$.activeMilliseconds',0)+?2)='integer'", params![run,reserved])
            .map_err(io::Error::other)?;
        if changed != 1 {
            return Err(invalid("历史运行的累计活动时间无效"));
        }
    }
    Ok(())
}

fn budget_exhausted(db: &Connection, id: &str) -> io::Result<bool> {
    db.query_row(
        "SELECT COALESCE(COALESCE(document->>'$.usage.activeMilliseconds',0)
        >= document->>'$.limits.activeMilliseconds',0) FROM workflow_instances WHERE id=?",
        [id],
        |r| r.get(0),
    )
    .map_err(io::Error::other)
}

fn revoke_approvals(db: &Connection, id: &str) -> io::Result<usize> {
    db.execute("UPDATE approvals SET state='revoked',document=json_set(document,'$.status','revoked')
        WHERE state IN ('pending','approved') AND run_id IN (SELECT id FROM runs WHERE workflow_id=?)", [id])
        .map_err(io::Error::other)
}

fn freeze(db: &Connection, flow: &Flow, at: &str) -> io::Result<()> {
    let v2 = flow.language_version == V2;
    let message = if v2 {
        "面板数据经过维护恢复，工作流需逐节点核实后继续"
    } else {
        "面板数据经过维护恢复，工作流需人工核实后继续"
    };
    let failure = json!({"code":MAINTENANCE,"message":message});
    let mut patch = json!({"status":"recovery-required","error":failure});
    let changed = if v2 {
        patch["gateClosed"] = json!(true);
        let active = active_nodes(db, &flow.id)?;
        for node in &active {
            if !node.run_id.is_empty() {
                freeze_run(db, &flow.id, &node.run_id)?;
            }
            update_node(db, &node.id, "recovery-required", Some(&failure), None)?;
            patch["currentStepId"] = json!(node.id);
            patch["activeRunId"] = if node.run_id.is_empty() {
                Value::Null
            } else {
                json!(node.run_id)
            };
        }
        !active.is_empty() || !flow.gate_closed
    } else {
        db.execute(
            "UPDATE runs SET state='recovery-required',document=json_set(document,
            '$.workflowFrozenFrom',state,'$.status','recovery-required')
            WHERE workflow_id=? AND state IN ('queued','waiting-approval')",
            [&flow.id],
        )
        .map_err(io::Error::other)?
            > 0
    };
    let approvals = revoke_approvals(db, &flow.id)?;
    if changed
        || approvals > 0
        || flow.status != "recovery-required"
        || flow.error.as_ref() != Some(&failure)
    {
        event(
            db,
            &flow.id,
            patch,
            "workflow/recovery-required",
            message,
            at,
        )?;
    }
    Ok(())
}

fn freeze_run(db: &Connection, workflow: &str, run: &str) -> io::Result<()> {
    let state: String = db
        .query_row(
            "SELECT state FROM runs WHERE id=?1 AND workflow_id=?2",
            params![run, workflow],
            |r| r.get(0),
        )
        .map_err(io::Error::other)?;
    if !terminal(&state) && state != "recovery-required" {
        db.execute(
            "UPDATE runs SET state='recovery-required',document=json_set(document,
            '$.workflowFrozenFrom',state,'$.status','recovery-required') WHERE id=?",
            [run],
        )
        .map_err(io::Error::other)?;
    }
    Ok(())
}

struct Node {
    id: String,
    state: String,
    run_id: String,
}

fn active_nodes(db: &Connection, id: &str) -> io::Result<Vec<Node>> {
    let mut stmt = db.prepare("SELECT id,state,COALESCE(document->>'$.runId','') FROM workflow_nodes WHERE workflow_id=?
        AND state IN ('ready','queued','running','waiting-approval','waiting-resource','waiting-task') ORDER BY rowid")
        .map_err(io::Error::other)?;
    stmt.query_map([id], |r| {
        Ok(Node {
            id: r.get(0)?,
            state: r.get(1)?,
            run_id: r.get(2)?,
        })
    })
    .and_then(|rows| rows.collect())
    .map_err(io::Error::other)
}

fn update_node(
    db: &Connection,
    id: &str,
    state: &str,
    failure: Option<&Value>,
    ended: Option<&str>,
) -> io::Result<()> {
    let changed = db.execute("UPDATE workflow_nodes SET state=?2,document=json_set(
        json_patch(CASE WHEN ?3 IS NULL THEN document ELSE json_set(document,'$.error',json(?3)) END,
            CASE WHEN ?4 IS NULL THEN '{}' ELSE json_object('endedAt',?4) END),
        '$.status',?2,'$.allowedActions',json('[]'),'$.revision',document->>'$.revision'+1)
        WHERE id=?1 AND document->>'$.revision'>0", params![id,state,failure.map(Value::to_string),ended]).map_err(io::Error::other)?;
    if changed != 1 {
        return Err(invalid("历史工作流节点版本无效"));
    }
    Ok(())
}

fn refresh(db: &Connection, flow: &Flow, at: &str) -> io::Result<()> {
    if terminal(&flow.status) {
        return Ok(());
    }
    let mut patch = json!({});
    if !flow.cancel_requested_at.is_empty() {
        let running = db
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM runs WHERE workflow_id=? AND state='running')",
                [&flow.id],
                |row| row.get::<_, bool>(0),
            )
            .map_err(io::Error::other)?;
        if !running {
            patch = json!({"status":"cancelled","activeRunId":null,"endedAt":at});
            end_scopes(db, &flow.id, "cancelled", at)?;
        } else if flow.status != "running" {
            patch = json!({"status":"running"});
        }
    } else if !flow.gate_closed {
        let (mut status, mut run, mut step) = ("ready", "", flow.current_step_id.as_str());
        let nodes = active_nodes(db, &flow.id)?;
        for node in &nodes {
            if !node.run_id.is_empty()
                && (run.is_empty()
                    || node.state == "running"
                    || (node.state == "queued" && status != "running"))
            {
                (status, run, step) = (&node.state, &node.run_id, &node.id);
            }
        }
        if (status, run, step)
            != (
                flow.status.as_str(),
                flow.active_run_id.as_str(),
                flow.current_step_id.as_str(),
            )
        {
            patch = json!({"status":status,"activeRunId":(!run.is_empty()).then_some(run),
                "currentStepId":step,"readyAt":at});
        }
    }
    if let Some(status) = patch["status"].as_str() {
        let kind = format!("workflow/{status}");
        event(db, &flow.id, patch, &kind, "", at)?;
        release_session(db, &read(db, &flow.id, &json!({}))?, at)?;
    }
    Ok(())
}

fn end_scopes(db: &Connection, id: &str, status: &str, at: &str) -> io::Result<()> {
    db.execute("UPDATE workflow_scopes SET state=?2,document=json_set(document,'$.status',?2,'$.endedAt',?3)
        WHERE workflow_id=?1 AND state<>'succeeded'", params![id,status,at]).map_err(io::Error::other)?;
    Ok(())
}

fn fail_budget(db: &Connection, flow: &Flow, at: &str) -> io::Result<()> {
    let failure = json!({"code":BUDGET,"message":BUDGET_MESSAGE});
    if flow.language_version == V2 {
        return fail_tree(db, flow, BUDGET, BUDGET_MESSAGE, at);
    }
    let runs = strings(
        db,
        "SELECT id FROM runs WHERE workflow_id=?1 AND
        id=?2 AND state NOT IN ('succeeded','failed','cancelled','interrupted')",
        params![flow.id, flow.active_run_id],
    )?;
    for id in runs {
        let run = read_run(db, &id)?;
        let seq = end_run(db, &id, at, "failed", BUDGET, &failure, &run.last_seq)?;
        attempt_state(db, &run, "failed", Some((at, seq)))?;
    }
    revoke_approvals(db, &flow.id)?;
    event(
        db,
        &flow.id,
        json!({"status":"failed","error":failure,"endedAt":at}),
        "workflow/failed",
        BUDGET_MESSAGE,
        at,
    )?;
    release_session(db, &read(db, &flow.id, &json!({}))?, at)
}

fn fail_tree(db: &Connection, flow: &Flow, code: &str, message: &str, at: &str) -> io::Result<()> {
    let failure = json!({"code":code,"message":message});
    event(
        db,
        &flow.id,
        json!({"status":"failed","error":failure,"endedAt":at,"gateClosed":true}),
        "workflow/failed",
        message,
        at,
    )?;
    revoke_approvals(db, &flow.id)?;
    let runs = strings(db,"SELECT id FROM runs WHERE workflow_id=?1 AND state IN
        ('queued','running','waiting-approval','waiting-resource','waiting-task','recovery-required') ORDER BY rowid",
        [&flow.id])?;
    for id in runs {
        let run = read_run(db, &id)?;
        let seq = retirement::next_sequence(&run.last_seq)?;
        let cancelling = db.execute("UPDATE runs SET document=json_set(document,
            '$.cancelRequestedAt',?2,'$.error',json(?3),'$.lastSeq',?4) WHERE id=?1 AND state='running'",
            params![id,at,failure.to_string(),seq.to_string()]).map_err(io::Error::other)?;
        if cancelling != 0 {
            chat::recovery::event(
                db,
                &id,
                seq,
                "run/cancel-requested",
                at,
                Some(failure.clone()),
            )?;
            continue;
        }
        let seq = end_run(db, &id, at, "failed", code, &failure, &run.last_seq)?;
        attempt_state(db, &run, "failed", Some((at, seq)))?;
        retirement::release_waiters(db, &id, at)?;
    }
    for id in strings(db,"SELECT n.id FROM workflow_nodes n WHERE n.workflow_id=?1
        AND n.state NOT IN ('succeeded','skipped','cancelled','failed') AND NOT EXISTS
        (SELECT 1 FROM runs r WHERE r.id=n.document->>'$.runId' AND r.workflow_id=n.workflow_id AND r.state='running') ORDER BY n.rowid",
        [&flow.id])? {
        update_node(db, &id, "failed", Some(&failure), Some(at))?;
    }
    end_scopes(db, &flow.id, "failed", at)?;
    release_session(db, &read(db, &flow.id, &json!({}))?, at)
}

fn end_run(
    db: &Connection,
    id: &str,
    at: &str,
    state: &str,
    code: &str,
    failure: &Value,
    last_seq: &str,
) -> io::Result<i64> {
    let seq = retirement::next_sequence(last_seq)?;
    db.execute("UPDATE runs SET state=?2,ended_at=?3,document=json_set(document,'$.status',?2,'$.endedAt',?3,
        '$.endReason',?4,'$.memoryStatus','stale','$.error',json(?5),'$.lastSeq',?6) WHERE id=?1",
        params![id,state,at,code,failure.to_string(),seq.to_string()]).map_err(io::Error::other)?;
    let kind = format!("run/{state}");
    db.execute("INSERT INTO run_events (run_id,seq,document)
        VALUES (?1,?2,json_object('runId',?1,'seq',CAST(?2 AS TEXT),'type',?3,'at',?4,'data',json(?5)))",
        params![id,seq,kind,at,failure.to_string()]).map_err(io::Error::other)?;
    Ok(seq)
}
