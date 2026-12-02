use super::{
    model_request::{ContextBreakdown, ModelRequest},
    report::Report,
};
use crate::harness::model::{Response, ToolCall};
use elysian_go_compat::escape_json_for_go;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json, value::RawValue};
use std::collections::HashMap;
use time::{OffsetDateTime, format_description::well_known::Rfc3339};

const MAX_SAFE_INTEGER: i64 = (1 << 53) - 1;

#[derive(Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub(crate) struct Run {
    pub id: String,
    pub session_id: String,
    pub task_id: String,
    pub workflow_id: String,
    pub status: String,
    pub ended_at: String,
    pub error: Option<Value>,
    pub report: Option<Box<RawValue>>,
    pub recovery_policy: String,
    pub budget_policy: String,
    pub budget_stop: Option<Value>,
    pub recovery: Option<Value>,
    pub wait: Option<Value>,
    pub plan: Option<Value>,
    pub usage: Option<Value>,
    model: Option<Model>,
}

#[derive(Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct Model {
    model: String,
    context_tokens: i64,
}

#[derive(Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub(crate) struct Operation {
    id: String,
    pub(crate) model_request_id: String,
    pub(crate) model_call_id: String,
    pub(crate) approval_id: String,
    arguments_json: String,
    status: String,
    dispatch_id: String,
    dispatched_at: String,
    created_at: String,
    ended_at: String,
    error: Option<Value>,
    task: Option<crate::task_records::Reference>,
    #[serde(skip)]
    progress: Option<crate::harness::reconciliation::TaskProgress>,
    pub(crate) resource_wait: Option<Value>,
}

#[derive(Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub(crate) struct Call {
    pub id: String,
    pub tool: String,
    pub(crate) model_request_id: String,
    pub(crate) model_call_id: String,
    pub(crate) status: String,
    started_at: String,
    ended_at: String,
    pub error: Option<Value>,
    pub attempts: Option<Vec<Value>>,
    pub(crate) truncated: bool,
}

#[derive(Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub(crate) struct Approval {
    pub(crate) id: String,
    status: String,
    decided_at: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct UserInput {
    model_request_id: String,
    model_call_id: String,
}

#[derive(Default)]
pub struct Snapshot {
    pub(crate) run: Run,
    pub(crate) requests: Vec<ModelRequest>,
    pub(crate) operations: Vec<Operation>,
    pub(crate) calls: Vec<Call>,
    pub(crate) approvals: Vec<Approval>,
    pub(crate) questions: Vec<(UserInput, Box<RawValue>)>,
    pub(crate) blockers: Vec<Blocker>,
    pub(crate) continuation: Option<Box<RawValue>>,
    pub(crate) terminal_result: Option<TerminalResult>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Blocker {
    pub run_id: String,
    pub operation_id: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub lease_id: String,
    pub tool: String,
    pub message: &'static str,
    pub verifiable: bool,
}

#[derive(Serialize)]
pub(crate) struct TerminalResult {
    pub origin: &'static str,
    pub content: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub report: Option<Box<RawValue>>,
}

impl TerminalResult {
    pub(crate) fn from_report(
        budget: Option<String>,
        raw: Box<RawValue>,
    ) -> serde_json::Result<Self> {
        let report: Report = serde_json::from_str(raw.get())?;
        let text = report.text();
        Ok(Self {
            origin: "runtime",
            content: budget.map_or_else(|| text.clone(), |budget| format!("{budget}\n\n{text}")),
            report: Some(raw),
        })
    }
}

#[derive(Default)]
pub(crate) struct ToolExecution<'a> {
    pub(crate) status: &'a str,
    started_at: &'a str,
    ended_at: &'a str,
    pub(crate) error: Option<&'a Value>,
}

pub(crate) fn tool_status<'a>(
    run: &str,
    operation: Option<&'a Operation>,
    call: &'a Call,
) -> &'a str {
    execution(run, operation, Some(call), None).status
}

pub(crate) fn execution<'a>(
    run: &str,
    operation: Option<&'a Operation>,
    call: Option<&'a Call>,
    approval: Option<&'a Approval>,
) -> ToolExecution<'a> {
    let mut fact = operation.map_or(
        ToolExecution {
            status: "planned",
            ..Default::default()
        },
        |op| ToolExecution {
            status: match op.status.as_str() {
                "dispatched" => "running",
                "completed" => "unknown",
                status => status,
            },
            started_at: &op.created_at,
            ended_at: &op.ended_at,
            error: op.error.as_ref(),
        },
    );
    if let Some(call) = call {
        fact.started_at = &call.started_at;
        fact.ended_at = &call.ended_at;
        fact.error = call.error.as_ref();
        if !matches!(fact.status, "waiting-task" | "waiting-resource" | "unknown")
            || operation.is_some_and(|op| op.status == "completed")
        {
            fact.status = &call.status;
        }
        if matches!(fact.status, "interrupted" | "recovery-required")
            || terminal(run) && !terminal(fact.status)
        {
            fact.status = "unknown";
        }
    } else if operation.is_some_and(|op| {
        !op.dispatch_id.is_empty()
            || !op.dispatched_at.is_empty()
            || matches!(
                op.status.as_str(),
                "dispatched" | "unknown" | "completed" | "waiting-task"
            )
    }) {
        if terminal(run) {
            fact.status = "unknown";
        }
    } else if let Some(approval) =
        approval.filter(|a| matches!(a.status.as_str(), "denied" | "expired" | "revoked"))
    {
        fact.status = &approval.status;
        fact.ended_at = &approval.decided_at;
    } else if terminal(run)
        && matches!(
            fact.status,
            "planned" | "waiting-approval" | "waiting-resource"
        )
    {
        fact.status = "not-executed";
    }
    fact
}

pub(crate) fn terminal(status: &str) -> bool {
    matches!(status, "succeeded" | "failed" | "cancelled" | "interrupted")
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Output {
    run_id: String,
    response_id: String,
    reasoning: String,
    content: String,
    pub done: bool,
    pub timeline: Value,
}

#[derive(Clone, Default)]
pub(crate) struct Draft {
    pub reasoning: String,
    pub content: String,
}

impl Snapshot {
    pub(crate) fn apply_task_progress(
        &mut self,
        observations: &crate::harness::reconciliation::ObservedProgress,
    ) {
        for op in &mut self.operations {
            if op.status == "waiting-task"
                && let Some((reference, progress)) = observations.get(&op.id)
                && op.task.as_ref() == Some(reference)
            {
                op.progress = Some(progress.clone());
            }
        }
    }

    pub(crate) fn project(mut self, draft: Option<(String, Draft)>, now: OffsetDateTime) -> Output {
        if let Some((id, draft)) = draft
            && let Some(record) = self
                .requests
                .iter_mut()
                .find(|r| r.id == id && r.status == "running")
        {
            record.reasoning = draft.reasoning;
            record.content = draft.content;
        }
        let run = &self.run;
        let done = terminal(&run.status);
        let ops: HashMap<_, _> = self
            .operations
            .iter()
            .map(|o| ((o.model_request_id.as_str(), o.model_call_id.as_str()), o))
            .collect();
        let calls: HashMap<_, _> = self
            .calls
            .iter()
            .map(|c| ((c.model_request_id.as_str(), c.model_call_id.as_str()), c))
            .collect();
        let approvals: HashMap<_, _> = self.approvals.iter().map(|a| (a.id.as_str(), a)).collect();
        let questions: HashMap<_, _> = self
            .questions
            .iter()
            .map(|(question, raw)| {
                (
                    (
                        question.model_request_id.as_str(),
                        question.model_call_id.as_str(),
                    ),
                    raw,
                )
            })
            .collect();
        let mut entries = Vec::new();
        let mut final_response_id = "";
        let mut response_id = "";
        let mut reasoning = Vec::new();
        let mut content = "";
        for record in self.requests.iter().filter(|r| r.purpose == "inference") {
            response_id = &record.id;
            let response = record.response.as_ref();
            let (thought, text) = response
                .map_or((record.reasoning.as_str(), record.content.as_str()), |r| {
                    (r.reasoning.as_str(), r.content.as_str())
                });
            let final_text =
                response.is_some_and(|r| r.tool_calls.is_empty() && r.finish_reason == "stop");
            let incomplete = !matches!(record.status.as_str(), "running" | "succeeded")
                || response.is_some_and(|r| r.tool_calls.is_empty() && r.finish_reason != "stop");
            if final_text && !text.is_empty() {
                final_response_id = response_id;
            }
            content = if matches!(record.status.as_str(), "running" | "cancelled") {
                reasoning.push(record.reasoning.as_str());
                &record.content
            } else if let Some(response) = response {
                reasoning.push(response.reasoning.as_str());
                if final_text { &response.content } else { "" }
            } else {
                ""
            };
            for (kind, text) in [("reasoning", thought), ("content", text)] {
                if !text.is_empty() {
                    let mut entry = base_entry(
                        record,
                        &format!("{response_id}:{kind}"),
                        kind,
                        &record.started_at,
                        &record.ended_at,
                        &record.status,
                        incomplete,
                        0,
                        false,
                    );
                    entry["text"] = json!(text);
                    entries.push(entry);
                }
            }
            let Some(response) = response else { continue };
            for (index, proposal) in response.tool_calls.iter().enumerate() {
                let key = (response_id, proposal.id.as_str());
                let operation = ops.get(&key).copied();
                let call = calls.get(&key).copied();
                let approval =
                    operation.and_then(|o| approvals.get(o.approval_id.as_str()).copied());
                let fact = execution(&run.status, operation, call, approval);
                let start = if fact.started_at.is_empty() {
                    &record.ended_at
                } else {
                    fact.started_at
                };
                let mut entry = base_entry(
                    record,
                    &format!("{response_id}:tool:{}", proposal.id),
                    "tool",
                    start,
                    fact.ended_at,
                    fact.status,
                    false,
                    index,
                    call.is_some_and(|c| c.truncated),
                );
                entry["tool"] = json!(proposal.name);
                entry["modelCallId"] = json!(proposal.id);
                entry["argumentsJson"] = json!(
                    operation
                        .map(|o| o.arguments_json.as_str())
                        .filter(|arguments| !arguments.is_empty())
                        .unwrap_or_else(|| proposal.arguments.get())
                );
                if let Some(call) = call {
                    insert_text(&mut entry, "callId", &call.id);
                    if let Some(attempts) = call.attempts.as_ref().filter(|a| !a.is_empty()) {
                        entry["attempts"] = json!(attempts);
                    }
                }
                if let Some(error) = fact.error {
                    entry["error"] = error.clone();
                }
                if let Some(op) = operation
                    && let Some(mut wait) = op.resource_wait.clone()
                {
                    let end = if done { &run.ended_at } else { &op.ended_at };
                    if let Some(since) = wait["since"]
                        .as_str()
                        .and_then(|since| OffsetDateTime::parse(since, &Rfc3339).ok())
                    {
                        let end = OffsetDateTime::parse(end, &Rfc3339).unwrap_or(now);
                        wait["elapsedSeconds"] = json!((end - since).whole_seconds().max(0));
                    }
                    entry["resourceWait"] = wait;
                }
                if fact.status == "unknown" {
                    let message = fact
                        .error
                        .and_then(|e| e["message"].as_str())
                        .unwrap_or("任务结果未确认，须核实实际状态");
                    entry["progress"] = json!({"state":"unknown", "message":message});
                } else if let Some(progress) = operation.and_then(|op| op.progress.as_ref()) {
                    entry["progress"] = json!(progress);
                } else if let Some(question) = questions.get(&key) {
                    entry["kind"] = json!("user-input");
                    entry["userInput"] = json!(question);
                }
                entries.push(entry);
            }
        }
        if run.status == "cancelled" {
            final_response_id = if content.is_empty() { "" } else { response_id };
        } else if done && run.status != "succeeded" {
            content = "";
        }
        let mut timeline = json!({
            "runId": run.id, "status": run.status, "done": done, "entries": entries,
            "blockingRecovery": self.blockers,
            "usage": run.usage.clone().unwrap_or_else(|| json!({"calls":0,"resultBytes":0})),
        });
        insert_text(&mut timeline, "finalResponseId", final_response_id);
        insert_text(&mut timeline, "recoveryPolicy", &run.recovery_policy);
        insert_text(&mut timeline, "budgetPolicy", &run.budget_policy);
        let context = context_usage(run.model.as_ref(), &self.requests);
        for (key, value) in [
            ("error", self.run.error),
            ("plan", self.run.plan),
            ("recovery", self.run.recovery),
            ("budgetStop", self.run.budget_stop),
            ("wait", self.run.wait.filter(|_| !done)),
            ("continuation", self.continuation.map(|v| json!(v))),
            ("terminalResult", self.terminal_result.map(|v| json!(v))),
            ("contextUsage", context),
            ("cacheHitUsage", cache_usage(&self.requests)),
        ] {
            if let Some(value) = value {
                timeline[key] = value;
            }
        }
        Output {
            run_id: self.run.id,
            response_id: response_id.into(),
            reasoning: reasoning.join("\n\n").trim().into(),
            content: content.into(),
            done,
            timeline,
        }
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "shared wire fields for text and tool entries"
)]
fn base_entry(
    request: &ModelRequest,
    id: &str,
    kind: &str,
    started: &str,
    ended: &str,
    status: &str,
    incomplete: bool,
    call_index: usize,
    truncated: bool,
) -> Value {
    let mut entry = json!({
        "id":id, "kind":kind, "modelRequestId":request.id, "requestIndex":request.index,
        "startedAt":started, "status":status, "incomplete":incomplete,
        "callIndex":call_index, "truncated":truncated,
    });
    insert_text(&mut entry, "endedAt", ended);
    entry
}

fn insert_text(value: &mut Value, key: &str, text: &str) {
    if !text.is_empty() {
        value[key] = json!(text);
    }
}

fn context_usage(model: Option<&Model>, records: &[ModelRequest]) -> Option<Value> {
    let model = model?;
    let record = records
        .iter()
        .rev()
        .find(|r| r.purpose == "inference" && r.status == "succeeded" && r.response.is_some())?;
    let response = record.response.as_ref()?;
    let usage = &response.usage;
    let mut result = json!({"modelRequestId":record.id, "model":model.model, "contextTokens":model.context_tokens});
    let safe = |count: &i64| (0..=MAX_SAFE_INTEGER).contains(count);
    let total = match usage.total_tokens {
        Some(total) => Some(total),
        None => usage
            .prompt_tokens
            .filter(safe)
            .zip(usage.completion_tokens.filter(safe))
            .and_then(|(input, output)| input.checked_add(output)),
    };
    if let Some(total) = total.filter(safe) {
        result["totalTokens"] = json!(total);
    }
    if let Some(breakdown) = record
        .estimated_breakdown
        .as_ref()
        .and_then(|b| estimate_breakdown(b, response))
    {
        result["estimatedBreakdown"] = breakdown;
    }
    Some(result)
}

fn estimate_breakdown(b: &ContextBreakdown, response: &Response) -> Option<Value> {
    let total = [
        b.messages,
        b.system_tools,
        b.other,
        b.skills,
        b.system_prompt,
        b.mcp_tools,
    ]
    .into_iter()
    .try_fold(0_i64, add_tokens)?;
    let calls: &[ToolCall] = &response.tool_calls;
    let calls = if calls.is_empty() {
        0
    } else {
        estimate_text(&escape_json_for_go(&serde_json::to_string(calls).ok()?))
    };
    let output = estimate_text(&response.content) + estimate_text(&response.reasoning) + calls;
    add_tokens(total, output)?;
    Some(
        json!({"messages":b.messages + output, "systemTools":b.system_tools, "other":b.other,
        "skills":b.skills, "systemPrompt":b.system_prompt, "mcpTools":b.mcp_tools}),
    )
}

fn estimate_text(text: &str) -> i64 {
    let (ascii, other) = text.chars().fold((0_i64, 0_i64), |(ascii, other), ch| {
        if ch.is_ascii() {
            (ascii + 1, other)
        } else {
            (ascii, other + 1)
        }
    });
    (ascii + 3) / 4 + other
}

fn add_tokens(sum: i64, count: i64) -> Option<i64> {
    (count >= 0 && count <= MAX_SAFE_INTEGER - sum).then(|| sum + count)
}

fn cache_usage(records: &[ModelRequest]) -> Option<Value> {
    let (mut input, mut cached, mut completed) = (0, 0, false);
    for record in records
        .iter()
        .filter(|r| !matches!(r.status.as_str(), "queued" | "running"))
    {
        if record.status != "succeeded" {
            return None;
        }
        let usage = &record.response.as_ref()?.usage;
        let (prompt, hit) = (usage.prompt_tokens?, usage.cached_tokens?);
        if hit > prompt {
            return None;
        }
        input = add_tokens(input, prompt)?;
        cached = add_tokens(cached, hit)?;
        completed = true;
    }
    completed.then(|| json!({"inputTokens":input, "cachedTokens":cached}))
}
