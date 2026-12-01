use serde::{Deserialize, Serialize};
use serde_json::value::RawValue;

#[derive(Deserialize)]
pub(crate) struct Plan {
    pub steps: Option<Vec<PlanStep>>,
}
#[derive(Deserialize)]
pub(crate) struct PlanStep {
    status: String,
    title: String,
}
impl Plan {
    pub fn remaining(&self) -> Vec<String> {
        self.steps
            .iter()
            .flatten()
            .filter(|step| step.status != "completed")
            .map(|step| step.title.clone())
            .collect()
    }
}

pub(crate) fn budget_text(resource: &str, plan: Option<&Plan>) -> String {
    let label = match resource {
        "tokens" => "本轮 token 额度",
        "active-time" => "本轮活动时间",
        "results" => "本轮结果容量",
        _ => "",
    };
    let mut text = format!("本轮额度已用完，进度已保存。\n\n原因：{label}已达到边界。");
    if let Some(plan) = plan {
        let pending = plan.remaining();
        let total = plan.steps.as_ref().map_or(0, Vec::len);
        text.push_str(&format!(
            "\n\n已保存的计划：{}/{} 步标记完成。",
            total - pending.len(),
            total
        ));
        if !pending.is_empty() {
            text.push_str(&format!("\n\n待处理：{}。", pending.join("；")));
        }
    }
    text + "\n\n可在原会话继续任务；结果未知的操作须先核实。"
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Step {
    pub call_id: String,
    pub tool: String,
    pub status: String,
    pub attempts: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<Box<RawValue>>,
}

#[derive(Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub(crate) struct Report {
    #[serde(skip_serializing_if = "String::is_empty")]
    pub objective: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub stage: String,
    pub outcome: String,
    pub reason: String,
    pub completed: i64,
    pub failed: i64,
    pub unconfirmed: i64,
    pub steps: Vec<Step>,
    pub remaining: Vec<String>,
    pub next: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub analysis: String,
}
impl Report {
    pub fn text(&self) -> String {
        let mut text = String::new();
        if !self.objective.is_empty() {
            text.push_str(&format!("目标：{}\n\n", self.objective));
        }
        text.push_str(&format!(
            "{}\n\n问题：{}\n\n执行情况：{} 项调用已确认成功，{} 项失败，{} 项结果未确认。",
            self.outcome, self.reason, self.completed, self.failed, self.unconfirmed
        ));
        if !self.stage.is_empty() {
            text.push_str(&format!("\n停止阶段：{}", self.stage));
        }
        if !self.steps.is_empty() {
            text.push_str("\n\n处理记录：");
        }
        for step in &self.steps {
            let status = match step.status.as_str() {
                "succeeded" => "已确认成功",
                "failed" => "失败",
                "unknown" => "结果未确认",
                "not-executed" => "未执行",
                _ => "未确认完成",
            };
            text.push_str(&format!("\n- `{}`：{status}", step.tool));
            if step.attempts > 1 {
                text.push_str(&format!("，尝试 {} 次", step.attempts));
            }
            if let Some(error) = &step.error {
                #[derive(Deserialize, Default)]
                struct Failure {
                    #[serde(default)]
                    message: String,
                }
                let failure = serde_json::from_str::<Failure>(error.get()).unwrap_or_default();
                text.push_str(&format!("；{}", failure.message));
            }
        }
        if !self.remaining.is_empty() {
            text.push_str(&format!("\n\n未完成：{}。", self.remaining.join("；")));
        }
        if !self.analysis.is_empty() {
            text.push_str(&format!(
                "\n\n原因分析（模型根据以上事实生成）：{}",
                self.analysis
            ));
        }
        text + "\n\n下一步：" + &self.next
    }
}

/// Project a terminal Call for the model without parsing and rounding the tool's raw JSON result.
pub(crate) fn terminal_call_content(
    status: &str,
    attempts: &[Box<RawValue>],
    result: Option<&RawValue>,
    error: Option<&RawValue>,
    evidence: Option<&RawValue>,
    truncated: bool,
) -> serde_json::Result<String> {
    use std::collections::BTreeMap;
    const UNKNOWN: &str =
        r#"{"code":"outcome-unknown","message":"调用结果未确认，须核实实际状态，不得直接重放"}"#;
    let mut fields = BTreeMap::new();
    if !attempts.is_empty() {
        fields.insert("attempts", serde_json::to_string(attempts)?);
    }
    if status == "interrupted" {
        fields.insert("error", UNKNOWN.into());
        if let Some(error) = error {
            fields.insert("cause", error.get().into());
        }
        if let Some(result) = result {
            fields.insert("result", result.get().into());
        }
    } else {
        fields.insert("result", result.map_or("null", RawValue::get).into());
        if let Some(error) = error {
            fields.insert("error", error.get().into());
        } else {
            fields.insert("truncated", truncated.to_string());
            if let Some(evidence) = evidence {
                fields.insert("evidence", evidence.get().into());
            }
        }
    }
    let fields = fields
        .into_iter()
        .map(|(key, value)| format!("\"{key}\":{value}"))
        .collect::<Vec<_>>();
    Ok(elysian_go_compat::escape_json_for_go(&format!(
        "{{{}}}",
        fields.join(",")
    )))
}
