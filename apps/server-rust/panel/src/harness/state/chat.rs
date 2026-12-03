use super::{batch::BatchLimits, valid_request_id};
use crate::harness::model::{Problem, Profile};
use elysian_go_compat::compact_json_for_go;
use serde::{Deserialize, Serialize};
use serde_json::value::RawValue;
use std::{collections::HashSet, io};

pub const BUDGET_POLICY: &str = "resource-budget/v2";
pub const RECOVERY_POLICY: &str = "evidence-recovery/v2";
pub const USER_BYTES: usize = 32_768;
pub const IMAGE_BYTES_PER_FILE: i64 = 1_048_576;
pub const IMAGE_BYTES_PER_MESSAGE: i64 = 8_388_608;

pub(crate) fn validate_attachment_sizes(
    sizes: impl IntoIterator<Item = i64>,
) -> Result<(), Problem> {
    let mut total = 0_i64;
    for bytes in sizes {
        if bytes > IMAGE_BYTES_PER_FILE {
            return Err(bad("attachment-too-large", "单张图片不能超过 1 MiB。"));
        }
        total = total.saturating_add(bytes);
    }
    if total > IMAGE_BYTES_PER_MESSAGE {
        return Err(bad(
            "attachment-message-too-large",
            "本条消息附件合计超过 8 MiB，请分批发送。",
        ));
    }
    Ok(())
}

#[derive(Clone, Copy)]
pub enum Target<'a> {
    Session(&'a str),
    Task(&'a str),
}

#[derive(Deserialize, Serialize)]
#[serde(default, rename_all = "camelCase")]
#[derive(Default)]
pub struct Input {
    #[serde(skip_serializing_if = "String::is_empty")]
    pub continue_from_run_id: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub(crate) authorization_mode: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub(crate) extension_mode: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub(crate) permission_mode: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub replace_message_id: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub(crate) reasoning_level: String,
    #[serde(skip_serializing_if = "empty")]
    pub(crate) skills: Option<Vec<RevisionRef>>,
    #[serde(skip_serializing_if = "empty")]
    pub(crate) resources: Option<Vec<ResourceRef>>,
    #[serde(skip_serializing_if = "empty")]
    pub(crate) prompts: Option<Vec<PromptRef>>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub attachments: Vec<AttachmentRef>,
    pub request_id: String,
    pub content: String,
}

fn empty<T>(selection: &Option<Vec<T>>) -> bool {
    selection.as_ref().is_none_or(Vec::is_empty)
}

#[derive(Clone, Debug, Deserialize, Eq, Hash, PartialEq, Serialize)]
#[serde(default, rename_all = "camelCase")]
#[derive(Default)]
pub(crate) struct RevisionRef {
    pub id: String,
    pub revision: i64,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub digest: String,
}

#[derive(Deserialize, Serialize)]
#[serde(default, rename_all = "camelCase")]
#[derive(Default, Eq, Hash, PartialEq)]
pub(crate) struct ResourceRef {
    pub server_id: String,
    pub uri: String,
}

#[derive(Deserialize, Serialize)]
#[serde(default, rename_all = "camelCase")]
#[derive(Default)]
pub(crate) struct PromptRef {
    pub server_id: String,
    pub name: String,
    pub arguments: Option<Box<RawValue>>,
}

#[derive(Deserialize, Serialize)]
#[serde(default)]
#[derive(Default)]
pub struct AttachmentRef {
    pub id: String,
}

impl Input {
    pub(crate) fn canonical(&mut self, target: Target<'_>) -> Result<String, Problem> {
        if !self.continue_from_run_id.is_empty()
            && (matches!(target, Target::Session(_))
                || !self.replace_message_id.is_empty()
                || !valid_request_id(&self.continue_from_run_id)
                || !self.attachments.is_empty())
        {
            return Err(bad(
                "invalid-continuation",
                "继续任务必须引用原任务轮次，不能同时编辑重发或附加图片",
            ));
        }
        if !matches!(self.authorization_mode.as_str(), "" | "on-demand") {
            return Err(bad(
                "invalid-authorization-mode",
                "授权模式只能为 on-demand 或省略",
            ));
        }
        if !matches!(self.extension_mode.as_str(), "" | "enabled") {
            return Err(bad(
                "invalid-extension-mode",
                "扩展模式只能为 enabled 或省略",
            ));
        }
        if !matches!(
            self.permission_mode.as_str(),
            "" | "ask" | "assist" | "full"
        ) {
            return Err(bad(
                "invalid-permission-mode",
                "权限模式必须为 ask、assist 或 full",
            ));
        }
        if !valid_request_id(&self.request_id) {
            return Err(bad(
                "invalid-request-id",
                "请求标识必须为 1 到 128 位字母、数字或 ._:-",
            ));
        }
        if self.content.trim().is_empty() || self.content.len() > USER_BYTES {
            return Err(bad("invalid-content", "用户输入为空或超过长度限制"));
        }
        let mut seen = HashSet::new();
        self.attachments.retain(|item| seen.insert(item.id.clone()));
        let (operation, target_id) = match target {
            Target::Session(id) => ("create-task", id),
            Target::Task(id) => ("continue-task", id),
        };
        #[derive(Serialize)]
        #[serde(rename_all = "camelCase")]
        struct Canonical<'a> {
            #[serde(skip_serializing_if = "str::is_empty")]
            authorization_mode: &'a str,
            #[serde(skip_serializing_if = "str::is_empty")]
            extension_mode: &'a str,
            operation: &'a str,
            target_id: &'a str,
            content: &'a str,
            skills: &'a Option<Vec<RevisionRef>>,
            resources: &'a Option<Vec<ResourceRef>>,
            prompts: &'a Option<Vec<PromptRef>>,
            #[serde(skip_serializing_if = "<[AttachmentRef]>::is_empty")]
            attachments: &'a [AttachmentRef],
            #[serde(skip_serializing_if = "str::is_empty")]
            reasoning_level: &'a str,
            #[serde(skip_serializing_if = "str::is_empty")]
            replace_message_id: &'a str,
            #[serde(skip_serializing_if = "str::is_empty")]
            permission_mode: &'a str,
            #[serde(skip_serializing_if = "str::is_empty")]
            continue_from_run_id: &'a str,
        }
        let canonical = Canonical {
            authorization_mode: &self.authorization_mode,
            extension_mode: &self.extension_mode,
            operation,
            target_id,
            content: &self.content,
            skills: &self.skills,
            resources: &self.resources,
            prompts: &self.prompts,
            attachments: &self.attachments,
            reasoning_level: &self.reasoning_level,
            replace_message_id: &self.replace_message_id,
            permission_mode: if self.permission_mode == "ask" {
                ""
            } else {
                &self.permission_mode
            },
            continue_from_run_id: &self.continue_from_run_id,
        };
        serde_json::to_string(&canonical)
            .map(|encoded| compact_json_for_go(&encoded))
            .map_err(|_| bad("invalid-input", "无法编码任务输入"))
    }

    pub(crate) fn check_profile(&self, profile: &Profile) -> Result<(), Problem> {
        if !profile.capabilities.text || !profile.capabilities.tools {
            return Err(bad("model-capability", "所选模型必须支持文本与工具调用"));
        }
        if !self.attachments.is_empty() && !profile.capabilities.image {
            return Err(bad(
                "image-unsupported",
                "当前模型不支持图片输入，请移除附件后重试",
            ));
        }
        if !self.reasoning_level.is_empty()
            && !profile
                .capabilities
                .reasoning_levels
                .contains(&self.reasoning_level)
        {
            return Err(bad(
                "unsupported-reasoning-level",
                "当前模型不支持所选思考等级，请重新选择",
            ));
        }
        Ok(())
    }
}

fn bad(code: &'static str, message: &'static str) -> Problem {
    Problem::new(400, code, message)
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(in crate::harness) struct RunLimits {
    model_timeout_seconds: usize,
    user_bytes: usize,
    memory_bytes: usize,
    model_response_bytes: usize,
    image_bytes_per_file: i64,
    image_bytes_per_message: i64,
    #[serde(flatten)]
    base: BatchLimits,
}

impl From<BatchLimits> for RunLimits {
    fn from(mut base: BatchLimits) -> Self {
        base.max_steps = 0;
        base.run_timeout_seconds = 0;
        base.run_result_bytes = 0;
        Self {
            model_timeout_seconds: 1800,
            user_bytes: USER_BYTES,
            memory_bytes: 16_384,
            model_response_bytes: 2_097_152,
            image_bytes_per_file: IMAGE_BYTES_PER_FILE,
            image_bytes_per_message: IMAGE_BYTES_PER_MESSAGE,
            base,
        }
    }
}

/// Contains only public model data and the already-resolved capability snapshot.
pub enum WorkerExit {
    Checkpoint,
    Shutdown,
    WorkerLost,
    Failed(super::batch_execution::Failure),
    WaitingModel(super::model_request::ModelFailure),
    WaitingStorage,
    WaitingRead,
}

pub struct QueuedChat<'a> {
    pub(in crate::harness) input: &'a Input,
    pub(in crate::harness) target: Target<'a>,
    pub(in crate::harness) canonical: &'a str,
    pub(in crate::harness) session_id: &'a str,
    pub(in crate::harness) task_id: &'a str,
    pub(in crate::harness) run_id: &'a str,
    pub(in crate::harness) message_id: &'a str,
    pub(in crate::harness) at: &'a str,
    pub(in crate::harness) model: &'a Profile,
    pub(in crate::harness) snapshot: &'a RawValue,
    pub(in crate::harness) limits: BatchLimits,
}

pub(in crate::harness) fn encode(record: &impl Serialize) -> io::Result<String> {
    let json = serde_json::to_string(record).map_err(io::Error::other)?;
    Ok(compact_json_for_go(&json))
}

#[derive(Default, Deserialize, Serialize)]
#[serde(default, rename_all = "camelCase")]
pub(in crate::harness) struct WorkingMemory {
    #[serde(skip_serializing_if = "String::is_empty")]
    pub memory_status: String,
    pub task_id: String,
    pub revision: i64,
    updated_at: String,
    pub(crate) coverage: MemoryCursor,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub objective: String,
    constraints: Option<Vec<String>>,
    facts: Option<Vec<MemoryFact>>,
    todos: Option<Vec<String>>,
    open_questions: Option<Vec<String>>,
    summary: String,
}

impl WorkingMemory {
    pub fn empty(task_id: &str) -> Self {
        Self {
            task_id: task_id.into(),
            coverage: MemoryCursor {
                event_seq: "0".into(),
                ..Default::default()
            },
            constraints: Some(Vec::new()),
            facts: Some(Vec::new()),
            todos: Some(Vec::new()),
            open_questions: Some(Vec::new()),
            ..Default::default()
        }
    }

    pub(crate) fn for_inference(mut self) -> Self {
        if self.memory_status == "invalidated" {
            let mut empty = Self::empty(&self.task_id);
            empty.revision = self.revision;
            return empty;
        }
        self.objective.clear();
        self.memory_status.clear();
        self
    }

    pub(in crate::harness) fn consolidate(
        self,
        record: &super::model_request::ModelRequest,
        coverage: MemoryCursor,
        max_bytes: usize,
        at: &str,
    ) -> Option<String> {
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase", deny_unknown_fields)]
        struct Proposal {
            expected_revision: i64,
            constraints: Vec<String>,
            facts: Vec<MemoryFact>,
            todos: Vec<String>,
            open_questions: Vec<String>,
            summary: String,
        }
        let response = record.response.as_ref()?;
        let [call] = response.tool_calls.as_slice() else {
            return None;
        };
        if record.status != "succeeded"
            || response.finish_reason != "tool_calls"
            || call.name != crate::harness::chat_context::MEMORY_TOOL
            || call.arguments.get().len() > max_bytes
            || record.memory_revision != self.revision
        {
            return None;
        }
        let proposal: Proposal = serde_json::from_str(call.arguments.get()).ok()?;
        let known: HashSet<_> = record
            .context_refs
            .iter()
            .flatten()
            .chain(
                self.facts
                    .iter()
                    .flatten()
                    .flat_map(|fact| fact.sources.iter().flatten()),
            )
            .map(|reference| (&reference.run_id, &reference.event_seq))
            .collect();
        if proposal.expected_revision != self.revision
            || proposal.facts.iter().any(|fact| {
                fact.text.is_empty()
                    || fact.sources.as_ref().is_none_or(|sources| {
                        sources.is_empty()
                            || sources.iter().any(|reference| {
                                !known.contains(&(&reference.run_id, &reference.event_seq))
                            })
                    })
            })
        {
            return None;
        }
        let memory = Self {
            task_id: self.task_id,
            revision: self.revision.checked_add(1)?,
            updated_at: at.into(),
            coverage,
            constraints: Some(proposal.constraints),
            facts: Some(proposal.facts),
            todos: Some(proposal.todos),
            open_questions: Some(proposal.open_questions),
            summary: proposal.summary,
            ..Default::default()
        };
        let encoded = encode(&memory).ok()?;
        (encoded.len() <= max_bytes).then_some(encoded)
    }
}

#[derive(Default, Deserialize, Serialize)]
#[serde(default, rename_all = "camelCase")]
pub struct MemoryCursor {
    pub run_number: i64,
    pub event_seq: String,
}

#[derive(Default, Deserialize, Serialize)]
#[serde(default)]
struct MemoryFact {
    text: String,
    sources: Option<Vec<super::model_request::EvidenceRef>>,
}
