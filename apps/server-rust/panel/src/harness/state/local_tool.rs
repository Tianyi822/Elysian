use super::{batch_execution::Failure, chat::encode, chat_input, number_cursor, valid_request_id};
use elysian_go_compat::json as go_json;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json, value::RawValue};
use std::{collections::HashSet, io, sync::LazyLock};

#[derive(Clone, Copy)]
pub(crate) enum LocalTool {
    Plan,
    History,
    Input,
}

impl LocalTool {
    pub fn named(name: &str) -> Option<Self> {
        match name {
            "update_plan" => Some(Self::Plan),
            "task_history" => Some(Self::History),
            chat_input::TOOL => Some(Self::Input),
            _ => None,
        }
    }

    pub fn event(self) -> &'static str {
        match self {
            Self::Plan => "plan/update",
            Self::History => "history/read",
            Self::Input => "user-input/request",
        }
    }

    pub(crate) fn frozen_descriptor(self) -> &'static str {
        static PLAN: LazyLock<String> = LazyLock::new(|| {
            descriptor(
                "update_plan",
                "task-plan",
                "update-plan",
                "规划并更新当前轮复杂任务的进度。提交完整的有序步骤列表，保留仍属同一步骤的稳定 ID；状态为 pending、in_progress 或 completed，最多一个进行中。问答、只读查询和单一交付目标的简单任务无需计划；只有 3 个及以上可独立检查的步骤、跨多个领域或要依据中间结果决策时才使用。根据新发现可增删或调整步骤，开始执行及确认完成时更新；只有结果已确认才标记完成，最终答复前核对。计划不授予执行权限。",
                json!({"type":"object","properties":{"steps":{"type":"array","minItems":1,"maxItems":20,
                    "items":{"type":"object","properties":{
                        "id":{"type":"string","minLength":1,"maxLength":64},
                        "title":{"type":"string","minLength":1,"maxLength":200},
                        "status":{"type":"string","enum":["pending","in_progress","completed"]}
                    },"required":["id","title","status"],"additionalProperties":false}
                }},"required":["steps"],"additionalProperties":false}),
            )
        });
        static HISTORY: LazyLock<String> = LazyLock::new(|| {
            descriptor(
                "task_history",
                "task-history",
                "task-history",
                "只读检索当前任务的持久事件、工具回执和模型回复。支持证据引用 runId:eventSeq、关键词和增量游标；每次最多20项、16KiB。长记录按原引用与 nextOffset 分段读取。用于压缩后追溯原始事实，不能读取其他任务，不授予执行权限。",
                json!({"type":"object","properties":{
                    "reference":{"type":"string","maxLength":200},
                    "keyword":{"type":"string","maxLength":200},
                    "cursor":{"type":"string","maxLength":32},
                    "offset":{"type":"integer","minimum":0}
                },"additionalProperties":false}),
            )
        });
        static INPUT: LazyLock<String> = LazyLock::new(|| {
            descriptor(
                chat_input::TOOL,
                "user-input",
                "request-user-input",
                "缺少会影响结论或操作的目标、范围或偏好时，请用户选择后继续原任务。一次 1–3 题，每题 2–3 个单选项，用户也可自行填写。必须单独调用，不能与其他工具混批；已有明确默认值、可通过工具查询的信息和模型服务错误不应提问。用户回答不授予额外执行权限。",
                json!({"type":"object","properties":{"questions":{"type":"array","minItems":1,"maxItems":3,"items":{
                    "type":"object","properties":{
                        "id":{"type":"string","minLength":1,"maxLength":64},
                        "header":{"type":"string","minLength":1,"maxLength":40},
                        "question":{"type":"string","minLength":1,"maxLength":1000},
                        "recommendedOptionId":{"type":"string","maxLength":64},
                        "options":{"type":"array","minItems":2,"maxItems":3,"items":{"type":"object","properties":{
                            "id":{"type":"string","minLength":1,"maxLength":64},
                            "label":{"type":"string","minLength":1,"maxLength":100},
                            "description":{"type":"string","minLength":1,"maxLength":300}
                        },"required":["id","label","description"],"additionalProperties":false}}
                    },"required":["id","header","question","options"],"additionalProperties":false
                }}},"required":["questions"],"additionalProperties":false}),
            )
        });
        match self {
            Self::Plan => &PLAN,
            Self::History => &HISTORY,
            Self::Input => &INPUT,
        }
    }

    pub fn matches_descriptor(self, raw: &RawValue) -> bool {
        go_json::parse(raw.get().as_bytes())
            .is_ok_and(|value| value.encode() == self.frozen_descriptor())
    }
}

fn descriptor(
    name: &str,
    source: &str,
    action: &str,
    description: &str,
    parameters: Value,
) -> String {
    let value = json!({
        "name":name,"source":source,"description":description,"parameters":parameters,
        "ref":{"id":"","revision":0},"readOnly":true,
        "metadata":{"domain":"agent","action":action,"effect":"read","exposure":"agent",
            "version":"1","readOnly":true}
    });
    go_json::parse(value.to_string().as_bytes())
        .unwrap()
        .encode()
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct RunPlan {
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub source_run_id: String,
    pub revision: i64,
    pub updated_at: String,
    pub steps: Vec<PlanStep>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct PlanStep {
    id: String,
    title: String,
    pub status: PlanStatus,
}

#[derive(Clone, Copy, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum PlanStatus {
    Pending,
    InProgress,
    Completed,
}

pub(crate) fn plan_steps(raw: &str) -> Result<Vec<PlanStep>, Failure> {
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Input {
        steps: Vec<PlanStep>,
    }
    let shape = || {
        Failure::new(
            "invalid-plan",
            "计划须包含 1–20 个步骤，每步提供编号、最多 200 字的名称及 pending、in_progress 或 completed 状态",
        )
    };
    let Input { mut steps } = serde_json::from_str(raw).map_err(|_| shape())?;
    if !(1..=20).contains(&steps.len())
        || steps.iter().any(|step| {
            !(1..=64).contains(&step.id.chars().count())
                || !(1..=200).contains(&step.title.chars().count())
        })
    {
        return Err(shape());
    }
    let mut ids = HashSet::new();
    let mut active = 0;
    for step in &mut steps {
        let title = step.title.trim();
        if !valid_request_id(&step.id) || !ids.insert(&step.id) || title.is_empty() {
            return Err(Failure::new(
                "invalid-plan",
                "步骤编号必须有效且唯一，步骤名称不能为空",
            ));
        }
        if title.len() != step.title.len() {
            step.title = title.to_owned();
        }
        active += usize::from(step.status == PlanStatus::InProgress);
    }
    if active > 1 {
        return Err(Failure::new("invalid-plan", "同一时间最多一个步骤进行中"));
    }
    Ok(steps)
}

pub(crate) struct HistoryQuery {
    pub cursor: i64,
    pub run: String,
    pub sequence: i64,
    pub keyword: String,
    pub offset: usize,
}

impl HistoryQuery {
    pub(crate) fn parse(raw: &str) -> Result<Self, Failure> {
        #[derive(Default, Deserialize)]
        #[serde(default, deny_unknown_fields)]
        struct Input {
            reference: String,
            keyword: String,
            cursor: String,
            offset: usize,
        }
        let invalid = || Failure::new("invalid-history-query", "历史查询参数无效");
        let input: Input = serde_json::from_str(raw).map_err(|_| invalid())?;
        if input.reference.chars().count() > 200
            || input.keyword.chars().count() > 200
            || input.cursor.chars().count() > 32
            || input.offset > i64::MAX as usize
        {
            return Err(invalid());
        }
        if input.offset > 0 && input.reference.is_empty() {
            return Err(Failure::new(
                "invalid-history-reference",
                "分段读取须指定原证据引用",
            ));
        }
        let cursor = number_cursor(&input.cursor)
            .map_err(|_| Failure::new("invalid-cursor", "分页游标无效"))?;
        let (run, sequence) = if input.reference.is_empty() {
            ("", 0)
        } else {
            let (run, sequence) = input
                .reference
                .split_once(':')
                .filter(|(_, sequence)| !sequence.contains(':'))
                .ok_or_else(|| {
                    Failure::new("invalid-history-reference", "证据引用须为 runId:eventSeq")
                })?;
            let sequence = number_cursor(sequence)
                .ok()
                .filter(|seq| *seq > 0)
                .ok_or_else(|| Failure::new("invalid-history-reference", "证据引用序号无效"))?;
            (run, sequence)
        };
        Ok(Self {
            cursor,
            run: run.into(),
            sequence,
            keyword: input.keyword,
            offset: input.offset,
        })
    }
}

#[derive(Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct HistoryPage {
    items: Vec<Box<RawValue>>,
    #[serde(skip_serializing_if = "String::is_empty")]
    next_cursor: String,
    has_more: bool,
    #[serde(skip)]
    bytes: usize,
}

impl HistoryPage {
    pub fn push(
        &mut self,
        row_id: i64,
        event: &RawValue,
        call: &RawValue,
        model: &RawValue,
        offset: usize,
    ) -> io::Result<Result<bool, Failure>> {
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Event {
            run_id: String,
            seq: String,
            #[serde(rename = "type")]
            kind: String,
        }
        if self.items.len() == 20 {
            self.has_more = true;
            return Ok(Ok(false));
        }
        let record: Event = serde_json::from_str(event.get())?;
        let reference = format!("{}:{}", record.run_id, record.seq);
        #[derive(Serialize)]
        struct Detail<'a> {
            call: &'a RawValue,
            event: &'a RawValue,
            model: &'a RawValue,
        }
        #[derive(Serialize)]
        struct Entry<'a> {
            detail: &'a RawValue,
            reference: &'a str,
        }
        let detail = RawValue::from_string(encode(&Detail { call, event, model })?)?;
        let mut entry = encode(&Entry {
            detail: &detail,
            reference: &reference,
        })?;
        if entry.len() > 12000 || offset > 0 {
            let detail = detail.get();
            let start = offset.min(detail.len());
            if !detail.is_char_boundary(start) {
                return Ok(Err(Failure::new(
                    "invalid-history-offset",
                    "分段偏移必须位于字符边界",
                )));
            }
            let mut end = (start + 1800).min(detail.len());
            while !detail.is_char_boundary(end) {
                end -= 1;
            }
            let mut chunk = json!({"reference":reference,"type":record.kind,
                "content":&detail[start..end],"offset":start,"truncated":end < detail.len()});
            if end < detail.len() {
                chunk["nextOffset"] = json!(end);
            }
            entry = encode(&chunk)?;
        }
        if self.bytes + entry.len() > 15000 && !self.items.is_empty() {
            self.has_more = true;
            return Ok(Ok(false));
        }
        self.bytes += entry.len();
        self.items.push(RawValue::from_string(entry)?);
        self.next_cursor = row_id.to_string();
        Ok(Ok(true))
    }
}
