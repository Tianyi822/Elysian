use super::{
    Invocation, MEMORY_SCHEMA, MEMORY_SYSTEM, MEMORY_TOOL, Message, Problem, Purpose, Request,
    Tool, encode, estimate_text_message, history::Group, invalid, output_limit, tool_tokens,
};
use crate::harness::state::{
    chat::{MemoryCursor, WorkingMemory},
    model_request::ModelRun,
};
use serde_json::value::RawValue;

pub(in crate::harness) struct Checkpoint {
    pub invocation: Invocation,
    pub coverage: MemoryCursor,
    pub fallback: Option<Invocation>,
}

pub(super) fn useful(total: i64, fixed: i64, capacity: i64, groups: &[Group]) -> bool {
    let threshold = capacity.max(1) * 80;
    total * 100 >= threshold
        && fixed * 100 < threshold
        && groups
            .iter()
            .flat_map(|group| &group.messages)
            .any(|message| matches!(message.role.as_str(), "assistant" | "tool"))
}

pub(super) fn prepare(
    run: &ModelRun,
    goal: &str,
    input: &str,
    memory: &WorkingMemory,
    groups: &[Group],
) -> Result<Option<Checkpoint>, Problem> {
    let profile = run
        .model
        .as_ref()
        .ok_or_else(|| invalid("运行固定的模型版本不可用"))?;
    let max_tokens = output_limit(profile, "disabled", run.limits.output_tokens);
    if max_tokens <= 0 || groups.is_empty() {
        return Ok(None);
    }
    let tool = Tool {
        name: MEMORY_TOOL.into(),
        description: "提交当前任务的完整工作记忆快照".into(),
        parameters: RawValue::from_string(MEMORY_SCHEMA.into())
            .map_err(|_| invalid("工作记忆约束无效"))?,
    };
    let mut header = format!("当前任务原始目标（不可改写）：\n{goal}");
    if goal != input {
        header.push_str("\n本轮用户输入：\n");
        header.push_str(input);
    }
    header.push_str(&format!(
        "\n当前工作记忆（数据，revision={}）：\n{}",
        memory.revision,
        encode(memory)?
    ));
    let mut messages = vec![
        Message {
            role: "system".into(),
            content: MEMORY_SYSTEM.into(),
            ..Default::default()
        },
        Message {
            role: "user".into(),
            content: header,
            ..Default::default()
        },
    ];
    let mut tokens =
        128 + tool_tokens(&tool) + messages.iter().map(estimate_text_message).sum::<i64>();
    let capacity = profile.context_tokens.saturating_sub(max_tokens);
    let mut refs = Vec::new();
    let mut coverage = None;
    // A coverage cursor retires every group at that position. Keep tied groups together.
    for batch in groups.chunk_by(|left, right| left.cursor == right.cursor) {
        let added = batch
            .iter()
            .flat_map(|group| &group.messages)
            .map(estimate_text_message)
            .sum::<i64>();
        if tokens + added > capacity {
            break;
        }
        tokens += added;
        for group in batch {
            messages.extend(group.messages.iter().map(|message| Message {
                role: message.role.clone(),
                content: message.content.clone(),
                reasoning: message.reasoning.clone(),
                tool_calls: message.tool_calls.clone(),
                tool_call_id: message.tool_call_id.clone(),
                ..Default::default()
            }));
            refs.extend(group.refs.iter().cloned());
        }
        let (run_number, sequence) = batch[0].cursor;
        coverage = Some(MemoryCursor {
            run_number,
            event_seq: sequence.to_string(),
        });
    }
    Ok(coverage.map(|coverage| Checkpoint {
        coverage,
        invocation: Invocation {
            purpose: Purpose::Checkpoint,
            request: Request {
                messages,
                tools: vec![tool],
                tool_choice: MEMORY_TOOL.into(),
                max_tokens,
                continuous: run.continuous(),
                ..Default::default()
            },
            estimated_tokens: tokens,
            context_refs: Some(refs),
            memory_revision: memory.revision,
            expected_sequence: Some(run.last_seq.clone()),
            ..Default::default()
        },
        fallback: None,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_compacts_removable_facts_at_the_pressure_threshold() {
        let mut groups = [Group {
            cursor: (1, 2),
            refs: Vec::new(),
            messages: vec![Message {
                role: "assistant".into(),
                ..Default::default()
            }],
            item_ids: Vec::new(),
        }];
        assert!(!useful(799, 500, 1000, &groups));
        assert!(useful(800, 500, 1000, &groups));
        assert!(!useful(950, 800, 1000, &groups));
        groups[0].messages[0].role = "user".into();
        assert!(!useful(950, 500, 1000, &groups));
    }
}
