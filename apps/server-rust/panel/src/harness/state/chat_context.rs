use super::{
    ChatMessage,
    chat::WorkingMemory,
    chat_timeline::{Approval, Call, Operation, terminal},
    model_request::{ModelRequest, ModelRun, RunDiagnosis},
};
use crate::harness::model::{Image, Problem, Profile};
use elysian_agent_worker::protocol::{ModelResponse, ToolCall};
use serde::Deserialize;
use serde_json::value::RawValue;

/// One consistent read of the frozen Run and the facts needed to prepare inference.
pub struct InferenceFacts {
    pub(crate) snapshot: Box<RawValue>,
    pub(crate) input: InferenceInput,
}

pub(crate) enum InferenceInput {
    Failed(super::batch_execution::Failure),
    Diagnose {
        sequence: String,
        diagnosis: Option<RunDiagnosis>,
    },
    Replay {
        response: ModelResponse,
        sequence: String,
        watermark: i64,
    },
    Context(Box<ContextFacts>),
}

pub(crate) struct ContextFacts {
    pub(crate) current: ModelRun,
    pub(crate) task_goal: String,
    pub(in crate::harness) memory: WorkingMemory,
    pub(crate) runs: Vec<RunFacts>,
    pub(crate) shared: Vec<ChatMessage>,
    pub(crate) current_images: Vec<Image>,
    pub(crate) tool_loads: Vec<ContextCall>,
    pub(crate) skill_loads: Vec<crate::harness::skill_loading::Loaded>,
    pub(crate) workflow_steps: Vec<WorkflowFact>,
    pub(crate) protocol_correction: Option<ProtocolCorrection>,
}

pub(crate) struct ProtocolCorrection {
    pub(crate) message: String,
    pub(crate) search: bool,
    pub(crate) stopped: bool,
}

pub(crate) struct WorkflowFact {
    pub(crate) reference: super::model_request::EvidenceRef,
    pub(crate) message: String,
}

pub(crate) fn replay(
    run: &ModelRun,
    record: Option<&ModelRequest>,
    calls: &[Call],
    unfinished: bool,
) -> Result<Option<ModelResponse>, Problem> {
    if unfinished {
        return Err(Problem::new(
            409,
            "outcome-unknown",
            "当前工具调用组尚未闭合",
        ));
    }
    let Some(record) = record else {
        return Ok(None);
    };
    let invalid = |message| Problem::new(409, "invalid-agent-operation", message);
    if record.status == "running" {
        return Err(invalid("模型请求尚未结清"));
    }
    if record.status != "succeeded"
        || !matches!(record.purpose.as_str(), "inference" | "input-material")
    {
        return Ok(None);
    }
    let response = record
        .response
        .as_ref()
        .ok_or_else(|| invalid("模型响应缺失"))?;
    if record.purpose == "input-material" && response.tool_calls.is_empty() {
        return Ok(None);
    }
    let settled = |id: &str| {
        calls.iter().any(|call| {
            call.model_request_id == record.id && call.model_call_id == id && terminal(&call.status)
        })
    };
    let next = response
        .tool_calls
        .iter()
        .take_while(|proposal| settled(&proposal.id))
        .count();
    if response.tool_calls[next..]
        .iter()
        .any(|proposal| settled(&proposal.id))
        || run
            .resume
            .as_ref()
            .is_some_and(|cursor| cursor.response_id == record.id && cursor.call_index != next)
    {
        return Err(invalid("模型恢复游标与已保存的调用不符"));
    }
    if response.tool_calls.is_empty() {
        if response.finish_reason != "stop" || response.content.trim().is_empty() {
            return Err(invalid("已保存模型响应缺少完整答复"));
        }
    } else if response.finish_reason != "tool_calls" {
        return Err(invalid("工具提议缺少完整结束标记"));
    } else if next == response.tool_calls.len() {
        return Ok(None);
    }
    Ok(Some(ModelResponse {
        id: record.id.clone(),
        start_index: next.try_into().map_err(|_| invalid("模型恢复游标无效"))?,
        final_result: response.tool_calls.is_empty(),
        tool_calls: response
            .tool_calls
            .iter()
            .map(|call| ToolCall {
                id: call.id.clone(),
                name: call.name.clone(),
                args: Some(call.arguments.clone()),
            })
            .collect(),
    }))
}

pub(crate) struct RunFacts {
    pub run: ContextRun,
    pub excluded: bool,
    pub requests: Vec<ModelRequest>,
    pub calls: Vec<ContextCall>,
    pub operations: Vec<Operation>,
    pub approvals: Vec<Approval>,
    pub events: Vec<ContextEvent>,
    pub items: Vec<ContextItem>,
    pub images: Vec<Image>,
    pub dropped_images: usize,
}

#[derive(Deserialize)]
#[serde(default, rename_all = "camelCase")]
#[derive(Default)]
pub(crate) struct ContextRun {
    pub id: String,
    pub run_number: i64,
    pub input: String,
    pub status: String,
    pub last_seq: String,
    pub end_reason: String,
    pub error: Option<Box<RawValue>>,
    pub plan: Option<Box<RawValue>>,
    pub diagnosis: Option<Box<RawValue>>,
    pub completion_checks: i64,
    pub selection: Option<Selection>,
    pub model: Option<Profile>,
}

#[derive(Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub(crate) struct Selection {
    pub attachments: Option<Vec<ImageRef>>,
    pub continue_from_run_id: String,
}

#[derive(Deserialize)]
pub(crate) struct ImageRef {
    pub id: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ContextCall {
    #[serde(flatten)]
    pub call: Call,
    #[serde(default)]
    pub model_content: String,
    pub result: Option<Box<RawValue>>,
    pub evidence: Option<Box<RawValue>>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ContextEvent {
    pub seq: String,
    #[serde(rename = "type")]
    pub kind: String,
    #[serde(default)]
    pub call_id: String,
}

#[derive(Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub(crate) struct ContextItem {
    pub id: String,
    pub source: String,
    pub path: String,
    pub digest: String,
    pub call_id: String,
    #[serde(rename = "ref")]
    pub reference: Option<Box<RawValue>>,
    pub event_seq: String,
}
