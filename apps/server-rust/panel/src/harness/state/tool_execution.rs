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
    Dispatch {
        operation: Box<RawValue>,
        kind: DispatchKind,
    },
    Completed(Box<RawValue>),
    Waiting,
    WaitingInput,
    WaitingApproval,
    Interrupted,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum DispatchKind {
    Read,
    Write,
    Task,
}

impl DispatchKind {
    pub(crate) fn writes(self) -> bool {
        self != Self::Read
    }
}

pub enum ToolOutcome {
    Result(Box<RawValue>),
    Failed(Failure),
    Accepted(Box<RawValue>),
}

pub enum ExecutedTool {
    Completed(Box<RawValue>),
    Waiting,
    WaitingInput,
    WaitingApproval,
    WaitingTask,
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
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub approval_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub task: Option<crate::task_records::Reference>,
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
pub(crate) struct Approval {
    pub kind: String,
    pub id: String,
    pub run_id: String,
    pub operation_id: String,
    pub status: String,
    pub created_at: String,
    pub expires_at: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub decision: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub decided_at: String,
    pub operation: Box<RawValue>,
}

impl Approval {
    pub(crate) fn binds(&self, current: &RawValue) -> bool {
        let encode = |raw: &RawValue| -> Option<String> {
            let mut value = elysian_go_compat::json::parse(raw.get().as_bytes()).ok()?;
            let elysian_go_compat::json::Json::Object(fields) = &mut value else {
                return None;
            };
            fields.retain(|(key, _)| {
                !matches!(
                    key.as_str(),
                    "status" | "dispatchId" | "dispatchedAt" | "resourceWait" | "task"
                )
            });
            Some(value.encode())
        };
        let Ok(operation) = serde_json::from_str::<Operation>(current.get()) else {
            return false;
        };
        self.kind == "operation"
            && self.id == operation.approval_id
            && self.run_id == operation.run_id
            && self.operation_id == operation.id
            && encode(&self.operation).is_some_and(|original| Some(original) == encode(current))
    }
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
