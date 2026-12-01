use super::batch_execution::Failure;
use serde::{Deserialize, Serialize};
use serde_json::value::RawValue;

/// Identity checked against a committed inference before any operation is reserved.
pub struct ToolRequest {
    pub run_id: String,
    pub response_id: String,
    pub index: usize,
    pub call_id: String,
    pub tool: String,
    pub arguments: Box<RawValue>,
}

pub enum ToolStart {
    Dispatch(Box<RawValue>),
    Completed(Box<RawValue>),
    Waiting,
    WaitingInput,
    Interrupted,
}

pub enum ToolOutcome {
    Result(Box<RawValue>),
    Failed(Failure),
}

pub enum ExecutedTool {
    Completed(Box<RawValue>),
    Waiting,
    WaitingInput,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Operation {
    pub id: String,
    pub run_id: String,
    pub task_id: String,
    pub model_request_id: String,
    pub call_index: usize,
    pub model_call_id: String,
    pub arguments_json: String,
    pub capability: Box<RawValue>,
    pub snapshot_digest: String,
    pub workspace_revision: i64,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub resource_claims: Vec<Claim>,
    #[serde(default)]
    pub claims_digest: String,
    pub policy: String,
    #[serde(default)]
    pub decision_source: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub source: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub policy_version: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub permission_mode: String,
    pub status: String,
    pub call_id: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub dispatch_id: String,
    pub created_at: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub dispatched_at: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub resource_wait: Option<Wait>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub ended_at: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<Failure>,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Wait {
    pub resource: String,
    pub run_id: String,
    pub operation_id: String,
    pub since: String,
    pub elapsed_seconds: i64,
    pub message: String,
    pub unknown: bool,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Attempt {
    pub id: String,
    pub run_id: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub operation_id: String,
    pub model_request_id: String,
    pub model_call_id: String,
    pub tool: String,
    pub arguments_json: String,
    pub status: String,
    pub started_at: String,
    pub step_index: i64,
    pub args: Option<Box<RawValue>>,
    pub truncated: bool,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub reserved_result_bytes: i64,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub(crate) struct Claim {
    pub kind: String,
    pub authority: String,
    pub key: String,
    pub access: String,
    #[serde(default, skip_serializing_if = "is_false")]
    pub subtree: bool,
}

impl Claim {
    pub fn conflicts(&self, other: &Self) -> bool {
        self.kind == "global"
            || other.kind == "global"
            || (self.kind == other.kind
                && self.authority == other.authority
                && (self.access != "read" || other.access != "read")
                && (self.key == other.key
                    || (self.subtree && within(&self.key, &other.key))
                    || (other.subtree && within(&other.key, &self.key))))
    }
}

fn within(parent: &str, child: &str) -> bool {
    parent == "/"
        || child
            .strip_prefix(parent)
            .is_some_and(|rest| rest.starts_with('/'))
}

fn is_false(value: &bool) -> bool {
    !*value
}
fn is_zero(value: &i64) -> bool {
    *value == 0
}
