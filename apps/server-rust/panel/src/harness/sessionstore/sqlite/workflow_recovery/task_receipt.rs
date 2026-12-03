use super::{
    Flow, V2, approval, attempt_state, chat,
    definition::{Graph, Instance, Scope, Step, find_step, load, output_valid},
    evaluation, invalid, progress, read, read_run,
    retirement::InterruptedRun,
};
use crate::harness::{
    sessionstore::sqlite::tool_execution,
    state::{batch_execution::Failure, model_request::ModelRun, number_cursor},
};
use rusqlite::{Connection, OptionalExtension, params};
use serde_json::json;
use std::io;

pub(in crate::harness::sessionstore::sqlite) struct BoundRun {
    pub(super) flow: Flow,
    pub(super) run: InterruptedRun,
    pub(super) driver: String,
}

impl BoundRun {
    pub(in crate::harness::sessionstore::sqlite) fn load(
        db: &Connection,
        run: &ModelRun,
    ) -> io::Result<Option<Self>> {
        if !run.cancel_requested_at.is_empty() {
            return Ok(None);
        }
        Self::for_state(db, run, "waiting-task", true)
    }

    pub(super) fn for_state(
        db: &Connection,
        run: &ModelRun,
        state: &str,
        allow_closed: bool,
    ) -> io::Result<Option<Self>> {
        if run.workflow_id.is_empty()
            || run.status != state
            || run.policy_frozen
            || (!allow_closed && !run.cancel_requested_at.is_empty())
            || !run.superseded_by_run_id.is_empty()
        {
            return Ok(None);
        }
        let driver: Option<String> = db.query_row(
            "SELECT COALESCE(NULLIF(r.document->>'$.driver',''),
                              NULLIF(r.document->>'$.task.kind',''),'agent')
             FROM runs r JOIN workflow_instances w ON w.id=r.workflow_id AND w.session_id=r.session_id
             JOIN sessions s ON s.id=w.session_id AND s.active_workflow_id=w.id
             JOIN tasks t ON t.id=r.task_id AND t.session_id=r.session_id
             JOIN workflow_attempts a ON a.run_id=r.id AND a.workflow_id=w.id
             LEFT JOIN workflow_nodes n ON n.id=a.step_id AND n.workflow_id=w.id
             LEFT JOIN workflow_scopes sc ON sc.id=n.scope_id AND sc.workflow_id=w.id
             WHERE r.id=?1 AND r.workflow_id=?2 AND r.state=?3
               AND r.document->>'$.id'=r.id AND r.document->>'$.taskId'=t.id
               AND r.document->>'$.sessionId'=s.id AND r.document->>'$.workflowStepId'=a.step_id
               AND r.document->>'$.workflowAttempt'=a.number AND a.state=?3
               AND a.document->>'$.status'=a.state AND a.document->>'$.runId'=r.id
               AND a.document->>'$.workflowId'=w.id AND a.document->>'$.stepId'=a.step_id
               AND t.document->>'$.kind'='workflow'
               AND w.document->>'$.status'=w.state AND w.document->>'$.sessionId'=s.id
               AND (?4 OR COALESCE(w.document->>'$.cancelRequestedAt','')='')
               AND (?4 OR COALESCE(w.document->>'$.gateClosed',0)=0)
               AND NOT EXISTS(SELECT 1 FROM context_exclusions x WHERE
                 (x.kind='run' AND x.id=r.id) OR (x.kind='workflow' AND x.id=w.id))
               AND CASE WHEN w.document->>'$.languageVersion'='workflow/v2' THEN
                   w.state IN ('queued','running','waiting-approval','waiting-resource','waiting-task','ready','recovery-required')
                   AND n.state=?3 AND n.document->>'$.status'=n.state
                   AND n.document->>'$.runId'=r.id AND n.document->>'$.taskId'=t.id
                   AND n.document->>'$.kind'=COALESCE(NULLIF(r.document->>'$.driver',''),
                                                       NULLIF(r.document->>'$.task.kind',''),'agent')
                   AND a.document->>'$.nodeId'=n.id AND a.document->>'$.scopeId'=sc.id
                   AND r.document->>'$.nodeId'=n.id AND r.document->>'$.scopeId'=sc.id
                   AND sc.task_id=t.id AND sc.state='running' AND sc.document->>'$.currentStepId'=n.step_id
                 ELSE w.state=?3
                   AND w.document->>'$.activeRunId'=r.id AND s.active_run_id=r.id
                   AND w.document->>'$.currentStepId'=a.step_id
                 END",
            params![run.id, run.workflow_id, state, allow_closed], |row| row.get(0),
        ).optional().map_err(io::Error::other)?;
        let Some(driver) = driver.filter(|driver| matches!(driver.as_str(), "agent" | "operation"))
        else {
            return Ok(None);
        };
        // Keep the gate and frozen definition in the same transaction as the receipt.
        let flow = read(db, &run.workflow_id, &json!({}))?;
        let run = read_run(db, &run.id)?;
        Ok(Some(Self { flow, run, driver }))
    }

    pub(in crate::harness::sessionstore::sqlite) fn settle(
        &self,
        db: &Connection,
        run: &mut ModelRun,
        result: Receipt<'_>,
        at: &str,
    ) -> io::Result<bool> {
        if result.unknown {
            let fallback = Failure::new("outcome-unknown", "任务结果未确认，禁止自动重投");
            let failure = serde_json::to_value(result.failure.unwrap_or(&fallback))?;
            let seq = run.next_sequence()?;
            run.last_seq = tool_execution::append_event(
                db,
                run,
                "run/interrupted",
                at,
                result.call_id,
                result.step_index,
                failure.clone(),
            )?;
            self.finish_run(
                db,
                "interrupted",
                "outcome-unknown",
                Some(&failure),
                at,
                seq,
            )?;
            progress::freeze_leaf(db, &self.run, &self.flow, &failure, "outcome-unknown", at)?;
            return Ok(true);
        }
        if tool_execution::has_unsettled(db, &run.id)? {
            return Ok(false);
        }
        if self.driver == "operation" {
            self.finish_operation(db, run, result, at)?;
        } else {
            db.execute(
                "UPDATE runs SET state='queued',document=json_set(json_remove(document,
                 '$.error','$.wait','$.pendingResult','$.endedAt','$.endReason'),
                 '$.status','queued','$.phase','queued') WHERE id=?",
                [&run.id],
            )
            .map_err(io::Error::other)?;
            approval::sync_run(db, &self.run, &self.flow, "queued", at)?;
        }
        Ok(true)
    }

    pub(super) fn finish_operation(
        &self,
        db: &Connection,
        run: &ModelRun,
        result: Receipt<'_>,
        at: &str,
    ) -> io::Result<()> {
        let v2 = self.flow.language_version == V2;
        let (graph, scope, scope_input, step_id): (Graph, Option<Scope>, String, String) = if v2 {
            let (scope, step): (String, String) = db
                .query_row(
                    "SELECT s.document,n.step_id FROM workflow_nodes n
                 JOIN workflow_scopes s ON s.id=n.scope_id AND s.workflow_id=n.workflow_id
                 WHERE n.id=?1 AND n.workflow_id=?2 AND s.task_id=?3
                   AND n.document->>'$.runId'=?4",
                    params![self.run.workflow_step_id, self.flow.id, run.task_id, run.id],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .map_err(io::Error::other)?;
            let scope: Scope = serde_json::from_str(&scope)?;
            (
                serde_json::from_str(scope.body.get())?,
                Some(scope),
                String::new(),
                step,
            )
        } else {
            let instance: Instance = load(
                db,
                "SELECT document FROM workflow_instances WHERE id=?",
                [&self.flow.id],
            )?;
            let graph = load(
                db,
                "SELECT document FROM workflow_definitions WHERE id=? AND revision=?",
                params![instance.definition_id, instance.definition_revision],
            )?;
            (
                graph,
                None,
                instance.input_json,
                self.run.workflow_step_id.clone(),
            )
        };
        let step: Step = find_step(&graph, &step_id)?;
        let schema: String = db
            .query_row(
                "SELECT COALESCE(document->>'$.workflowOutputSchemaJson','') FROM runs WHERE id=?",
                [&run.id],
                |row| row.get(0),
            )
            .map_err(io::Error::other)?;
        if step.kind != "operation"
            || step.capability != result.tool
            || schema != step.output_schema_json
            || !result.model_request.is_empty()
        {
            return Err(invalid("异步操作与固定工作流步骤不符"));
        }
        let sequence = number_cursor(&run.last_seq)?;
        let failure = if let Some(failure) = result.failure {
            Some(("domain-task-failed", serde_json::to_value(failure)?))
        } else if result.value.len() > evaluation::MAX_JSON || !output_valid(&schema, result.value)
        {
            Some((
                "invalid-workflow-output",
                json!({"code":"invalid-workflow-output","message":"任务输出不符合步骤契约"}),
            ))
        } else {
            None
        };
        if let Some((reason, failure)) = failure {
            self.finish_run(db, "failed", reason, Some(&failure), at, sequence)?;
            let code = failure["code"].as_str().unwrap_or(reason);
            return progress::freeze_leaf(db, &self.run, &self.flow, &failure, code, at);
        }
        let output = progress::Output::Call {
            id: result.call_id,
            receipt: result.value,
        };
        self.finish_run(db, "succeeded", "completed", None, at, sequence)?;
        db.execute(
            "UPDATE runs SET document=json_set(document,'$.workflowOutputCallId',?2) WHERE id=?1",
            params![run.id, result.call_id],
        )
        .map_err(io::Error::other)?;
        progress::record_output(db, &self.run, &self.flow, output, at, sequence)?;
        let scope = match scope.as_ref() {
            Some(scope) => progress::ScopeGraph {
                id: &scope.id,
                parent: &scope.parent_node_id,
                input: &scope.input_json,
                graph: &graph,
            },
            None => progress::ScopeGraph {
                id: "",
                parent: "",
                input: &scope_input,
                graph: &graph,
            },
        };
        progress::advance_leaf(db, &self.flow, &self.run, scope, &step, &step.next, at)
    }

    fn finish_run(
        &self,
        db: &Connection,
        state: &str,
        reason: &str,
        failure: Option<&serde_json::Value>,
        at: &str,
        sequence: i64,
    ) -> io::Result<()> {
        db.execute(
            "UPDATE runs SET state=?2,ended_at=?3,document=json_patch(document,json_object(
                 'status',?2,'phase',CASE WHEN ?2='interrupted' THEN document->>'$.phase' ELSE 'queued' END,
                 'endedAt',?3,'endReason',?4,'error',json(?5),
                 'lastSeq',?6,'memoryStatus','stale','wait',NULL,'pendingResult',NULL))
             WHERE id=?1",
            params![
                self.run.id,
                state,
                at,
                reason,
                failure.map(serde_json::Value::to_string),
                sequence.to_string()
            ],
        )
        .map_err(io::Error::other)?;
        if state != "succeeded" {
            attempt_state(db, &self.run, state, Some((at, sequence)))?;
        }
        super::retirement::release_waiters(db, &self.run.id, at)?;
        chat::interrupt_models(db, &self.run.id, at)?;
        // call/finished is the terminal event for an operation driver in the Go ledger.
        Ok(())
    }
}

pub(in crate::harness::sessionstore::sqlite) struct Receipt<'a> {
    pub(in crate::harness::sessionstore::sqlite) call_id: &'a str,
    pub(in crate::harness::sessionstore::sqlite) tool: &'a str,
    pub(in crate::harness::sessionstore::sqlite) model_request: &'a str,
    pub(in crate::harness::sessionstore::sqlite) step_index: i64,
    pub(in crate::harness::sessionstore::sqlite) value: &'a str,
    pub(in crate::harness::sessionstore::sqlite) failure: Option<&'a Failure>,
    pub(in crate::harness::sessionstore::sqlite) unknown: bool,
}
