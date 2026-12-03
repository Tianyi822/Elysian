use super::super::strings;
use super::{Instance, Run, Step, approvals, chat, evaluation, retirement};
use crate::{harness::state::random_id, tools::digest};
use elysian_go_compat::json::{parse, quote};
use rusqlite::{Connection, params};
use serde::Deserialize;
use serde_json::{json, value::RawValue};
use std::io;
use time::{Duration, OffsetDateTime, format_description::well_known::Rfc3339};

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Gate {
    #[serde(default)]
    workflow_attempt: i64,
    workflow_id: String,
    workflow_step_id: String,
    #[serde(default)]
    scope_id: String,
    #[serde(default)]
    node_id: String,
    content_digest: String,
    input_json: String,
}

pub(super) fn digest_for(
    instance: &Instance,
    workflow: &str,
    step: &Step,
    input: &str,
) -> Option<String> {
    if step.instruction.trim().is_empty()
        || !step.capability.is_empty()
        || !step.then.is_empty()
        || !step.otherwise.is_empty()
        || step.condition.is_some()
        || step.selection.is_some()
        || step.parallel.is_some()
        || step.foreach.is_some()
        || step.subworkflow.is_some()
        || step.next.is_empty() == step.finish.is_none()
    {
        return None;
    }
    let snapshot = snapshot_digest(&instance.snapshot)?;
    let binding = parse(step.input.get().as_bytes()).ok()?;
    let binding = evaluation::go_binding(&binding).ok()?;
    let next_or_finish = if let Some(finish) = &step.finish {
        let finish = parse(finish.get().as_bytes()).ok()?;
        format!(r#","finish":{}"#, evaluation::go_binding(&finish).ok()?)
    } else {
        format!(r#","next":{}"#, quote(&step.next))
    };
    let step = format!(
        r#"{{"id":{},"kind":"approval","instruction":{},"input":{},"outputSchemaJson":{}{next_or_finish}}}"#,
        quote(&step.id),
        quote(&step.instruction),
        binding,
        quote(&step.output_schema_json)
    );
    let payload = format!(
        r#"{{"WorkflowID":{},"Revision":{},"Step":{step},"Input":{},"Snapshot":{}}}"#,
        quote(workflow),
        instance.definition_revision,
        quote(input),
        quote(&snapshot)
    );
    Some(digest(payload.as_bytes()))
}

pub(super) fn snapshot_digest(raw: &RawValue) -> Option<String> {
    #[derive(Deserialize)]
    struct Snapshot {
        digest: String,
    }
    let snapshot: Snapshot = serde_json::from_str(raw.get()).ok()?;
    (!snapshot.digest.is_empty()).then_some(snapshot.digest)
}

pub(super) enum Decision {
    New,
    Approved(Vec<String>),
    Invalid,
}

pub(super) fn decision(
    db: &Connection,
    run: &retirement::InterruptedRun,
    source: &Run,
    step: &Step,
    digest: &str,
    at: &str,
) -> io::Result<Decision> {
    let ids = strings(
        db,
        "SELECT id FROM approvals WHERE run_id=? ORDER BY rowid",
        [&run.id],
    )?;
    if ids.is_empty() {
        return Ok(Decision::New);
    }
    let now = OffsetDateTime::parse(at, &Rfc3339).map_err(io::Error::other)?;
    let mut consumed = Vec::new();
    for id in ids {
        let (raw, approval) = approvals::read(db, &id)?;
        let expiry =
            OffsetDateTime::parse(&approval.expires_at, &Rfc3339).map_err(io::Error::other)?;
        if approval.status != "approved" || expiry <= now {
            continue;
        }
        let gate: Gate = serde_json::from_str(raw.get())?;
        if approval.run_id != run.id
            || approval.kind != "workflow-gate"
            || approval.decision != "approved"
            || approval.access.is_some()
            || !approval.operation_id.is_empty()
            || !super::super::approval::empty_operation(&approval.operation)
            || gate.workflow_id != run.workflow_id
            || gate.workflow_step_id != step.id
            || gate.workflow_attempt != source.workflow_attempt
            || gate.scope_id != source.scope_id
            || gate.node_id != source.node_id
            || gate.input_json != source.input
            || gate.content_digest != digest
            || !db
                .query_row(
                    "SELECT operation_id IS NULL FROM approvals WHERE id=? AND run_id=?",
                    params![id, run.id],
                    |row| row.get::<_, bool>(0),
                )
                .map_err(io::Error::other)?
        {
            return Ok(Decision::Invalid);
        }
        consumed.push(id);
    }
    Ok(if consumed.is_empty() {
        Decision::Invalid
    } else {
        Decision::Approved(consumed)
    })
}

pub(super) fn request(
    db: &Connection,
    run: &retirement::InterruptedRun,
    source: &Run,
    step: &Step,
    digest: &str,
    at: &str,
    seq: i64,
) -> io::Result<()> {
    let id = random_id()?;
    let expires = (OffsetDateTime::parse(at, &Rfc3339).map_err(io::Error::other)?
        + Duration::hours(24))
    .format(&Rfc3339)
    .map_err(io::Error::other)?;
    let mut doc = json!({"id":id,"runId":run.id,"kind":"workflow-gate","workflowId":run.workflow_id,
        "workflowStepId":step.id,"status":"pending","createdAt":at,
        "expiresAt":expires,"contentDigest":digest,"instruction":step.instruction,"inputJson":source.input});
    if !source.scope_id.is_empty() {
        doc["scopeId"] = json!(source.scope_id);
        doc["nodeId"] = json!(source.node_id);
    }
    if source.workflow_attempt != 0 {
        doc["workflowAttempt"] = json!(source.workflow_attempt);
    }
    db.execute(
        "INSERT INTO approvals(id,run_id,state,expires_at,document) VALUES (?,?,'pending',?,?)",
        params![id, run.id, expires, doc.to_string()],
    )
    .map_err(io::Error::other)?;
    db.execute(
        "UPDATE runs SET state='waiting-approval',document=json_set(document,
        '$.status','waiting-approval','$.phase','waiting-approval','$.lastSeq',?2) WHERE id=?1",
        params![run.id, seq.to_string()],
    )
    .map_err(io::Error::other)?;
    chat::recovery::event(
        db,
        &run.id,
        seq,
        "approval/request",
        at,
        Some(json!({"approvalId":id})),
    )
}
