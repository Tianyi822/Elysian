use crate::harness::model::{Profile, Response};
use elysian_go_compat::escape_json_for_go;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json, value::RawValue};
use std::io;

use super::number_cursor;

/// Durable model request and public response. In-flight text is display-only.
#[derive(Default, Deserialize, Serialize)]
#[serde(default, rename_all = "camelCase")]
pub struct ModelRequest {
    #[serde(skip_serializing_if = "String::is_empty")]
    pub logical_id: String,
    #[serde(skip_serializing_if = "is_zero")]
    pub attempt: i64,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub correction_key: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub estimated_breakdown: Option<ContextBreakdown>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub tool_names: Vec<String>,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub reasoning: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub content: String,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub context_item_ids: Vec<String>,
    pub id: String,
    pub run_id: String,
    pub index: i64,
    pub purpose: String,
    pub status: String,
    pub started_at: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub ended_at: String,
    pub context_refs: Option<Vec<EvidenceRef>>,
    pub memory_revision: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub response: Option<Response>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<ModelFailure>,
    pub estimated_tokens: i64,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub event_seq: String,
    pub history_seq: String,
}

#[derive(Default, Deserialize, Serialize)]
#[serde(default, rename_all = "camelCase")]
pub struct ContextBreakdown {
    pub messages: i64,
    pub system_tools: i64,
    pub other: i64,
    pub skills: i64,
    pub system_prompt: i64,
    pub mcp_tools: i64,
}

#[derive(Clone, Default, Deserialize, Serialize)]
#[serde(default, rename_all = "camelCase")]
pub struct EvidenceRef {
    pub run_id: String,
    pub event_seq: String,
}

#[derive(Default, Deserialize, Serialize)]
#[serde(default, rename_all = "camelCase")]
pub struct ModelFailure {
    #[serde(skip_serializing_if = "is_zero")]
    pub retry_after_seconds: i64,
    #[serde(skip_serializing_if = "is_false")]
    pub retryable: bool,
    pub code: String,
    pub message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub evidence: Option<Box<RawValue>>,
}

#[derive(Default, PartialEq, Eq)]
pub enum ModelCorrection {
    #[default]
    None,
    Protocol,
    RetryTransient,
}

/// The rest of the Go Run document stays in the store and is never re-encoded here.
#[derive(Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct ModelRun {
    pub id: String,
    pub task_id: String,
    pub workspace_revision: i64,
    pub session_id: String,
    pub workflow_id: String,
    pub driver: String,
    pub scope_id: String,
    pub workflow_output_schema_json: String,
    pub driver_version: String,
    pub budget_policy: String,
    pub recovery_policy: String,
    pub policy_frozen: bool,
    pub status: String,
    pub cancel_requested_at: String,
    pub superseded_by_run_id: String,
    pub last_seq: String,
    pub history_seq: String,
    pub initial_memory_revision: i64,
    pub active_milliseconds: i64,
    pub workflow_active_reserved: i64,
    pub worker_restarts: i64,
    pub worker_progress: i64,
    pub model: Option<Profile>,
    pub selection: Option<ModelSelection>,
    pub snapshot: Option<ModelSnapshot>,
    pub wait: Option<ModelWait>,
    pub resume: Option<ModelCursor>,
    pub(crate) diagnosis: Option<RunDiagnosis>,
    pub(crate) pending_failure: Option<PendingFailure>,
    pub usage: ModelUsage,
    pub limits: ModelLimits,
}

#[derive(Deserialize)]
pub(crate) struct PendingFailure {
    pub error: super::batch_execution::Failure,
}

#[derive(Default, Deserialize, Serialize)]
#[serde(default, rename_all = "camelCase")]
pub struct RunDiagnosis {
    pub(crate) methods: Vec<BlockedMethod>,
    pub rounds: i64,
    pub last_request: i64,
    pub message: String,
}

#[derive(Deserialize, Serialize, PartialEq, Eq)]
pub(crate) struct BlockedMethod {
    pub key: String,
    pub target: String,
    pub tool: String,
    pub reason: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ModelCursor {
    pub response_id: String,
    pub call_index: usize,
}

#[derive(Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct ModelSelection {
    pub reasoning_level: String,
    pub(crate) skills: Option<Vec<super::chat::RevisionRef>>,
    pub(crate) resources: Option<Vec<super::chat::ResourceRef>>,
    pub(crate) prompts: Option<Vec<super::chat::PromptRef>>,
}

#[derive(Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct ModelSnapshot {
    pub tool_loading: String,
    pub authorization_mode: String,
    pub policy_version: String,
}

#[derive(Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct ModelWait {
    pub kind: String,
    pub request_id: String,
    pub attempts: i64,
}

#[derive(Clone, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct ModelUsage {
    pub calls: i64,
    pub model_requests: i64,
    pub tokens: i64,
    pub estimated_tokens: i64,
    pub actual_tokens: Option<i64>,
    pub cached_tokens: Option<i64>,
    pub result_bytes: i64,
}

#[derive(Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct ModelLimits {
    pub output_tokens: i64,
    pub queue_capacity: i64,
    pub max_steps: i64,
    pub max_model_requests: i64,
    pub model_timeout_seconds: i64,
    pub call_timeout_seconds: i64,
    pub run_timeout_seconds: i64,
    pub token_budget: i64,
    pub model_response_bytes: i64,
    pub memory_bytes: usize,
    pub run_result_bytes: i64,
    pub result_bytes: i64,
}

pub struct ModelEvent {
    pub run_id: String,
    pub session_id: String,
    pub(crate) workflow_id: String,
    pub(crate) workflow_token_delta: i64,
    pub previous_sequence: String,
    pub sequence: i64,
    pub(crate) document: String,
    pub(crate) changes: String,
}

impl ModelRun {
    pub fn continuous(&self) -> bool {
        self.driver_version == "v2" && self.budget_policy == "resource-budget/v2"
    }

    pub(crate) fn evidence_recovery(&self) -> bool {
        self.driver_version == "v2"
            && !self.session_id.is_empty()
            && self.workflow_id.is_empty()
            && matches!(
                self.recovery_policy.as_str(),
                "evidence-recovery/v1" | "evidence-recovery/v2"
            )
    }

    pub fn resource_budget(&self) -> bool {
        self.driver_version == "v2" && self.budget_policy == "resource-budget/v1"
    }

    pub(crate) fn next_sequence(&self) -> io::Result<i64> {
        if self.last_seq.is_empty() {
            return Err(amount_error());
        }
        number_cursor(&self.last_seq)?
            .checked_add(1)
            .ok_or_else(amount_error)
    }

    pub(crate) fn event(
        &self,
        kind: &str,
        at: &str,
        usage: &ModelUsage,
        phase: Option<&str>,
        data: Value,
    ) -> io::Result<ModelEvent> {
        #[derive(Serialize)]
        #[serde(rename_all = "camelCase")]
        struct Event<'a> {
            run_id: &'a str,
            seq: String,
            #[serde(rename = "type")]
            kind: &'a str,
            at: &'a str,
            data: Value,
        }
        let sequence = self.next_sequence()?;
        let seq = sequence.to_string();
        // JSON merge removes the fields omitted by the Go zero-value encoder.
        let mut changes = json!({"lastSeq":seq,"usage": {
            "modelRequests": nonzero(usage.model_requests), "tokens":nonzero(usage.tokens),
            "estimatedTokens":nonzero(usage.estimated_tokens), "actualTokens":usage.actual_tokens,
            "cachedTokens":usage.cached_tokens,
        }});
        if let Some(phase) = phase {
            changes["phase"] = json!(phase);
        }
        let document = escape_json_for_go(&serde_json::to_string(&Event {
            run_id: &self.id,
            seq,
            kind,
            at,
            data,
        })?);
        Ok(ModelEvent {
            run_id: self.id.clone(),
            session_id: self.session_id.clone(),
            workflow_id: self.workflow_id.clone(),
            workflow_token_delta: 0,
            previous_sequence: self.last_seq.clone(),
            sequence,
            document,
            changes: changes.to_string(),
        })
    }
}

impl ModelUsage {
    pub(crate) fn start(&mut self, estimate: i64) -> io::Result<()> {
        self.model_requests = add(self.model_requests, 1)?;
        self.tokens = add(self.tokens, estimate)?;
        self.estimated_tokens = add(self.estimated_tokens, estimate)?;
        Ok(())
    }

    pub(crate) fn finish(&mut self, record: &ModelRequest, max_tokens: i64) -> io::Result<()> {
        if let Some(response) = &record.response {
            let output_estimate = add(response_bytes(response)?, 32)?;
            self.estimated_tokens = add(self.estimated_tokens, output_estimate)?;
            let charged = match response.usage.total_tokens {
                Some(charged) => charged,
                None => add(output_estimate, record.estimated_tokens)?,
            };
            self.tokens = add(self.tokens, charged - record.estimated_tokens)?;
            self.actual_tokens = total(
                self.actual_tokens,
                response.usage.total_tokens,
                record.index,
            )?;
            self.cached_tokens = total(
                self.cached_tokens,
                response.usage.cached_tokens,
                record.index,
            )?;
        } else {
            self.actual_tokens = None;
            self.cached_tokens = None;
            if record
                .error
                .as_ref()
                .is_some_and(|error| error.code == "model-tool-not-loaded")
            {
                self.tokens = add(self.tokens, max_tokens)?;
                self.estimated_tokens = add(self.estimated_tokens, max_tokens)?;
            }
        }
        Ok(())
    }
}

pub(crate) fn response_bytes(response: &Response) -> io::Result<i64> {
    let json = escape_json_for_go(&serde_json::to_string(response)?);
    i64::try_from(json.len()).map_err(io::Error::other)
}

fn total(previous: Option<i64>, actual: Option<i64>, index: i64) -> io::Result<Option<i64>> {
    actual
        .filter(|_| previous.is_some() || index == 0)
        .map(|value| add(previous.unwrap_or_default(), value))
        .transpose()
}

fn add(left: i64, right: i64) -> io::Result<i64> {
    left.checked_add(right)
        .filter(|value| *value >= 0)
        .ok_or_else(amount_error)
}

fn amount_error() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, "模型请求序号或用量无效")
}
fn nonzero(value: i64) -> Option<i64> {
    (value != 0).then_some(value)
}

fn is_zero(value: &i64) -> bool {
    *value == 0
}
fn is_false(value: &bool) -> bool {
    !value
}
