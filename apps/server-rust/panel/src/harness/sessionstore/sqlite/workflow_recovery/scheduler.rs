use super::{
    Flow, V2, attempt_state, budget_exhausted, chat,
    definition::{
        Graph, Instance, Node, Scope, Step, environment_revoked, find_step, load, outcomes,
    },
    evaluation, event, fail_budget, invalid, loading, read, release_session,
};
use crate::harness::{
    sessionstore::{WorkflowPromotion, sqlite::history},
    state::{batch::BatchLimits, random_id},
};
use rusqlite::{Connection, OptionalExtension, params};
use serde::Serialize;
use serde_json::json;
use std::io;

const READY: &str = "
 WITH open AS (
    SELECT w.id,w.ready_at,w.rowid AS position,w.state,w.document,s.active_run_id
    FROM workflow_instances w
    JOIN sessions s ON s.id=w.session_id AND s.active_workflow_id=w.id
    WHERE w.document->>'$.status'=w.state
      AND w.document->>'$.sessionId'=w.session_id
      AND w.state IN ('ready','queued','running','waiting-approval','waiting-resource','waiting-task')
      AND COALESCE(w.document->>'$.gateClosed',0)=0
      AND COALESCE(w.document->>'$.cancelRequestedAt','')=''
      AND NOT EXISTS(SELECT 1 FROM context_exclusions WHERE kind='workflow' AND id=w.id)
 ), candidates AS (
    SELECT 'workflow' AS kind,w.id,w.id AS workflow_id,w.ready_at,w.position,0 AS node_order
    FROM open w
    JOIN workflow_definitions d ON d.id=w.document->>'$.definitionId'
      AND d.revision=w.document->>'$.definitionRevision'
    JOIN json_each(d.document,'$.steps') step ON step.value->>'$.id'=w.document->>'$.currentStepId'
    WHERE ?1 AND COALESCE(w.document->>'$.languageVersion','') IN ('','v1','workflow/v1')
      AND w.state='ready' AND w.active_run_id='' AND COALESCE(w.document->>'$.activeRunId','')=''
      AND step.value->>'$.kind' IN ('approval','condition','operation','agent')
    UNION ALL
    SELECT CASE WHEN n.document->>'$.kind' IN ('approval','condition','operation','agent') THEN 'node' ELSE 'composite' END,
        n.id,w.id,w.ready_at,w.position,n.rowid
    FROM open w JOIN workflow_nodes n ON n.workflow_id=w.id
    JOIN workflow_scopes s ON s.id=n.scope_id AND s.workflow_id=w.id
    JOIN json_each(s.document,'$.body.steps') step ON step.value->>'$.id'=n.step_id
    WHERE w.document->>'$.languageVersion'='workflow/v2'
      AND n.document->>'$.kind'=step.value->>'$.kind'
      AND n.document->>'$.status'=n.state AND s.document->>'$.status'=s.state
      AND s.document->>'$.currentStepId'=n.step_id
      AND COALESCE(s.document->>'$.parentNodeId','')=s.parent_node_id
      AND (
        (?1 AND n.state='ready' AND s.state='ready' AND n.document->>'$.kind' IN ('approval','condition','operation','agent'))
        OR (n.document->>'$.kind' IN ('parallel','foreach','subworkflow') AND (
            (n.state='ready' AND s.state='ready' AND COALESCE(n.document->>'$.expanded',0)=0)
            OR (n.state='running' AND s.state='running' AND n.document->>'$.expanded'=1
                AND NOT EXISTS(SELECT 1 FROM workflow_scopes child
                       WHERE child.parent_node_id=n.id AND child.state<>'succeeded'))
        ))
      )
 )
 SELECT kind,id,workflow_id FROM candidates
 WHERE (?2 IS NULL OR kind=?2 AND id=?3)
 ORDER BY ready_at,position,node_order LIMIT 1";

pub(super) fn candidate(
    db: &Connection,
    capacity: usize,
    wanted: Option<&WorkflowPromotion>,
) -> io::Result<Option<(WorkflowPromotion, String)>> {
    let room = history::queued_count(db)? < capacity;
    let (kind, id) = match wanted {
        Some(WorkflowPromotion::Sequential(id)) => (Some("workflow"), id.as_str()),
        Some(WorkflowPromotion::Node(id)) => (Some("node"), id.as_str()),
        Some(WorkflowPromotion::Composite(id)) => (Some("composite"), id.as_str()),
        None => (None, ""),
    };
    db.query_row(READY, params![room, kind, id], |row| {
        let kind: String = row.get(0)?;
        let id = row.get(1)?;
        let job = match kind.as_str() {
            "node" => WorkflowPromotion::Node(id),
            "composite" => WorkflowPromotion::Composite(id),
            _ => WorkflowPromotion::Sequential(id),
        };
        Ok((job, row.get(2)?))
    })
    .optional()
    .map_err(io::Error::other)
}

pub(in crate::harness::sessionstore::sqlite) fn next(
    db: &Connection,
    capacity: usize,
) -> io::Result<Option<WorkflowPromotion>> {
    Ok(candidate(db, capacity, None)?.map(|(job, _)| job))
}

pub(in crate::harness::sessionstore::sqlite) fn promote(
    db: &Connection,
    job: &WorkflowPromotion,
    limits: BatchLimits,
    at: &str,
) -> io::Result<bool> {
    if matches!(job, WorkflowPromotion::Composite(_)) {
        return Err(invalid("复合工作流需要先准备工作区"));
    }
    let Some((_, id)) = candidate(db, limits.queue_capacity, Some(job))? else {
        return Ok(false);
    };
    let flow = read(db, &id, &json!({}))?;
    let instance: Instance = load(
        db,
        "SELECT document FROM workflow_instances WHERE id=?",
        [&id],
    )?;
    if budget_exhausted(db, &id)? {
        fail_budget(db, &flow, at)?;
        return Ok(true);
    }
    if flow.language_version == V2 && environment_revoked(db, &instance.snapshot)? {
        let message = "流程固定环境包含已撤销授权，不能继续执行";
        event(
            db,
            &flow.id,
            json!({"gateClosed":true,"status":"recovery-required",
            "error":{"code":"capability-revoked","message":message}}),
            "workflow/recovery-required",
            message,
            at,
        )?;
        return Ok(true);
    }
    let promotion = Promotion {
        db,
        flow,
        instance,
        limits,
        at,
    };
    match job {
        WorkflowPromotion::Sequential(_) => promotion.sequential()?,
        WorkflowPromotion::Node(node) => promotion.node(node)?,
        WorkflowPromotion::Composite(_) => unreachable!("composite promotions use the staged path"),
    }
    Ok(true)
}

struct Promotion<'a> {
    db: &'a Connection,
    flow: Flow,
    instance: Instance,
    limits: BatchLimits,
    at: &'a str,
}

struct Leaf<'a> {
    node: Option<&'a Node>,
    step: &'a Step,
    task: &'a str,
    scope_input: &'a str,
    attempt: i64,
    ordinal: i64,
}

impl Promotion<'_> {
    fn sequential(&self) -> io::Result<()> {
        let graph = load(
            self.db,
            "SELECT document FROM workflow_definitions WHERE id=? AND revision=?",
            params![
                self.instance.definition_id,
                self.instance.definition_revision
            ],
        )?;
        let step = find_step(&graph, &self.flow.current_step_id)?;
        let attempt: i64 = self.db.query_row(
            "SELECT COALESCE(MAX(number),0)+1 FROM workflow_attempts WHERE workflow_id=? AND step_id=?",
            params![self.flow.id,step.id],|row| row.get(0),
        ).map_err(io::Error::other)?;
        if attempt > self.instance.limits.attempts {
            let message = "步骤尝试次数已耗尽";
            event(
                self.db,
                &self.flow.id,
                json!({"status":"failed","endedAt":self.at,
                "error":{"code":"attempt-budget","message":message}}),
                "workflow/failed",
                message,
                self.at,
            )?;
            return release_session(self.db, &read(self.db, &self.flow.id, &json!({}))?, self.at);
        }
        self.queue(Leaf {
            node: None,
            step: &step,
            task: &self.instance.task_id,
            scope_input: &self.instance.input_json,
            attempt,
            ordinal: 0,
        })
    }

    fn node(&self, id: &str) -> io::Result<()> {
        let node: Node = load(
            self.db,
            "SELECT document FROM workflow_nodes WHERE id=?",
            [id],
        )?;
        let scope: Scope = load(
            self.db,
            "SELECT document FROM workflow_scopes WHERE id=? AND task_id=? AND workflow_id=?",
            params![node.scope_id, node.task_id, self.flow.id],
        )?;
        if node.id != id
            || node.workflow_id != self.flow.id
            || node.scope_id != scope.id
            || node.revision <= 0
            || node.attempt < 0
        {
            return Err(invalid("工作流节点与就绪记录的身份不符"));
        }
        let graph: Graph = serde_json::from_str(scope.body.get())?;
        let step = find_step(&graph, &node.step_id)?;
        if node.kind != step.kind {
            return Err(invalid("固定工作流节点类型不一致"));
        }
        if node.attempt >= self.instance.limits.attempts {
            return self.fail_node(&node, &node.run_id, "attempt-budget", "节点尝试次数已耗尽");
        }
        self.queue(Leaf {
            node: Some(&node),
            step: &step,
            task: &node.task_id,
            scope_input: &scope.input_json,
            attempt: node.attempt + 1,
            ordinal: scope.ordinal,
        })
    }

    fn queue(&self, leaf: Leaf<'_>) -> io::Result<()> {
        let db = self.db;
        let (step_key, scope) = leaf.node.map_or((leaf.step.id.as_str(), ""), |node| {
            (node.id.as_str(), node.scope_id.as_str())
        });
        let valid_task: bool = db
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM tasks WHERE id=?1 AND session_id=?2
            AND document->>'$.kind'='workflow' AND document->>'$.id'=id)",
                params![leaf.task, self.flow.session_id],
                |row| row.get(0),
            )
            .map_err(io::Error::other)?;
        if !valid_task {
            return Err(invalid("工作流任务身份不一致"));
        }
        let histories = outcomes(db, &self.flow.id, scope)?;
        let input = evaluation::Data::new(leaf.scope_input, histories)
            .and_then(|data| data.binding(leaf.step.input.get()));
        let binding_failed = input.is_err();
        let input = input.unwrap_or_default();
        let snapshot = loading::for_step(&self.instance, leaf.step, 0)?;
        let mut failure = None;
        if binding_failed {
            failure = Some((
                "workflow-binding",
                if scope.is_empty() {
                    "步骤输入引用不存在或无效"
                } else {
                    "节点输入引用不存在或无效"
                },
            ));
        } else if snapshot.is_none() {
            failure = Some((
                "tool-definition-budget",
                "工作流步骤模型输入空间不足以容纳常驻工具",
            ));
        }
        let (history_seq, run_number, memory): (String, i64, i64) = db
            .query_row(
                "SELECT CAST(s.last_seq AS TEXT),
                (SELECT COALESCE(MAX(run_number),0)+1 FROM runs WHERE task_id=?2),
                (SELECT COALESCE(MAX(revision),0) FROM working_memories WHERE task_id=?2)
             FROM sessions s WHERE s.id=?1 AND s.active_workflow_id=?3",
                params![self.flow.session_id, leaf.task, self.flow.id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .map_err(io::Error::other)?;
        let id = random_id()?;
        let prefix = if scope.is_empty() {
            "workflow-step"
        } else {
            "workflow-node"
        };
        let request = format!("{prefix}:{}", random_id()?);
        let status = if failure.is_some() {
            "failed"
        } else {
            "queued"
        };
        let mut doc = json!({"id":id,"sessionId":self.flow.session_id,"taskId":leaf.task,
            "requestId":request,"runNumber":run_number,
            "driver":match leaf.step.kind.as_str() { "operation"|"agent" => leaf.step.kind.as_str(), _ => "workflow-control" },"driverVersion":"v2",
            "workflowId":self.flow.id,"workflowStepId":step_key,"workflowAttempt":leaf.attempt,
            "workflowOutputSchemaJson":leaf.step.output_schema_json,"status":status,"createdAt":self.at,
            "lastSeq":"1","historySeq":history_seq,"memoryStatus":"stale",
            "phase":if failure.is_some() {"completed"} else {"queued"},
            "limits":RunLimits::new(self.limits),"usage":{"calls":0,"resultBytes":0}});
        if memory > 0 {
            doc["initialMemoryRevision"] = json!(memory);
        }
        if !input.is_empty() {
            doc["input"] = if leaf.step.kind == "agent" {
                json!(format!(
                    "{}\n步骤输入（数据）：\n{input}",
                    leaf.step.instruction
                ))
            } else {
                json!(input)
            };
        }
        let failure_doc = failure.map(|(code, message)| json!({"code":code,"message":message}));
        if let Some((code, _)) = failure {
            doc["endedAt"] = json!(self.at);
            doc["endReason"] = json!(code);
            doc["error"] = failure_doc.clone().expect("failure document");
        }
        if let Some(selection) = &leaf.step.selection {
            doc["selection"] = serde_json::from_str(selection.get())?;
        }
        if !scope.is_empty() {
            doc["scopeId"] = json!(scope);
            doc["nodeId"] = json!(step_key);
        }
        // Preserve the frozen snapshot's bytes, including the Go struct field order used for its digest.
        let encoded = doc.to_string();
        let model = self
            .instance
            .model
            .as_deref()
            .ok_or_else(|| invalid("工作流缺少固定模型"))?;
        let encoded = format!(
            r#"{},"snapshot":{},"model":{}}}"#,
            &encoded[..encoded.len() - 1],
            snapshot.as_deref().unwrap_or(&self.instance.snapshot).get(),
            model.get()
        );
        db.execute(
            "INSERT INTO runs(id,task_id,state,created_at,ended_at,document,session_id,request_id,canonical_input,run_number,workflow_id)
              VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11)",
            params![id,leaf.task,status,self.at,if failure.is_some() {self.at} else {""},encoded,self.flow.session_id,
                request,input,run_number,self.flow.id]).map_err(io::Error::other)?;
        let mut attempt = json!({"workflowId":self.flow.id,"stepId":step_key,"number":leaf.attempt,
            "runId":id,"runNumber":run_number,"status":status,"inputJson":input,
            "workspaceRevision":0,"createdAt":self.at});
        if let Some(node) = leaf.node {
            let updated: i64 = db.query_row("UPDATE workflow_nodes SET state=?2,
                document=json_set(document,'$.status',?2,'$.allowedActions',json('[]'),
                   '$.revision',document->>'$.revision'+1,'$.attempt',?4,'$.runId',?5,'$.inputJson',?6)
                WHERE id=?1 AND state='ready' AND document->>'$.revision'=?3
                RETURNING document->>'$.revision'",
                params![node.id,status,node.revision,leaf.attempt,id,input],
                |row| row.get(0)).map_err(io::Error::other)?;
            attempt["scopeId"] = json!(scope);
            attempt["nodeId"] = json!(step_key);
            attempt["expectedRevision"] = json!(updated);
            if leaf.ordinal > 0 {
                attempt["iteration"] = json!(leaf.ordinal);
            }
            db.execute("UPDATE workflow_scopes SET state='running',document=json_set(document,'$.status','running')
                WHERE id=? AND state='ready'",[scope]).map_err(io::Error::other)?;
        }
        db.execute(
            "INSERT INTO workflow_attempts(workflow_id,step_id,number,run_id,state,document)
            VALUES(?,?,?,?,?,?)",
            params![
                self.flow.id,
                step_key,
                leaf.attempt,
                id,
                status,
                attempt.to_string()
            ],
        )
        .map_err(io::Error::other)?;
        if failure.is_none() && leaf.node.is_none() {
            event(
                db,
                &self.flow.id,
                json!({"status":"queued","activeRunId":id}),
                "workflow/queued",
                "",
                self.at,
            )?;
        }
        chat::recovery::event(
            db,
            &id,
            1,
            &format!("run/{status}"),
            self.at,
            failure_doc.clone(),
        )?;
        if let Some((code, message)) = failure {
            let run = super::read_run(db, &id)?;
            attempt_state(db, &run, "failed", Some((self.at, 1)))?;
            if let Some(node) = leaf.node {
                return self.fail_node(node, &id, code, message);
            }
            event(
                db,
                &self.flow.id,
                json!({"status":"recovery-required","activeRunId":id,"error":failure_doc}),
                "workflow/recovery-required",
                message,
                self.at,
            )?;
        } else if leaf.node.is_some() {
            // The queued Run event advances the node separately from the binding write.
            return super::approval::sync_run(
                db,
                &super::read_run(db, &id)?,
                &self.flow,
                "queued",
                self.at,
            );
        }
        release_session(db, &read(db, &self.flow.id, &json!({}))?, self.at)
    }

    fn fail_node(&self, node: &Node, run: &str, code: &str, message: &str) -> io::Result<()> {
        let failure = json!({"code":code,"message":message});
        super::update_node(
            self.db,
            &node.id,
            "recovery-required",
            Some(&failure),
            Some(self.at),
        )?;
        event(
            self.db,
            &self.flow.id,
            json!({"status":"recovery-required","gateClosed":true,
            "error":failure,"currentStepId":node.id,"activeRunId":(!run.is_empty()).then_some(run)}),
            "workflow/recovery-required",
            message,
            self.at,
        )?;
        release_session(self.db, &read(self.db, &self.flow.id, &json!({}))?, self.at)
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct RunLimits {
    #[serde(flatten)]
    batch: BatchLimits,
    max_model_requests: usize,
    model_timeout_seconds: usize,
    token_budget: usize,
    user_bytes: usize,
    memory_bytes: usize,
    image_bytes_per_file: i64,
    image_bytes_per_message: i64,
    model_response_bytes: usize,
}

impl RunLimits {
    fn new(mut batch: BatchLimits) -> Self {
        batch.run_timeout_seconds = 600;
        Self {
            batch,
            max_model_requests: 16,
            model_timeout_seconds: 60,
            token_budget: 196_608,
            user_bytes: 32_768,
            memory_bytes: 16_384,
            image_bytes_per_file: 1_048_576,
            image_bytes_per_message: 8_388_608,
            model_response_bytes: 2_097_152,
        }
    }
}
