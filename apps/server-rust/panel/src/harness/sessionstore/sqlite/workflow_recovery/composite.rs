use super::{
    Flow, budget_exhausted,
    definition::{Graph, Instance, Node, Scope, Step, environment_revoked, find_step, outcomes},
    evaluation, event, fail_budget, invalid, progress, refresh, release_session, scheduler,
    update_node,
};
use crate::harness::{
    sessionstore::{WorkflowPromotion, sqlite::workspace},
    state::random_id,
    workspace::{Store, Version, valid_task},
};
use elysian_go_compat::escape_json_for_go;
use rusqlite::{Connection, OptionalExtension, params};
use serde::Deserialize;
use serde_json::{Value, json};
use std::io;
use tokio_util::sync::CancellationToken;

mod bindings;
use bindings::{Child, Failure, children, joined_output, validate_json};

pub(in crate::harness::sessionstore::sqlite) struct Plan {
    facts: [String; 3],
    flow: Flow,
    node: Node,
    scope: Scope,
    graph: Graph,
    step: Step,
    action: Action,
}

#[derive(PartialEq, Eq)]
enum Action {
    Budget,
    Revoked,
    Fail(Failure),
    Expand {
        input: String,
        goal: String,
        memory: Option<(i64, String)>,
        parent: Option<Version>,
        children: Vec<Child>,
    },
    Join {
        output: String,
        parent: Option<Version>,
        copies: Vec<(i64, Version)>,
    },
}

#[derive(Default)]
pub(in crate::harness::sessionstore::sqlite) struct Prepared {
    targets: Vec<Target>,
    versions: Vec<(Version, bool)>,
    failure: Option<Failure>,
}

struct Target {
    task: String,
    request: String,
    scope: String,
}

pub(in crate::harness::sessionstore::sqlite) fn plan(
    db: &Connection,
    id: &str,
) -> io::Result<Option<Plan>> {
    let candidate = WorkflowPromotion::Composite(id.to_owned());
    let Some((_, workflow)) = scheduler::candidate(db, 0, Some(&candidate))? else {
        return Ok(None);
    };
    let flow_doc: String = db
        .query_row(
            "SELECT document FROM workflow_instances WHERE id=?",
            [&workflow],
            |r| r.get(0),
        )
        .map_err(io::Error::other)?;
    let flow: Flow = serde_json::from_str(&flow_doc)?;
    let instance: Instance = serde_json::from_str(&flow_doc)?;
    let node_doc: String = db
        .query_row(
            "SELECT document FROM workflow_nodes WHERE id=?",
            [id],
            |r| r.get(0),
        )
        .map_err(io::Error::other)?;
    let node: Node = serde_json::from_str(&node_doc)?;
    let scope_doc: String = db
        .query_row(
            "SELECT document FROM workflow_scopes
        WHERE id=? AND task_id=? AND workflow_id=?",
            params![node.scope_id, node.task_id, workflow],
            |r| r.get(0),
        )
        .map_err(io::Error::other)?;
    let scope: Scope = serde_json::from_str(&scope_doc)?;
    let graph: Graph = serde_json::from_str(scope.body.get())?;
    let step = find_step(&graph, &node.step_id)?;
    if flow.id != workflow
        || node.id != id
        || node.workflow_id != workflow
        || node.scope_id != scope.id
        || node.kind != step.kind
        || !node.run_id.is_empty()
        || node.revision <= 0
        || node.attempt < 0
        || scope.depth < 0
        || node.stable_key.is_empty()
        || !valid_task(id)
    {
        return Err(invalid("复合工作流节点身份与固定记录不一致"));
    }
    let action = if budget_exhausted(db, &workflow)? {
        Action::Budget
    } else if environment_revoked(db, &instance.snapshot)? {
        Action::Revoked
    } else if node.expanded {
        plan_join(db, &instance, &node, &step)?
    } else {
        plan_expansion(db, &flow, &instance, &node, &scope, &step)?
    };
    Ok(Some(Plan {
        facts: [flow_doc, node_doc, scope_doc],
        flow,
        node,
        scope,
        graph,
        step,
        action,
    }))
}

fn plan_expansion(
    db: &Connection,
    flow: &Flow,
    instance: &Instance,
    node: &Node,
    scope: &Scope,
    step: &Step,
) -> io::Result<Action> {
    if node.attempt >= instance.limits.attempts {
        return Ok(Action::Fail(
            Failure::new("attempt-budget", "复合节点尝试次数已耗尽").without_attempt(),
        ));
    }
    let output = outcomes(db, &flow.id, &scope.id)?;
    let Ok(input) = evaluation::Data::new(&scope.input_json, output)
        .and_then(|data| data.binding(step.input.get()))
    else {
        return Ok(Action::Fail(Failure::binding()));
    };
    let branches = match children(instance, step, &input, true) {
        Ok(branches) => branches,
        Err(failure) => return Ok(Action::Fail(failure)),
    };
    let existing: i64 = db
        .query_row(
            "SELECT COUNT(*) FROM workflow_nodes WHERE workflow_id=?",
            [&flow.id],
            |row| row.get(0),
        )
        .map_err(io::Error::other)?;
    let added = branches.iter().map(|c| c.steps.len()).sum::<usize>() as i64;
    if scope.depth >= 4 || existing > 256 - added {
        return Ok(Action::Fail(Failure::new(
            "workflow-expansion-limit",
            "工作流展开超过 4 层或 256 个节点上限",
        )));
    }
    let (parent, quarantined) = workspace::current(db, &node.task_id, false)?;
    if quarantined {
        return Ok(Action::Fail(Failure::workspace_conflict()));
    }
    let goal = db
        .query_row(
            "SELECT COALESCE(document->>'$.goal','') FROM tasks
            WHERE id=? AND session_id=? AND document->>'$.kind'='workflow'",
            params![instance.task_id, flow.session_id],
            |row| row.get(0),
        )
        .map_err(io::Error::other)?;
    let memory = db
        .query_row(
            "SELECT revision,document FROM working_memories
          WHERE task_id=? ORDER BY revision DESC LIMIT 1",
            [&node.task_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()
        .map_err(io::Error::other)?;
    Ok(Action::Expand {
        input,
        goal,
        memory,
        parent,
        children: branches,
    })
}

fn plan_join(db: &Connection, instance: &Instance, node: &Node, step: &Step) -> io::Result<Action> {
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Record {
        id: String,
        workflow_id: String,
        parent_scope_id: String,
        parent_node_id: String,
        task_id: String,
        path: String,
        ordinal: i64,
        status: String,
        output_json: String,
    }
    let specs = match children(instance, step, &node.input_json, false) {
        Ok(specs) => specs,
        Err(failure) => return Ok(Action::Fail(failure.without_attempt())),
    };
    let mut stmt = db
        .prepare(
            "SELECT id,task_id,ordinal,document FROM workflow_scopes
        WHERE parent_node_id=? ORDER BY ordinal",
        )
        .map_err(io::Error::other)?;
    let mut rows = stmt.query([&node.id]).map_err(io::Error::other)?;
    let (parent, quarantined) = workspace::current(db, &node.task_id, false)?;
    if quarantined || parent.as_ref().map_or(0, |v| v.revision) != node.join_workspace_revision {
        return Ok(Action::Fail(
            Failure::workspace_conflict().without_attempt(),
        ));
    }
    let mut copies = Vec::new();
    let mut outputs = Vec::new();
    for (index, spec) in specs.iter().enumerate() {
        let Some(row) = rows.next().map_err(io::Error::other)? else {
            return Ok(Action::Fail(Failure::incomplete()));
        };
        let (id, task, ordinal, raw): (String, String, i64, String) = (
            row.get(0).map_err(io::Error::other)?,
            row.get(1).map_err(io::Error::other)?,
            row.get(2).map_err(io::Error::other)?,
            row.get(3).map_err(io::Error::other)?,
        );
        let child: Record = serde_json::from_str(&raw)?;
        if child.id != id
            || child.task_id != task
            || child.parent_node_id != node.id
            || child.workflow_id != node.workflow_id
            || child.parent_scope_id != node.scope_id
            || child.status != "succeeded"
            || child.ordinal != ordinal
            || ordinal != index as i64
            || child.path != format!("{}/{}", node.stable_key, spec.key)
        {
            return Ok(Action::Fail(Failure::incomplete()));
        }
        let (version, quarantined) = workspace::current(db, &task, false)?;
        if quarantined {
            return Ok(Action::Fail(
                Failure::workspace_conflict().without_attempt(),
            ));
        }
        if let Some(version) = version {
            copies.push((ordinal, version));
        }
        outputs.push((spec.key.as_str(), child.output_json));
    }
    if rows.next().map_err(io::Error::other)?.is_some() {
        return Ok(Action::Fail(Failure::incomplete()));
    }
    match joined_output(&step.kind, outputs).and_then(|output| {
        validate_json(&step.output_schema_json, &output)?;
        Ok(output)
    }) {
        Ok(output) => Ok(Action::Join {
            output,
            parent,
            copies,
        }),
        Err(failure) => Ok(Action::Fail(failure.without_attempt())),
    }
}

impl Plan {
    pub(in crate::harness::sessionstore::sqlite) fn matches(&self, other: &Self) -> bool {
        self.facts == other.facts && self.action == other.action
    }

    pub(in crate::harness::sessionstore::sqlite) fn prepare(
        &self,
        files: &Store,
        cancel: &CancellationToken,
        candidate: &mut Prepared,
    ) -> io::Result<()> {
        match &self.action {
            Action::Expand {
                children, parent, ..
            } => {
                for _ in children {
                    let task = random_id()?;
                    let target = Target {
                        request: format!("workflow-scope:{}", random_id()?),
                        scope: random_id()?,
                        task,
                    };
                    if let Some(parent) = parent {
                        let version = files.clone_workflow_parent(parent, &target.task, cancel)?;
                        candidate.versions.push((version, true));
                    }
                    candidate.targets.push(target);
                }
            }
            Action::Join { parent, copies, .. } => {
                if let Some(version) = files.merge_workflow_branches(
                    &self.node.task_id,
                    parent.as_ref(),
                    &self.node.id,
                    copies,
                    cancel,
                )? {
                    candidate.versions.push((version, false));
                }
            }
            _ => {}
        }
        Ok(())
    }

    pub(in crate::harness::sessionstore::sqlite) fn apply(
        &self,
        db: &Connection,
        candidate: &Prepared,
        at: &str,
    ) -> io::Result<bool> {
        if let Some(failure) = &candidate.failure {
            self.fail(db, failure, at)?;
            return Ok(false);
        }
        match &self.action {
            Action::Budget => fail_budget(db, &self.flow, at)?,
            Action::Revoked => {
                let message = "流程固定环境包含已撤销授权，不能继续执行";
                event(
                    db,
                    &self.flow.id,
                    json!({"status":"recovery-required","gateClosed":true,
                    "error":{"code":"capability-revoked","message":message}}),
                    "workflow/recovery-required",
                    message,
                    at,
                )?;
            }
            Action::Fail(failure) => self.fail(db, failure, at)?,
            Action::Expand {
                input,
                goal,
                memory,
                parent,
                children,
            } => {
                let creation = Expansion {
                    input,
                    goal,
                    memory: memory.as_ref(),
                    parent: parent.as_ref(),
                    children,
                    targets: &candidate.targets,
                };
                self.expand(db, creation, at)?;
                candidate.commit(db)?;
            }
            Action::Join { output, .. } => {
                candidate.commit(db)?;
                self.join(db, output, at)?;
            }
        }
        Ok(true)
    }

    fn expand(&self, db: &Connection, creation: Expansion<'_>, at: &str) -> io::Result<()> {
        if creation.children.len() != creation.targets.len() {
            return Err(invalid("工作流分支候选数量不一致"));
        }
        let parent_revision = creation.parent.map_or(0, |v| v.revision);
        for (ordinal, (branch, target)) in
            creation.children.iter().zip(creation.targets).enumerate()
        {
            let ordinal = ordinal as i64;
            let path = format!("{}/{}", self.node.stable_key, branch.key);
            let task_doc = json!({"id":target.task,"requestId":target.request,"sessionId":self.flow.session_id,
                "kind":"workflow","driverVersion":"workflow/v2","steps":[],"createdAt":at,
                "goal":format!("{}\n当前工作流分支：{path}",creation.goal)});
            db.execute(
                "INSERT INTO tasks(id,request_id,input,document,session_id) VALUES(?,?,?,?,?)",
                params![
                    target.task,
                    target.request,
                    branch.input,
                    escape_json_for_go(&task_doc.to_string()),
                    self.flow.session_id
                ],
            )
            .map_err(io::Error::other)?;
            let scope_doc = json!({"id":target.scope,"workflowId":self.flow.id,"parentScopeId":self.scope.id,
                "parentNodeId":self.node.id,"path":path,"kind":self.node.kind,"taskId":target.task,
                "parentWorkspaceRevision":parent_revision,"parentMemoryRevision":creation.memory.map_or(0,|m| m.0),
                "depth":self.scope.depth+1,"ordinal":ordinal,"status":"ready","currentStepId":branch.entry,
                "inputJson":branch.input,"createdAt":at});
            let encoded = escape_json_for_go(&scope_doc.to_string());
            let document = format!(
                "{},\"body\":{}}}",
                &encoded[..encoded.len() - 1],
                branch.body
            );
            db.execute("INSERT INTO workflow_scopes(id,workflow_id,parent_node_id,task_id,ordinal,state,document)
                VALUES(?,?,?,?,?,'ready',?)", params![target.scope,self.flow.id,self.node.id,target.task,ordinal,document])
                .map_err(io::Error::other)?;
            for (ordinal, (step_id, kind)) in branch.steps.iter().enumerate() {
                let id = random_id()?;
                let status = if *step_id == branch.entry {
                    "ready"
                } else {
                    "pending"
                };
                let node = json!({"id":id,"workflowId":self.flow.id,"scopeId":target.scope,"stepId":step_id,
                    "stableKey":format!("{path}/{step_id}"),"kind":kind,"ordinal":ordinal,"status":status,
                    "taskId":target.task,"attempt":0,"revision":1,"inputJson":"","expanded":false,
                    "joinWorkspaceRevision":0,"createdAt":at,"allowedActions":[]});
                db.execute(
                    "INSERT INTO workflow_nodes(id,workflow_id,scope_id,step_id,state,document)
                    VALUES(?,?,?,?,?,?)",
                    params![
                        id,
                        self.flow.id,
                        target.scope,
                        step_id,
                        status,
                        node.to_string()
                    ],
                )
                .map_err(io::Error::other)?;
            }
            if let Some((_, memory)) = creation.memory {
                db.execute("INSERT INTO working_memories(task_id,revision,document) VALUES(?1,1,json_set(
                    ?2,'$.taskId',?1,'$.revision',1,'$.coverage',json_object('runNumber',0,'eventSeq','')))",
                    params![target.task,memory]).map_err(io::Error::other)?;
            }
        }
        self.node_update(
            db,
            "running",
            json!({"expanded":true,"attempt":self.node.attempt+1,
            "inputJson":creation.input,"joinWorkspaceRevision":parent_revision}),
        )?;
        db.execute("UPDATE workflow_scopes SET state='running',document=json_set(document,'$.status','running')
            WHERE id=?", [&self.scope.id]).map_err(io::Error::other)?;
        event(
            db,
            &self.flow.id,
            json!({}),
            "workflow/expanded",
            &self.node.id,
            at,
        )
    }

    fn join(&self, db: &Connection, output: &str, at: &str) -> io::Result<()> {
        self.node_update(db, "succeeded", json!({"outputJson":output,"endedAt":at}))?;
        let scope = progress::ScopeGraph {
            id: &self.scope.id,
            parent: &self.scope.parent_node_id,
            graph: &self.graph,
            input: &self.scope.input_json,
        };
        let patch =
            match progress::advance(db, &self.flow.id, scope, &self.step, &self.step.next, at)? {
                progress::Progress::Advanced => json!({}),
                progress::Progress::Finished(output) => {
                    json!({"status":"succeeded","activeRunId":null,
                "endedAt":at,"outputJson":output,"error":null})
                }
                progress::Progress::InvalidOutput => {
                    self.fail(
                        db,
                        &Failure::new("workflow-output", "作用域最终输出不符合固定契约")
                            .without_attempt(),
                        at,
                    )?;
                    json!({})
                }
            };
        event(
            db,
            &self.flow.id,
            patch,
            "workflow/joined",
            &self.node.id,
            at,
        )?;
        let fresh = super::read(db, &self.flow.id, &json!({}))?;
        release_session(db, &fresh, at)?;
        refresh(db, &fresh, at)
    }

    fn fail(&self, db: &Connection, failure: &Failure, at: &str) -> io::Result<()> {
        let payload = json!({"code":failure.code,"message":failure.message});
        if failure.consume_attempt && !self.node.expanded {
            db.execute(
                "UPDATE workflow_nodes SET document=json_set(document,'$.attempt',?2)
                    WHERE id=?1",
                params![self.node.id, self.node.attempt + 1],
            )
            .map_err(io::Error::other)?;
        }
        update_node(
            db,
            &self.node.id,
            "recovery-required",
            Some(&payload),
            Some(at),
        )?;
        event(
            db,
            &self.flow.id,
            json!({"status":"recovery-required","gateClosed":true,
            "currentStepId":self.node.id,"activeRunId":null,"error":payload}),
            "workflow/recovery-required",
            failure.message,
            at,
        )?;
        release_session(db, &super::read(db, &self.flow.id, &json!({}))?, at)
    }

    fn node_update(&self, db: &Connection, state: &str, patch: Value) -> io::Result<()> {
        let updated = db.execute("UPDATE workflow_nodes SET state=?3,
            document=json_set(json_patch(document,?4),'$.status',?3,'$.revision',?2+1,'$.allowedActions',json('[]'))
            WHERE id=?1 AND document->>'$.revision'=?2",
            params![self.node.id,self.node.revision,state,patch.to_string()]).map_err(io::Error::other)?;
        if updated != 1 {
            return Err(invalid("工作流节点版本已变化"));
        }
        Ok(())
    }
}

struct Expansion<'a> {
    input: &'a str,
    goal: &'a str,
    memory: Option<&'a (i64, String)>,
    parent: Option<&'a Version>,
    children: &'a [Child],
    targets: &'a [Target],
}

impl Prepared {
    fn commit(&self, db: &Connection) -> io::Result<()> {
        for (version, _) in &self.versions {
            workspace::commit(db, version, false)?;
        }
        Ok(())
    }

    pub(in crate::harness::sessionstore::sqlite) fn reject(&mut self, error: &io::Error) -> bool {
        let Some(cause) = error
            .get_ref()
            .and_then(|cause| cause.downcast_ref::<crate::harness::workspace::Error>())
        else {
            return false;
        };
        self.failure = Some(Failure::new(cause.code, cause.message));
        true
    }

    pub(in crate::harness::sessionstore::sqlite) fn discard(
        &self,
        files: &Store,
    ) -> io::Result<()> {
        let mut result = Ok(());
        for (version, fresh_task) in &self.versions {
            if let Err(error) = files.discard_workflow_candidate(version, *fresh_task) {
                result = Err(error);
            }
        }
        result
    }
}
