use super::invalid;
use crate::harness::{schema, sessionstore::sqlite::revocations};
use rusqlite::{Connection, params};
use serde::Deserialize;
use serde_json::value::RawValue;
use std::{collections::HashMap, io};

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct Instance {
    pub(super) definition_id: String,
    pub(super) definition_revision: i64,
    pub(super) input_json: String,
    pub(super) snapshot: Box<RawValue>,
    #[serde(default)]
    pub(super) task_id: String,
    pub(super) model: Option<Box<RawValue>>,
    #[serde(default)]
    pub(super) definitions: Vec<Box<RawValue>>,
    #[serde(default)]
    pub(super) limits: Limits,
}

#[derive(Default, Deserialize)]
#[serde(default)]
pub(super) struct Limits {
    pub(super) attempts: i64,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct Graph {
    #[serde(default)]
    pub(super) entry: String,
    pub(super) steps: Vec<Box<RawValue>>,
    pub(super) output_schema_json: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct Step {
    pub(super) id: String,
    pub(super) kind: String,
    #[serde(default)]
    pub(super) instruction: String,
    pub(super) input: Box<RawValue>,
    #[serde(default)]
    pub(super) next: String,
    pub(super) output_schema_json: String,
    pub(super) condition: Option<Box<RawValue>>,
    #[serde(default)]
    pub(super) capability: String,
    pub(super) selection: Option<Box<RawValue>>,
    pub(super) parallel: Option<Box<RawValue>>,
    pub(super) foreach: Option<Box<RawValue>>,
    pub(super) subworkflow: Option<Box<RawValue>>,
    #[serde(default)]
    pub(super) then: String,
    #[serde(default, rename = "else")]
    pub(super) otherwise: String,
    pub(super) finish: Option<Box<RawValue>>,
}

pub(super) fn find_step(graph: &Graph, id: &str) -> io::Result<Step> {
    let mut found = None;
    for raw in &graph.steps {
        let step: Step = serde_json::from_str(raw.get())?;
        if step.id == id && found.replace(step).is_some() {
            return Err(invalid("固定工作流定义含有重复步骤"));
        }
    }
    found.ok_or_else(|| invalid("固定工作流定义缺少当前步骤"))
}

pub(super) fn outcomes(
    db: &Connection,
    workflow: &str,
    scope: &str,
) -> io::Result<HashMap<String, String>> {
    let sql = if !scope.is_empty() {
        "SELECT step_id,document->>'$.outputJson' FROM workflow_nodes WHERE scope_id=?2
             AND workflow_id=?1 AND state='succeeded' ORDER BY rowid"
    } else {
        "SELECT a.step_id, CASE
             WHEN c.id IS NOT NULL THEN COALESCE(c.document->'$.result','null')
             WHEN COALESCE(a.document->>'$.outputCallId','')<>'' THEN NULL
             WHEN COALESCE(a.document->>'$.outputRequestId','')<>'' THEN CASE
                  WHEN json_array_length(m.document,'$.response.toolCalls')=1
                  THEN m.document->'$.response.toolCalls[0].arguments' END
             ELSE a.document->>'$.outputJson' END
         FROM workflow_attempts a
         LEFT JOIN calls c ON c.id=a.document->>'$.outputCallId' AND c.run_id=a.run_id
         LEFT JOIN model_requests m ON m.id=a.document->>'$.outputRequestId' AND m.run_id=a.run_id
         WHERE a.workflow_id=?1 AND a.state='succeeded' AND ?2='' ORDER BY a.number,a.rowid"
    };
    let mut stmt = db.prepare(sql).map_err(io::Error::other)?;
    stmt.query_map(params![workflow, scope], |row| {
        Ok((row.get(0)?, row.get(1)?))
    })
    .and_then(Iterator::collect)
    .map_err(io::Error::other)
}

pub(super) fn output_valid(schema_json: &str, value: &str) -> bool {
    let (Ok(schema), Ok(input)) = (
        RawValue::from_string(schema_json.into()),
        RawValue::from_string(value.into()),
    ) else {
        return false;
    };
    schema::check(&schema, &input).is_ok()
}

pub(super) fn object_schema(raw: &str) -> bool {
    let Ok(object) = serde_json::from_str::<serde_json::Value>(raw) else {
        return false;
    };
    object["type"] == "object"
        && RawValue::from_string(raw.into()).is_ok_and(|raw| schema::supported(&raw))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct Scope {
    pub(super) id: String,
    #[serde(default)]
    pub(super) parent_node_id: String,
    pub(super) input_json: String,
    pub(super) body: Box<RawValue>,
    #[serde(default)]
    pub(super) ordinal: i64,
    #[serde(default)]
    pub(super) depth: i64,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct Node {
    pub(super) id: String,
    pub(super) workflow_id: String,
    pub(super) scope_id: String,
    pub(super) step_id: String,
    pub(super) kind: String,
    pub(super) task_id: String,
    pub(super) revision: i64,
    pub(super) attempt: i64,
    #[serde(default)]
    pub(super) run_id: String,
    #[serde(default)]
    pub(super) stable_key: String,
    #[serde(default)]
    pub(super) expanded: bool,
    #[serde(default)]
    pub(super) join_workspace_revision: i64,
    #[serde(default)]
    pub(super) input_json: String,
}

pub(super) fn load<T: serde::de::DeserializeOwned>(
    db: &Connection,
    sql: &str,
    params: impl rusqlite::Params,
) -> io::Result<T> {
    let raw: String = db
        .query_row(sql, params, |row| row.get(0))
        .map_err(io::Error::other)?;
    Ok(serde_json::from_str(&raw)?)
}

pub(super) fn environment_revoked(db: &Connection, snapshot: &RawValue) -> io::Result<bool> {
    #[derive(Default, Deserialize)]
    #[serde(default, rename_all = "camelCase")]
    struct Environment {
        skills: Option<Vec<Revision>>,
        servers: Option<Vec<Revision>>,
        execution_profiles: Option<Vec<Revision>>,
        grants: Option<Vec<Revision>>,
    }
    #[derive(Deserialize)]
    struct Revision {
        id: String,
        revision: i64,
    }
    #[derive(Deserialize)]
    struct Snapshot {
        environment: Environment,
    }
    let root: Snapshot = serde_json::from_str(snapshot.get())?;
    let env = root.environment;
    for (kind, entries) in [
        ("skill", env.skills),
        ("mcp", env.servers),
        ("execution-profile", env.execution_profiles),
        ("grant", env.grants),
    ] {
        for reference in entries.into_iter().flatten() {
            if revocations::contains(db, kind, &reference.id, reference.revision)? {
                return Ok(true);
            }
        }
    }
    Ok(false)
}
