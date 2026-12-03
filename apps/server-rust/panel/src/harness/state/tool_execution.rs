use super::batch_execution::Failure;
use serde::{Deserialize, Serialize};
use serde_json::value::RawValue;

/// Identity checked against a committed inference before any operation is reserved.
#[derive(Clone)]
pub struct ToolRequest {
    pub run_id: String,
    pub response_id: String,
    pub index: usize,
    pub call_id: String,
    pub tool: String,
    pub arguments: Box<RawValue>,
}

#[derive(Clone, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(default, rename_all = "camelCase")]
pub(crate) struct WorkflowBinding {
    #[serde(skip_serializing_if = "String::is_empty")]
    pub workflow_id: String,
    #[serde(rename = "workflowStepId", skip_serializing_if = "String::is_empty")]
    pub step_id: String,
    #[serde(rename = "workflowAttempt", skip_serializing_if = "is_zero_i64")]
    pub attempt: i64,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub scope_id: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub node_id: String,
}

fn is_zero_i64(value: &i64) -> bool {
    *value == 0
}

pub enum ToolStart {
    PrepareMcp {
        capability: Box<RawValue>,
    },
    PrepareFixedMcp(Box<RawValue>),
    PrepareScript {
        capability: Box<RawValue>,
        arguments: Box<RawValue>,
        task: String,
        revision: i64,
        configured: bool,
    },
    PrepareWorkspace(super::super::workspace::ApprovalPreview),
    PrepareFile(super::super::file_operations::FileRequest),
    PrepareRuntime(Box<RawValue>),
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

pub struct McpAccess {
    pub(crate) capability: Box<RawValue>,
    pub(crate) server_name: String,
    pub(crate) container: Option<super::super::mcp_tool::ContainerAccess>,
}

pub struct FixedMcpAccess {
    pub(crate) capability: Box<RawValue>,
    pub(crate) stdio: Option<crate::mcp::LegacyStdio>,
}

pub enum ToolPreparation {
    Mcp(McpAccess),
    FixedMcp(FixedMcpAccess),
    Script(super::super::skill_script::Prepared),
    Workspace(super::super::workspace::PreparedApprovalPreview),
    File(super::super::file_operations::FileIdentity),
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum DispatchKind {
    Read,
    Skill,
    Script,
    Mcp,
    Workspace,
    Write,
    Task,
}

impl DispatchKind {
    pub(crate) fn writes(self) -> bool {
        matches!(self, Self::Write | Self::Task | Self::Script)
    }
}

pub enum ToolOutcome {
    Result(Box<RawValue>),
    Skill {
        value: Box<RawValue>,
        context: Option<(String, String)>,
    },
    Failed(Failure),
    McpFailed {
        value: Option<Box<RawValue>>,
        failure: Failure,
        uncertain: bool,
    },
    McpMaterial(Box<RawValue>),
    Workspace {
        value: Box<RawValue>,
        version: super::super::workspace::Version,
    },
    Script {
        value: Option<Box<RawValue>>,
        version: Option<super::super::workspace::Version>,
        failure: Option<Failure>,
        uncertain: bool,
    },
    Accepted(Box<RawValue>),
}

pub enum ExecutedTool {
    Completed(Box<RawValue>),
    Waiting,
    WaitingInput,
    WaitingApproval,
    WaitingTask,
}

pub enum ReadRetry {
    Disabled,
    Dispatch {
        operation: Box<RawValue>,
        delay_seconds: u64,
    },
    Finished(ExecutedTool),
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Operation {
    pub id: String,
    pub run_id: String,
    pub task_id: String,
    #[serde(default)]
    pub model_request_id: String,
    pub call_index: usize,
    #[serde(default)]
    pub model_call_id: String,
    #[serde(flatten)]
    pub workflow: WorkflowBinding,
    pub arguments_json: String,
    pub capability: Box<RawValue>,
    pub snapshot_digest: String,
    pub workspace_revision: i64,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub file_changes: Vec<FileChange>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub file_root: Option<super::super::file_operations::FileIdentity>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub access: Option<Access>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub authorization: Option<OperationAuthorization>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub execution: Option<Box<RawValue>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub preparation: Option<RuntimePreparation>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub resource_claims: Vec<Claim>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub resource_rules: Vec<super::chat::RevisionRef>,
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

#[derive(Clone, Deserialize, Serialize)]
pub(crate) struct FileChange {
    pub path: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub before: Option<FileContent>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub after: Option<FileContent>,
}

impl FileChange {
    pub(crate) fn new(
        path: String,
        before: Option<FileContent>,
        after: Option<FileContent>,
    ) -> Self {
        Self {
            path,
            before,
            after,
        }
    }
}

#[derive(Clone, Deserialize, Serialize)]
pub(crate) struct FileContent {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bytes: Option<u64>,
    pub digest: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
}

impl FileContent {
    pub(crate) const TEXT_LIMIT: u64 = 32 << 10;

    pub(crate) fn from_bytes(body: &[u8]) -> Self {
        let size = body.len() as u64;
        let text = if size <= Self::TEXT_LIMIT {
            std::str::from_utf8(body)
                .ok()
                .filter(|text| !text.contains('\0'))
                .map(str::to_owned)
        } else {
            None
        };
        Self {
            bytes: Some(size),
            digest: crate::tools::digest(body),
            text,
        }
    }
}

#[cfg(test)]
mod file_preview_tests {
    use super::FileContent;

    #[test]
    fn only_short_utf8_without_nul_is_previewed() {
        let limit = FileContent::TEXT_LIMIT as usize;
        assert_eq!(FileContent::from_bytes(b"").text.as_deref(), Some(""));
        assert_eq!(
            FileContent::from_bytes(&vec![b'a'; limit])
                .text
                .unwrap()
                .len(),
            limit
        );
        for body in [&[0][..], &[0xff], &vec![b'a'; limit + 1]] {
            let content = FileContent::from_bytes(body);
            assert!(content.text.is_none());
            assert_eq!(content.bytes, Some(body.len() as u64));
            assert_eq!(content.digest, crate::tools::digest(body));
        }
    }
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct RuntimePreparation {
    pub state: String,
    #[serde(default)]
    pub current: u64,
    #[serde(default)]
    pub total: u64,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub error: String,
}

impl Operation {
    pub(crate) fn runtime_reapproval(&self) -> bool {
        self.execution.is_some()
            && !self.approval_id.is_empty()
            && self
                .access
                .as_ref()
                .is_some_and(|access| access.revision > 1)
            && self.preparation.is_some()
    }
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Approval {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub access: Option<Access>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub access_decision: Option<AccessDecision>,
    #[serde(default)]
    pub kind: String,
    pub id: String,
    pub run_id: String,
    #[serde(flatten)]
    pub workflow: WorkflowBinding,
    #[serde(default)]
    pub operation_id: String,
    pub status: String,
    pub created_at: String,
    pub expires_at: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub decision: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub decided_at: String,
    #[serde(default = "empty_approval_operation")]
    pub operation: Box<RawValue>,
}

fn empty_approval_operation() -> Box<RawValue> {
    RawValue::NULL.to_owned()
}

impl Approval {
    pub(crate) fn binds(&self, current: &RawValue) -> bool {
        let encode = |raw: &RawValue| -> Option<String> {
            let mut value = elysian_go_compat::json::parse(raw.get().as_bytes()).ok()?;
            let elysian_go_compat::json::Json::Object(fields) = &mut value else {
                return None;
            };
            fields.retain(|(key, _)| {
                !(self.access.is_some() && matches!(key.as_str(), "authorization" | "preparation")
                    || matches!(
                        key.as_str(),
                        "status" | "dispatchId" | "dispatchedAt" | "resourceWait" | "task"
                    ))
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

#[derive(Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Access {
    pub revision: i64,
    pub digest: String,
    pub scope_key: String,
    pub kind: String,
    pub directories: Option<Box<RawValue>>,
    pub network: Option<Box<RawValue>>,
    pub private_cidrs: Option<Box<RawValue>>,
    pub resources: Option<Box<RawValue>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub runtime: Option<Box<RawValue>>,
    pub session_allowed: bool,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub reason: String,
}

#[derive(Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(default, rename_all = "camelCase", deny_unknown_fields)]
pub struct AccessDecision {
    pub(crate) request_id: String,
    pub(crate) expected_revision: i64,
    pub(crate) expected_digest: String,
    pub(crate) decision: String,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct OperationAuthorization {
    pub id: String,
    pub digest: String,
    pub decision: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub session_authorization_id: String,
    pub created_at: String,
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
