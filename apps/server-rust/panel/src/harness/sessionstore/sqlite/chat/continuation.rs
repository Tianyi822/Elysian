use super::{QueuedChat, RawValue, encode, rejection};
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::io;

pub(in crate::harness::sessionstore::sqlite) const WAITERS: &str = "
WITH waiters AS (
 SELECT document AS doc,
  (COALESCE(json_extract(document,'$.resourceWait.resource'),'')='external:*' OR
    (CASE COALESCE(json_extract(document,'$.capability.source'),'')
      WHEN 'builtin' THEN NOT COALESCE(json_extract(document,'$.capability.readOnly'),0)
      ELSE COALESCE(json_extract(document,'$.capability.source'),'') NOT IN ('skill-load','workspace','tool-discovery')
    END AND NOT (
      COALESCE(json_extract(document,'$.capability.metadata.async'),0)
      AND COALESCE(json_extract(document,'$.capability.metadata.action'),'')='cancel'
      AND COALESCE(json_extract(document,'$.capability.metadata.taskDomain'),'')<>''
      AND COALESCE(json_extract(document,'$.capability.metadata.taskIdArgument'),'')<>''
    ))) AS global_fence
 FROM operations WHERE run_id=?2 AND json_extract(document,'$.resourceWait.unknown')=1
)";

const CHECK_BARRIERS: &str = "
SELECT
 EXISTS(SELECT 1 FROM operations o JOIN runs r ON r.id=o.run_id WHERE r.session_id=?1 AND
  (o.state IN ('dispatched','waiting-task') OR (o.state='unknown' AND NOT EXISTS(
    SELECT 1 FROM execution_barriers b WHERE b.operation_id=o.id AND b.state='reconciled')))) OR
 EXISTS(SELECT 1 FROM execution_barriers b JOIN runs r ON r.id=b.run_id WHERE r.session_id=?1 AND b.state IN ('dispatched','unknown')) OR
 EXISTS(SELECT 1 FROM resource_leases l JOIN runs r ON r.id=l.run_id WHERE r.session_id=?1 AND l.state IN ('held','unknown')) OR
 EXISTS(SELECT 1 FROM calls c JOIN runs r ON r.id=c.run_id WHERE r.session_id=?1
  AND c.state IN ('running','interrupted','recovery-required') AND NOT EXISTS(
    SELECT 1 FROM execution_barriers b WHERE b.operation_id=json_extract(c.document,'$.operationId') AND b.state='reconciled')) OR
 EXISTS(SELECT 1 FROM operations o JOIN resource_leases l ON l.operation_id=json_extract(o.document,'$.resourceWait.operationId')
  WHERE o.run_id=?2 AND l.state IN ('held','unknown')) OR
 EXISTS(SELECT 1 FROM operations o JOIN execution_barriers b ON b.operation_id=json_extract(o.document,'$.resourceWait.operationId')
  WHERE o.run_id=?2 AND b.state IN ('dispatched','unknown')) OR
 EXISTS(SELECT 1 FROM waiters w CROSS JOIN execution_barriers b WHERE b.state='unknown'
  AND (w.global_fence OR b.operation_id=json_extract(w.doc,'$.resourceWait.operationId'))) OR
 EXISTS(SELECT 1 FROM waiters w CROSS JOIN resource_leases l WHERE l.state='unknown' AND (w.global_fence OR ";

pub(in crate::harness::sessionstore::sqlite) const CLAIMS_CONFLICT: &str = "
  EXISTS(SELECT 1 FROM json_each(w.doc,'$.resourceClaims') a CROSS JOIN json_each(l.document,'$.claims') b
   WHERE a.value->>'kind'='global' OR b.value->>'kind'='global' OR
    (NOT (a.value->>'access'='read' AND b.value->>'access'='read')
     AND a.value->>'kind'=b.value->>'kind' AND a.value->>'authority'=b.value->>'authority'
     AND (a.value->>'key'=b.value->>'key'
      OR ((a.value->>'subtree')=1 AND (a.value->>'key'='/' OR instr(b.value->>'key',(a.value->>'key') || '/')=1))
      OR ((b.value->>'subtree')=1 AND (b.value->>'key'='/' OR instr(a.value->>'key',(b.value->>'key') || '/')=1)))))";

pub(super) fn continuation(
    db: &Connection,
    chat: &QueuedChat<'_>,
) -> io::Result<Option<Box<RawValue>>> {
    let id = &chat.input.continue_from_run_id;
    if id.is_empty() {
        return Ok(None);
    }
    let raw: String = db
        .query_row(
            "SELECT CAST(document AS TEXT) FROM runs WHERE id=? AND session_id=? AND task_id=?",
            params![id, chat.session_id, chat.task_id],
            |row| row.get(0),
        )
        .optional()
        .map_err(io::Error::other)?
        .ok_or_else(|| {
            rejection(
                409,
                "continuation-changed",
                "原轮次不再支持继续，请刷新会话",
            )
        })?;
    let source: Source = serde_json::from_str(&raw).map_err(io::Error::other)?;
    if !source.eligible() {
        return Err(rejection(
            409,
            "continuation-changed",
            "原轮次不再支持继续，请刷新会话",
        ));
    }
    if let Some(reason) = blocked(db, chat.session_id, id)? {
        return Err(rejection(409, "continuation-blocked", reason));
    }
    let Some(mut plan) = source.plan else {
        return Ok(None);
    };
    plan.source_run_id.clone_from(id);
    plan.revision = 1;
    plan.updated_at = chat.at.into();
    for step in &mut plan.steps {
        if step.status == "in_progress" {
            step.status = "pending".into();
        }
    }
    Ok(Some(RawValue::from_string(encode(&plan)?)?))
}

pub(in crate::harness::sessionstore::sqlite) fn project(
    db: &Connection,
    session: &str,
    id: &str,
    document: &RawValue,
) -> io::Result<Option<Box<RawValue>>> {
    if session.is_empty() {
        return Ok(None);
    }
    let source: Source = serde_json::from_str(document.get()).map_err(io::Error::other)?;
    if !source.eligible() {
        return Ok(None);
    }
    #[derive(Serialize)]
    #[serde(rename_all = "camelCase")]
    struct Continuation<'a> {
        source_run_id: &'a str,
        allowed: bool,
        #[serde(skip_serializing_if = "Option::is_none")]
        blocked_reason: Option<&'static str>,
    }
    let blocked_reason = blocked(db, session, id)?;
    Ok(Some(serde_json::value::to_raw_value(&Continuation {
        source_run_id: id,
        allowed: blocked_reason.is_none(),
        blocked_reason,
    })?))
}

fn blocked(db: &Connection, session: &str, id: &str) -> io::Result<Option<&'static str>> {
    let latest: Option<String> = db.query_row(
        "SELECT id FROM runs WHERE session_id=? AND COALESCE(json_extract(document,'$.supersededByRunId'),'')=''
         ORDER BY rowid DESC LIMIT 1",
        [session], |row| row.get(0),
    ).optional().map_err(io::Error::other)?;
    if latest.as_deref() != Some(id) {
        return Ok(Some("会话已有新轮次，请刷新后继续"));
    }
    let pending: bool = db
        .query_row(
            &[WAITERS, CHECK_BARRIERS, CLAIMS_CONFLICT, "))"].concat(),
            params![session, id],
            |row| row.get(0),
        )
        .map_err(io::Error::other)?;
    if pending {
        return Ok(Some("存在结果未知或尚未释放的操作，请先核实实际状态"));
    }
    let owner = super::store::read_session(db, session)?
        .ok_or_else(|| rejection(404, "session-not-found", "Agent 会话不存在"))?;
    Ok(
        (!owner.active_run_id.is_empty() || !owner.active_workflow_id.is_empty())
            .then_some("会话仍有任务运行，请等待结束"),
    )
}

#[derive(Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct Source {
    status: String,
    workflow_id: String,
    cancel_requested_at: String,
    superseded_by_run_id: String,
    driver_version: String,
    recovery_policy: String,
    budget_stop: Option<Value>,
    end_reason: String,
    error: Option<Failure>,
    plan: Option<Plan>,
}

impl Source {
    fn eligible(&self) -> bool {
        if !self.workflow_id.is_empty()
            || !self.cancel_requested_at.is_empty()
            || !self.superseded_by_run_id.is_empty()
            || !matches!(self.status.as_str(), "failed" | "interrupted")
        {
            return false;
        }
        let reason = self
            .error
            .as_ref()
            .map_or(self.end_reason.as_str(), |error| error.code.as_str());
        self.driver_version == "v2"
            && matches!(
                self.recovery_policy.as_str(),
                "evidence-recovery/v1" | "evidence-recovery/v2"
            )
            || self.budget_stop.is_some()
            || self.status == "interrupted"
                && matches!(
                    self.end_reason.as_str(),
                    "outcome-unknown" | "resource-outcome-unknown"
                )
            || matches!(
                reason,
                "no-progress"
                    | "recovery-exhausted"
                    | "call-budget"
                    | "call-limit"
                    | "model-budget"
                    | "token-budget"
                    | "run-timeout"
                    | "result-budget"
                    | "panel-update"
            )
    }
}

#[derive(Deserialize)]
struct Failure {
    code: String,
}

#[derive(Default, Deserialize, Serialize)]
#[serde(default, rename_all = "camelCase")]
struct Plan {
    source_run_id: String,
    revision: i64,
    updated_at: String,
    steps: Vec<Step>,
}

#[derive(Deserialize, Serialize)]
struct Step {
    id: String,
    title: String,
    status: String,
}
