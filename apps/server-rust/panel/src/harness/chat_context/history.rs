use super::{encode, invalid};
use crate::harness::{
    model::{Message, Problem, ToolCall},
    state::{
        chat_context::{ContextCall, RunFacts},
        chat_timeline::{Operation, execution, terminal},
        model_request::EvidenceRef,
        number_cursor,
        report::terminal_call_content,
    },
};
use serde_json::{json, value::to_raw_value};
use std::collections::HashMap;

type Cursor = (i64, i64);

pub(super) struct Group {
    pub cursor: Cursor,
    pub refs: Vec<EvidenceRef>,
    pub messages: Vec<Message>,
    pub item_ids: Vec<String>,
}

pub(super) struct Projection {
    pub messages: Vec<Message>,
    pub refs: Vec<EvidenceRef>,
    pub item_ids: Vec<String>,
}

pub(super) fn facts(
    history: Vec<RunFacts>,
    run: &str,
    goal: &str,
    coverage: Cursor,
    continuous: bool,
    image_support: bool,
) -> Result<Vec<Group>, Problem> {
    let mut groups = Vec::new();
    for mut entry in history {
        let current = entry.run.id == run;
        let last = (entry.run.run_number, sequence(&entry.run.last_seq)?);
        if entry.excluded {
            if last > coverage {
                groups.push(text_group(
                    &entry,
                    last,
                    format!(
                        "历史运行 {} 的历史上下文已隔离；执行凭据仍留存，不能据此重试外部动作。",
                        entry.run.id
                    ),
                ));
            }
            continue;
        }
        let input = (entry.run.run_number, 1);
        if input > coverage {
            let id = &entry.run.id;
            let mut content = if current {
                format!(
                    "本轮用户输入（来源 {id}:1）：\n原文已列于本轮上下文（头部或尾部当前状态），此处只保留证据引用。"
                )
            } else if entry.run.run_number == 1 && entry.run.input == goal {
                format!("原始目标已列于任务头部；来源 {id}:1")
            } else {
                format!("任务输入（来源 {id}:1）：\n{}", entry.run.input)
            };
            let dropped = entry.dropped_images;
            if dropped > 0 && image_support {
                content.push_str(&format!("\n（该轮附图 {dropped} 张因容量未重发）"));
            } else if !image_support {
                let count = entry
                    .run
                    .selection
                    .as_ref()
                    .and_then(|selection| selection.attachments.as_ref())
                    .map_or(0, Vec::len);
                if count > 0 {
                    content.push_str(&format!(
                        "\n（该轮附图 {count} 张，当前模型不支持图片输入，未重发）"
                    ));
                }
            }
            let mut group = text_group(&entry, input, content);
            group.messages[0].images = std::mem::take(&mut entry.images);
            groups.push(group);
        }
        let mut call_sequences = HashMap::new();
        for event in &entry.events {
            if event.call_id.is_empty()
                || continuous
                    && (matches!(
                        event.kind.as_str(),
                        "call/started" | "operation/task-accepted"
                    ) || event.kind.starts_with("recovery/")
                        || call_sequences.contains_key(event.call_id.as_str()))
            {
                continue;
            }
            call_sequences.insert(event.call_id.as_str(), event.seq.as_str());
        }
        for record in &entry.requests {
            let Some(response) = &record.response else {
                continue;
            };
            let mut cursor = (entry.run.run_number, sequence(&record.event_seq)?);
            let mut refs = vec![evidence(&entry.run.id, &record.event_seq)];
            let mut assistant = Message {
                role: "assistant".into(),
                content: response.content.clone(),
                ..Default::default()
            };
            if current
                && !response.tool_calls.is_empty()
                && entry.run.model.as_ref().is_some_and(|profile| {
                    profile.provider == "deepseek"
                        && matches!(
                            profile.api_format.as_str(),
                            "chat-completions" | "anthropic-messages"
                        )
                })
            {
                assistant.reasoning.clone_from(&response.reasoning);
            }
            let mut results = Vec::new();
            for (index, proposal) in response.tool_calls.iter().enumerate() {
                let id = format!("{}_{index}", record.id);
                assistant.tool_calls.push(ToolCall {
                    id: id.clone(),
                    name: proposal.name.clone(),
                    arguments: proposal.arguments.clone(),
                });
                let call = entry
                    .calls
                    .iter()
                    .find(|call| matches(call, &record.id, &proposal.id));
                let operation = operation(&entry, &record.id, &proposal.id);
                if current && call.is_none_or(|call| !terminal(&call.call.status)) {
                    return Err(invalid("当前工具调用组尚未闭合"));
                }
                if let Some(call) = call.filter(|call| terminal(&call.call.status))
                    && let Some(seq) = call_sequences.get(call.call.id.as_str())
                {
                    refs.push(evidence(&entry.run.id, seq));
                    cursor.1 = cursor.1.max(sequence(seq)?);
                }
                let mut content = if continuous
                    && let Some(call) = call.filter(|call| !call.model_content.is_empty())
                {
                    call.model_content.clone()
                } else {
                    projected(&entry, operation, call)?
                };
                if !current
                    && proposal.name == "tool_search"
                    && call.is_some_and(|call| {
                        call.call.status == "succeeded" && call.call.error.is_none()
                    })
                {
                    let receipt: serde_json::Value = serde_json::from_str(&content)
                        .map_err(|_| invalid("历史工具回执格式无效"))?;
                    content = encode(&json!({"sourceRunId":entry.run.id,"historical":true,
                        "note":"这是所属历史运行的搜索加载回执，loaded/retained 不代表本轮已加载；当前可调用工具以尾部状态和实际定义为准","receipt":receipt}))?;
                }
                results.push(Message {
                    role: "tool".into(),
                    tool_call_id: id,
                    content,
                    ..Default::default()
                });
            }
            if cursor <= coverage {
                continue;
            }
            let mut note = format!("任务事实来源：{}", encode(&refs)?);
            if !current && entry.run.status != "succeeded" {
                note.push_str("。所属运行未成功；下列内容只记录曾收到的模型输出与已确认工具结果，不是成功终答。");
            }
            let mut messages = vec![user(note), assistant];
            messages.extend(results);
            groups.push(Group {
                cursor,
                refs,
                messages,
                item_ids: Vec::new(),
            });
        }
        if continuous {
            for event in entry
                .events
                .iter()
                .filter(|event| event.kind == "recovery/recovered")
            {
                let cursor = (entry.run.run_number, sequence(&event.seq)?);
                if cursor <= coverage {
                    continue;
                }
                if let Some(call) = entry
                    .calls
                    .iter()
                    .find(|call| call.call.id == event.call_id)
                {
                    let op = operation(
                        &entry,
                        &call.call.model_request_id,
                        &call.call.model_call_id,
                    );
                    let note = format!(
                        "追加核实证据（保留原工具消息）：{}:{}\n{}",
                        entry.run.id,
                        event.seq,
                        projected(&entry, op, Some(call))?
                    );
                    groups.push(text_group(&entry, cursor, note));
                }
            }
        }
        for item in &entry.items {
            let cursor = (entry.run.run_number, sequence(&item.event_seq)?);
            if cursor <= coverage {
                continue;
            }
            let mut group = text_group(
                &entry,
                cursor,
                format!(
                    "已加载资料来源：{}",
                    encode(&json!({
                        "source":item.source,"ref":item.reference,"path":item.path,"digest":item.digest,"callId":item.call_id,
                    }))?
                ),
            );
            group.item_ids.push(item.id.clone());
            groups.push(group);
        }
        if !current
            && terminal(&entry.run.status)
            && entry.run.status != "succeeded"
            && last > coverage
        {
            groups.push(text_group(
                &entry,
                last,
                format!(
                    "历史运行终态（来源 {}:{}）：{}",
                    entry.run.id,
                    entry.run.last_seq,
                    encode(&json!({"status":entry.run.status,
                "endReason":entry.run.end_reason,"error":entry.run.error}))?
                ),
            ));
        }
    }
    groups.sort_by_key(|group| group.cursor);
    Ok(groups)
}

pub(super) fn flatten(groups: Vec<Group>) -> Projection {
    let (mut messages, mut refs, mut items) = (Vec::new(), Vec::new(), Vec::new());
    for group in groups {
        messages.extend(group.messages);
        refs.extend(group.refs);
        items.extend(group.item_ids);
    }
    Projection {
        messages,
        refs,
        item_ids: items,
    }
}

fn operation<'a>(run: &'a RunFacts, request: &str, model_call: &str) -> Option<&'a Operation> {
    run.operations
        .iter()
        .find(|op| op.model_request_id == request && op.model_call_id == model_call)
}

fn matches(call: &ContextCall, request: &str, model_call: &str) -> bool {
    call.call.model_request_id == request && call.call.model_call_id == model_call
}

fn projected(
    run: &RunFacts,
    op: Option<&Operation>,
    call: Option<&ContextCall>,
) -> Result<String, Problem> {
    let approval = op.and_then(|op| {
        run.approvals
            .iter()
            .find(|approval| approval.id == op.approval_id)
    });
    let fact = execution(&run.run.status, op, call.map(|call| &call.call), approval);
    let wait = op.and_then(|op| op.resource_wait.as_ref());
    let status = fact.status;
    match status {
        "not-executed" => encode(
            &json!({"error":{"code":"tool-not-executed","message":"运行已结束，该工具提议未派发、未执行"},"resourceWait":wait}),
        ),
        "waiting-resource" => encode(
            &json!({"error":{"code":"resource-waiting","message":"等待资源，该工具未派发、未执行"},"resourceWait":wait}),
        ),
        "denied" | "expired" | "revoked" => encode(
            &json!({"error":{"code":format!("tool-{status}"),"message":"该工具提议未获有效批准，未执行"}}),
        ),
        _ => {
            let result = call.and_then(|call| call.result.as_deref());
            let evidence = call.and_then(|call| call.evidence.as_deref());
            let truncated = call.is_some_and(|call| call.call.truncated);
            let attempts = call
                .and_then(|call| call.call.attempts.as_deref())
                .unwrap_or_default();
            let attempts = attempts
                .iter()
                .map(to_raw_value)
                .collect::<Result<Vec<_>, _>>()
                .map_err(|_| invalid("工具尝试记录无效"))?;
            let error = fact
                .error
                .map(to_raw_value)
                .transpose()
                .map_err(|_| invalid("工具错误记录无效"))?;
            let status = if call.is_some_and(|call| terminal(&call.call.status))
                && fact.status != "unknown"
            {
                fact.status
            } else {
                "interrupted"
            };
            terminal_call_content(
                status,
                &attempts,
                result,
                error.as_deref(),
                evidence,
                truncated,
            )
            .map_err(|_| invalid("工具回执记录无效"))
        }
    }
}

fn text_group(entry: &RunFacts, cursor: Cursor, content: String) -> Group {
    Group {
        cursor,
        refs: vec![evidence(&entry.run.id, &cursor.1.to_string())],
        messages: vec![user(content)],
        item_ids: Vec::new(),
    }
}

fn evidence(run: &str, seq: &str) -> EvidenceRef {
    EvidenceRef {
        run_id: run.into(),
        event_seq: seq.into(),
    }
}

pub(super) fn sequence(seq: &str) -> Result<i64, Problem> {
    number_cursor(seq).map_err(|_| invalid("上下文证据游标无效"))
}

pub(super) fn user(content: String) -> Message {
    Message {
        role: "user".into(),
        content,
        ..Default::default()
    }
}
