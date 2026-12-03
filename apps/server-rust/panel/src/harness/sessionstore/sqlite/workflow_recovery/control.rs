use super::{
    V2, attempt_state, bound_node_state, budget_exhausted, chat, end_run, evaluation, fail_budget,
    invalid, loading, progress, read, read_run, retirement,
};
use crate::harness::{dispatch::snapshot_digest, sessionstore::sqlite::approvals};
use rusqlite::{Connection, OptionalExtension, params};
use serde::Deserialize;
use serde_json::{json, value::RawValue};
use std::{io, time::Instant};

use super::definition::{
    Graph, Instance, Scope, Step, environment_revoked, find_step, load, outcomes, output_valid,
};

mod gate;

const QUEUED: &str = "
    SELECT r.id FROM runs r
    JOIN workflow_instances w ON w.id=r.workflow_id AND w.session_id=r.session_id
    JOIN sessions s ON s.id=r.session_id AND s.active_workflow_id=w.id
    JOIN tasks t ON t.id=r.task_id AND t.session_id=r.session_id
    WHERE r.state='queued' AND r.document->>'$.status'=r.state
      AND r.document->>'$.driver'='workflow-control'
      AND w.document->>'$.status'=w.state
      AND w.state IN ('ready','queued','running','waiting-approval','waiting-resource','waiting-task')
      AND COALESCE(w.document->>'$.gateClosed',0)=0
      AND COALESCE(w.document->>'$.cancelRequestedAt','')=''
      AND COALESCE(r.document->>'$.cancelRequestedAt','')=''
      AND (COALESCE(w.document->>'$.usage.reservedMilliseconds',0)=0
        OR COALESCE(w.document->>'$.usage.activeMilliseconds',0)>=w.document->>'$.limits.activeMilliseconds'
        OR COALESCE(w.document->>'$.usage.activeMilliseconds',0)
             + w.document->>'$.usage.reservedMilliseconds'<w.document->>'$.limits.activeMilliseconds')
      AND NOT EXISTS(SELECT 1 FROM context_exclusions x WHERE
        (x.kind='run' AND x.id=r.id) OR (x.kind='workflow' AND x.id=w.id))
      AND NOT EXISTS(SELECT 1 FROM operations WHERE run_id=r.id)
      AND NOT EXISTS(SELECT 1 FROM resource_leases WHERE run_id=r.id AND state IN ('held','unknown'))
      AND NOT EXISTS(SELECT 1 FROM execution_barriers WHERE run_id=r.id AND state IN ('dispatched','unknown'))";

pub(in crate::harness::sessionstore::sqlite) fn next(
    db: &Connection,
) -> io::Result<Option<String>> {
    db.query_row(&format!("{QUEUED} ORDER BY r.rowid LIMIT 1"), [], |row| {
        row.get(0)
    })
    .optional()
    .map_err(io::Error::other)
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Run {
    input: String,
    snapshot: Box<RawValue>,
    #[serde(default)]
    workflow_attempt: i64,
    #[serde(default)]
    node_id: String,
    #[serde(default)]
    scope_id: String,
    #[serde(default)]
    limits: LoadingLimits,
}

#[derive(Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct LoadingLimits {
    output_tokens: i64,
}

pub(in crate::harness::sessionstore::sqlite) fn step(
    db: &Connection,
    id: &str,
    at: &str,
) -> io::Result<bool> {
    if db
        .query_row(&format!("{QUEUED} AND r.id=?"), [id], |row| {
            row.get::<_, String>(0)
        })
        .optional()
        .map_err(io::Error::other)?
        .is_none()
    {
        return Ok(false);
    }
    let run = read_run(db, id)?;
    let flow = read(db, &run.workflow_id, &json!({}))?;
    let v2 = flow.language_version == V2;
    if flow.session_id != run.session_id
        || (!v2 && (flow.active_run_id != run.id || flow.current_step_id != run.workflow_step_id))
    {
        return Err(invalid("运行与固定工作流的身份不符"));
    }
    let source: Run = load(db, "SELECT document FROM runs WHERE id=?", [id])?;
    let instance: Instance = load(
        db,
        "SELECT document FROM workflow_instances WHERE id=?",
        [&flow.id],
    )?;
    let (graph, scope_id, parent_id, graph_input, step_id) = if v2 {
        if bound_node_state(db, &run)? != "queued" || source.node_id != run.workflow_step_id {
            return Err(invalid("工作流节点未处于排队状态"));
        }
        let (scope, step_id) = db.query_row(
            "SELECT s.document,n.step_id FROM workflow_nodes n JOIN workflow_scopes s ON s.id=n.scope_id
              WHERE n.id=?1 AND n.workflow_id=?2 AND n.scope_id=?3 AND s.workflow_id=?2
                AND s.task_id=?4 AND s.state='running' AND s.document->>'$.currentStepId'=n.step_id
                AND COALESCE(s.document->>'$.parentNodeId','')=s.parent_node_id",
            params![source.node_id,flow.id,source.scope_id,run.task_id],
            |row| Ok((row.get::<_,String>(0)?,row.get::<_,String>(1)?)))
            .map_err(io::Error::other)?;
        let scope: Scope = serde_json::from_str(&scope)?;
        if scope.id != source.scope_id {
            return Err(invalid("固定工作流作用域身份不符"));
        }
        (
            serde_json::from_str(scope.body.get())?,
            scope.id,
            scope.parent_node_id,
            scope.input_json,
            step_id,
        )
    } else {
        let graph = load(
            db,
            "SELECT document FROM workflow_definitions WHERE id=? AND revision=?",
            params![instance.definition_id, instance.definition_revision],
        )?;
        (
            graph,
            String::new(),
            String::new(),
            instance.input_json.clone(),
            run.workflow_step_id.clone(),
        )
    };
    let persisted: bool = db
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM workflow_attempts
          WHERE run_id=? AND workflow_id=? AND step_id=? AND number=? AND state='queued'
            AND document->>'$.inputJson'=? AND document->>'$.status'=state)",
            params![
                id,
                flow.id,
                run.workflow_step_id,
                source.workflow_attempt,
                source.input
            ],
            |row| row.get(0),
        )
        .map_err(io::Error::other)?;
    if !persisted {
        return Err(invalid("排队运行与固定工作流尝试不符"));
    }
    if budget_exhausted(db, &flow.id)? {
        fail_budget(db, &flow, at)?;
        return Ok(true);
    }
    if environment_revoked(db, &instance.snapshot)? {
        fail_control(
            db,
            &run,
            &flow,
            at,
            "capability-revoked",
            "流程固定环境已撤销或无法核验",
        )?;
        return Ok(true);
    }
    let step = find_step(&graph, &step_id)?;
    let expected = loading::for_step(&instance, &step, source.limits.output_tokens)?;
    if expected.is_none_or(|expected| {
        gate::snapshot_digest(&expected)
            .is_none_or(|digest| gate::snapshot_digest(&source.snapshot).as_ref() != Some(&digest))
            || snapshot_digest(&expected).ok() != snapshot_digest(&source.snapshot).ok()
    }) {
        return Err(invalid("运行与固定工作流环境摘要不符"));
    }
    let started = Instant::now();
    let mut control = Control {
        run,
        flow,
        source,
        instance,
        graph,
        scope_id,
        parent_id,
        graph_input,
        step,
    };
    control.execute(db, at)?;
    let millis = i64::try_from(started.elapsed().as_millis()).map_err(io::Error::other)?;
    if millis > 0 {
        charge_time(db, &control.run, millis)?;
        let flow = read(db, &control.flow.id, &json!({}))?;
        if !super::terminal(&flow.status) && budget_exhausted(db, &flow.id)? {
            fail_budget(db, &flow, at)?;
        }
    }
    Ok(true)
}

struct Control {
    run: retirement::InterruptedRun,
    flow: super::Flow,
    source: Run,
    instance: Instance,
    graph: Graph,
    scope_id: String,
    parent_id: String,
    graph_input: String,
    step: Step,
}

impl Control {
    fn execute(&mut self, db: &Connection, at: &str) -> io::Result<()> {
        let Self {
            run,
            flow,
            source,
            instance,
            graph,
            scope_id,
            parent_id,
            graph_input,
            step,
        } = self;
        let id = run.id.clone();
        let scope_id = scope_id.as_str();
        let started = retirement::next_sequence(&run.last_seq)?;
        db.execute(
            "UPDATE runs SET state='running',document=json_set(document,'$.status','running',
        '$.startedAt',COALESCE(NULLIF(document->>'$.startedAt',''),?3),'$.lastSeq',?2) WHERE id=?1",
            params![id, started.to_string(), at],
        )
        .map_err(io::Error::other)?;
        chat::recovery::event(db, &id, started, "run/started", at, None)?;
        super::approval::sync_run(db, run, flow, "running", at)?;

        *run = read_run(db, &id)?;
        *flow = read(db, &flow.id, &json!({}))?;

        let (output, branch, approved) = match step.kind.as_str() {
            "condition" => {
                let Some(condition) = step.condition.as_ref() else {
                    return Err(invalid("固定工作流缺少条件"));
                };
                let matched = evaluation::Data::new(graph_input, outcomes(db, &flow.id, scope_id)?)
                    .and_then(|data| data.condition(condition.get()));
                let Ok(matched) = matched else {
                    fail_control(
                        db,
                        run,
                        flow,
                        at,
                        "workflow-binding",
                        "步骤条件引用不存在或无效",
                    )?;
                    return Ok(());
                };
                let (output, branch) = if matched {
                    (r#"{"matched":true}"#, step.then.as_str())
                } else {
                    (r#"{"matched":false}"#, step.otherwise.as_str())
                };
                (output, branch, Vec::new())
            }
            "approval" => {
                let Some(digest) = gate::digest_for(instance, &flow.id, step, &source.input) else {
                    return Err(invalid("无法核验固定工作流审批内容"));
                };
                match gate::decision(db, run, source, step, &digest, at)? {
                    gate::Decision::Approved(ids) => {
                        (r#"{"approved":true}"#, step.next.as_str(), ids)
                    }
                    gate::Decision::New => {
                        let pending: i64 = db
                            .query_row(
                                "SELECT COUNT(*) FROM approvals WHERE state='pending'",
                                [],
                                |row| row.get(0),
                            )
                            .map_err(io::Error::other)?;
                        if pending >= 32 {
                            fail_control(
                                db,
                                run,
                                flow,
                                at,
                                "approvals-full",
                                "待审批运行已达上限",
                            )?;
                            return Ok(());
                        }
                        let seq = retirement::next_sequence(&run.last_seq)?;
                        gate::request(db, run, source, step, &digest, at, seq)?;
                        super::approval::sync_run(db, run, flow, "waiting-approval", at)?;
                        return Ok(());
                    }
                    gate::Decision::Invalid => {
                        fail_control(
                            db,
                            run,
                            flow,
                            at,
                            "approval-invalid",
                            "流程确认尚未批准、已经失效或内容发生变化",
                        )?;
                        return Ok(());
                    }
                }
            }
            _ => return Err(invalid("排队的工作流控制步骤类型无效")),
        };
        if !output_valid(&step.output_schema_json, output) {
            fail_control(
                db,
                run,
                flow,
                at,
                "workflow-schema-mismatch",
                "步骤输出不符合固定契约",
            )?;
            return Ok(());
        }
        for approval in approved {
            approvals::consume(db, &approval)?;
        }
        let end = retirement::next_sequence(&run.last_seq)?;
        db.execute("UPDATE runs SET state='succeeded',ended_at=?2,document=json_set(json_remove(document,'$.wait'),
      '$.status','succeeded','$.endedAt',?2,'$.endReason','completed','$.lastSeq',?3,
      '$.workflowOutputJson',?4) WHERE id=?1",
      params![id,at,end.to_string(),output]).map_err(io::Error::other)?;
        if step.kind == "condition" {
            db.execute(
                "UPDATE runs SET document=json_set(document,'$.workflowNext',?) WHERE id=?",
                params![branch, id],
            )
            .map_err(io::Error::other)?;
        }
        chat::recovery::event(db, &id, end, "run/succeeded", at, None)?;
        progress::record_output(db, run, flow, progress::Output::Inline(output), at, end)?;
        let scope = progress::ScopeGraph {
            id: scope_id,
            parent: parent_id,
            input: graph_input,
            graph,
        };
        progress::advance_leaf(db, flow, run, scope, step, branch, at)
    }
}
fn charge_time(db: &Connection, run: &retirement::InterruptedRun, millis: i64) -> io::Result<()> {
    let changed = db
        .execute(
            "UPDATE workflow_instances SET document=json_set(document,
          '$.usage.activeMilliseconds',COALESCE(document->>'$.usage.activeMilliseconds',0)+?2,
          '$.revision',document->>'$.revision'+1,'$.allowedActions',json('[]'))
        WHERE id=?1 AND typeof(COALESCE(document->>'$.usage.activeMilliseconds',0)+?2)='integer'",
            params![run.workflow_id, millis],
        )
        .map_err(io::Error::other)?;
    if changed != 1 {
        return Err(invalid("工作流活动时间无法结算"));
    }
    let changed = db
        .execute(
            "UPDATE runs SET document=json_set(document,'$.activeMilliseconds',
         COALESCE(document->>'$.activeMilliseconds',0)+?2)
         WHERE id=?1 AND typeof(COALESCE(document->>'$.activeMilliseconds',0)+?2)='integer'",
            params![run.id, millis],
        )
        .map_err(io::Error::other)?;
    if changed != 1 {
        return Err(invalid("控制步骤活动时间无法结算"));
    }
    Ok(())
}

fn fail_control(
    db: &Connection,
    run: &retirement::InterruptedRun,
    flow: &super::Flow,
    at: &str,
    code: &str,
    message: &str,
) -> io::Result<()> {
    let failure = json!({"code":code,"message":message});
    let seq = end_run(db, &run.id, at, "failed", code, &failure, &run.last_seq)?;
    attempt_state(db, run, "failed", Some((at, seq)))?;
    progress::freeze_leaf(db, run, flow, &failure, code, at)
}
