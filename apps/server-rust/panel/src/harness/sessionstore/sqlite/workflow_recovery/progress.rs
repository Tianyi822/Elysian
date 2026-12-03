use super::{
    Flow, V2, attempt_state, bound_node_state,
    definition::{Graph, Step, find_step, outcomes, output_valid},
    evaluation, event, invalid, read, refresh, release_session,
    retirement::InterruptedRun,
    strings, update_node,
};
use crate::harness::sessionstore::sqlite::{retirement_workflow, workspace};
use rusqlite::{Connection, params};
use serde_json::{Value, json};
use std::io;

pub(super) enum Output<'a> {
    Inline(&'a str),
    Call { id: &'a str, receipt: &'a str },
    Request { id: &'a str, output: &'a str },
}

pub(super) fn record_output(
    db: &Connection,
    run: &InterruptedRun,
    flow: &Flow,
    output: Output<'_>,
    at: &str,
    sequence: i64,
) -> io::Result<()> {
    let (inline, call, request, raw) = match output {
        Output::Inline(raw) => (Some(raw), None, None, raw),
        Output::Call { id, receipt } => (None, Some(id), None, receipt),
        Output::Request { id, output } => (None, None, Some(id), output),
    };
    attempt_state(db, run, "succeeded", Some((at, sequence)))?;
    let (version, _) = workspace::current(db, &run.task_id, false)?;
    db.execute(
        "UPDATE workflow_attempts SET document=json_patch(document,json_object(
             'outputJson',?2,'outputCallId',?3,'completionSource','execution','workspaceRevision',?4,
             'outputRequestId',?5))
         WHERE run_id=?1",
        params![run.id, inline, call, version.map_or(0, |v| v.revision), request],
    ).map_err(io::Error::other)?;
    if flow.language_version == V2 {
        bound_node_state(db, run)?;
        update_node(db, &run.workflow_step_id, "succeeded", None, Some(at))?;
        db.execute(
            "UPDATE workflow_nodes SET document=json_set(document,'$.outputJson',?) WHERE id=?",
            params![raw, run.workflow_step_id],
        )
        .map_err(io::Error::other)?;
    }
    Ok(())
}

pub(super) fn advance_leaf(
    db: &Connection,
    flow: &Flow,
    run: &InterruptedRun,
    scope: ScopeGraph<'_>,
    step: &Step,
    next: &str,
    at: &str,
) -> io::Result<()> {
    let patch = if flow.language_version == V2 {
        match advance(db, &flow.id, scope, step, next, at)? {
            Progress::Advanced => return refresh(db, flow, at),
            Progress::InvalidOutput => {
                let failure =
                    json!({"code":"workflow-output","message":"作用域最终输出不符合固定契约"});
                return freeze_leaf(db, run, flow, &failure, "workflow-output", at);
            }
            Progress::Finished(output) => completed(output, at),
        }
    } else if let Some(finish) = &step.finish {
        let outputs = outcomes(db, &flow.id, "")?;
        let result = evaluation::Data::new(scope.input, outputs)
            .and_then(|data| data.binding(finish.get()))
            .ok()
            .filter(|result| output_valid(&scope.graph.output_schema_json, result));
        let Some(output) = result else {
            let failure = json!({"code":"workflow-output","message":"流程最终输出不符合固定契约"});
            return freeze_leaf(db, run, flow, &failure, "workflow-output", at);
        };
        completed(output, at)
    } else {
        if next.is_empty() {
            return Err(invalid("工作流后继步骤缺失"));
        }
        find_step(scope.graph, next)?;
        json!({"status":"ready","activeRunId":null,"currentStepId":next,"readyAt":at,"error":null})
    };
    let kind = format!(
        "workflow/{}",
        patch["status"].as_str().expect("workflow status")
    );
    event(db, &flow.id, patch, &kind, "", at)?;
    release_session(db, &read(db, &flow.id, &json!({}))?, at)
}

fn completed(output: String, at: &str) -> Value {
    json!({"outputJson":output,"status":"succeeded","endedAt":at,"activeRunId":null,"error":null})
}

pub(super) fn freeze_leaf(
    db: &Connection,
    run: &InterruptedRun,
    flow: &Flow,
    failure: &Value,
    code: &str,
    at: &str,
) -> io::Result<()> {
    let message = failure["message"]
        .as_str()
        .unwrap_or("步骤未完成，需要人工恢复");
    if flow.language_version == V2 {
        retirement_workflow::finish_node(db, run, flow, at, failure, code, message)?;
    } else {
        event(
            db,
            &flow.id,
            json!({"status":"recovery-required","error":failure}),
            "workflow/recovery-required",
            message,
            at,
        )?;
    }
    release_session(db, &read(db, &flow.id, &json!({}))?, at)
}

pub(super) struct ScopeGraph<'a> {
    pub(super) id: &'a str,
    pub(super) parent: &'a str,
    pub(super) input: &'a str,
    pub(super) graph: &'a Graph,
}

pub(super) enum Progress {
    Advanced,
    Finished(String),
    InvalidOutput,
}

pub(super) fn advance(
    db: &Connection,
    workflow: &str,
    scope: ScopeGraph<'_>,
    step: &Step,
    next: &str,
    at: &str,
) -> io::Result<Progress> {
    if let Some(finish) = &step.finish {
        let outputs = outcomes(db, workflow, scope.id)?;
        let output = evaluation::Data::new(scope.input, outputs)
            .and_then(|data| data.binding(finish.get()))
            .ok()
            .filter(|out| output_valid(&scope.graph.output_schema_json, out));
        let Some(output) = output else {
            return Ok(Progress::InvalidOutput);
        };
        db.execute(
            "UPDATE workflow_scopes SET state='succeeded',document=json_set(document,
                '$.status','succeeded','$.outputJson',?2,'$.endedAt',?3) WHERE id=?1",
            params![scope.id, output, at],
        )
        .map_err(io::Error::other)?;
        for id in strings(
            db,
            "SELECT id FROM workflow_nodes WHERE scope_id=? AND state='pending' ORDER BY rowid",
            [scope.id],
        )? {
            update_node(db, &id, "skipped", None, Some(at))?;
        }
        return Ok(if scope.parent.is_empty() {
            Progress::Finished(output)
        } else {
            Progress::Advanced
        });
    }

    if next.is_empty() {
        return Err(invalid("工作流后继步骤缺失"));
    }
    find_step(scope.graph, next)?;
    let successor: String = db
        .query_row(
            "SELECT id FROM workflow_nodes WHERE scope_id=? AND step_id=? AND state='pending'",
            params![scope.id, next],
            |row| row.get(0),
        )
        .map_err(io::Error::other)?;
    update_node(db, &successor, "ready", None, None)?;
    db.execute(
        "UPDATE workflow_scopes SET state='ready',document=json_set(document,
            '$.status','ready','$.currentStepId',?2) WHERE id=?1",
        params![scope.id, next],
    )
    .map_err(io::Error::other)?;
    Ok(Progress::Advanced)
}
