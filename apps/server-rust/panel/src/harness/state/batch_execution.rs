use super::{
    batch::{BatchInput, BatchLimits, BatchStep},
    number_cursor,
    report::terminal_call_content,
};
use elysian_go_compat::escape_json_for_go;
use serde::{Deserialize, Serialize};
use serde_json::{Value, value::RawValue};
use std::{io, time::Duration};

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BatchRun {
    pub id: String,
    pub task_id: String,
    pub status: String,
    pub limits: BatchLimits,
    last_seq: String,
    #[serde(default)]
    pub cancel_requested_at: String,
    #[serde(default)]
    pub usage: Usage,
    #[serde(default)]
    pub active_milliseconds: u64,
}

#[derive(Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct Usage {
    pub calls: usize,
    pub result_bytes: usize,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BatchTask {
    id: String,
    kind: String,
    driver_version: String,
    steps: Vec<BatchStep>,
}

pub struct BatchSnapshot {
    pub run: BatchRun,
    task: BatchTask,
}

impl BatchSnapshot {
    pub(crate) fn decode(run: &str, task: &str) -> io::Result<Self> {
        let run: BatchRun = serde_json::from_str(run)?;
        let task: BatchTask = serde_json::from_str(task)?;
        if task.id != run.task_id {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "批处理任务身份不符",
            ));
        }
        Ok(Self { run, task })
    }

    pub(crate) fn into_worker_steps(
        self,
    ) -> io::Result<(BatchRun, Vec<elysian_agent_worker::protocol::Step>)> {
        if self.task.kind != "tool-batch" || self.task.driver_version != "v1" {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "任务驱动版本不可用",
            ));
        }
        let mut input = BatchInput {
            request_id: String::new(),
            kind: self.task.kind,
            steps: self.task.steps,
        };
        if input.steps.is_empty() || input.steps.len() > self.run.limits.max_steps {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "任务步骤数必须在允许范围内",
            ));
        }
        input.validate_tools()?;
        let steps = input
            .steps
            .drain(..)
            .map(|step| {
                Ok(elysian_agent_worker::protocol::Step {
                    tool: step.tool,
                    args: Some(RawValue::from_string("{}".into())?),
                })
            })
            .collect::<io::Result<_>>()?;
        Ok((self.run, steps))
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct Failure {
    pub code: String,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub evidence: Option<Box<ExecutionEvidence>>,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(default)]
pub struct ExecutionEvidence {
    #[serde(skip_serializing_if = "String::is_empty")]
    pub execution: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub changes: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub recovery: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub stage: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub suggestion: String,
}

impl Failure {
    pub(crate) fn new(code: &str, message: &str) -> Self {
        Self {
            code: code.into(),
            message: message.into(),
            evidence: None,
        }
    }

    pub(crate) fn not_dispatched(mut self) -> Self {
        self.evidence = Some(Box::new(ExecutionEvidence {
            execution: "not-started".into(),
            changes: "none".into(),
            recovery: "correct".into(),
            stage: "preflight".into(),
            suggestion: "根据具体原因修正参数，必要时重新读取状态；变更参数后重新审批".into(),
        }));
        self
    }
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BatchCall {
    #[serde(default, skip_serializing_if = "String::is_empty")]
    model_content: String,
    pub id: String,
    pub run_id: String,
    pub tool: String,
    pub status: String,
    pub started_at: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    ended_at: String,
    pub step_index: usize,
    args: Box<RawValue>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result: Option<Box<RawValue>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<Failure>,
    pub truncated: bool,
}

impl BatchCall {
    pub(crate) fn started(
        id: String,
        run_id: String,
        tool: String,
        index: usize,
        at: &str,
    ) -> io::Result<Self> {
        Ok(Self {
            id,
            run_id,
            tool,
            status: "running".into(),
            started_at: at.into(),
            step_index: index,
            args: RawValue::from_string("{}".into())?,
            model_content: String::new(),
            ended_at: String::new(),
            result: None,
            error: None,
            truncated: false,
        })
    }

    pub(crate) fn complete(
        &mut self,
        status: &str,
        value: Option<Box<RawValue>>,
        truncated: bool,
        error: Option<Failure>,
        at: &str,
    ) -> io::Result<()> {
        self.status = status.into();
        self.result = value;
        self.truncated = truncated;
        self.error = error;
        self.ended_at = at.into();
        let encoded_error = self
            .error
            .as_ref()
            .map(serde_json::value::to_raw_value)
            .transpose()?;
        self.model_content = terminal_call_content(
            status,
            &[],
            self.result.as_deref(),
            encoded_error.as_deref(),
            None,
            truncated,
        )?;
        Ok(())
    }

    pub fn document(&self) -> io::Result<String> {
        Ok(escape_json_for_go(&serde_json::to_string(self)?))
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Event<'a> {
    run_id: &'a str,
    seq: String,
    r#type: &'a str,
    at: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    call_id: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    step_index: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    data: Option<&'a Value>,
}

pub struct BatchEvent {
    pub run_id: String,
    pub sequence: i64,
    pub document: String,
    pub changes: Value,
}

impl BatchRun {
    pub(crate) fn event(
        &self,
        kind: &str,
        at: &str,
        call: Option<&BatchCall>,
        data: Option<Value>,
        mut changes: Value,
    ) -> io::Result<BatchEvent> {
        let sequence = number_cursor(&self.last_seq)?
            .checked_add(1)
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "运行事件序号已达到上限"))?;
        let seq = sequence.to_string();
        changes["lastSeq"] = seq.clone().into();
        let document = escape_json_for_go(&serde_json::to_string(&Event {
            run_id: &self.id,
            seq,
            r#type: kind,
            at,
            call_id: call.map(|c| c.id.as_str()),
            step_index: call.map(|c| c.step_index),
            data: data.as_ref(),
        })?);
        Ok(BatchEvent {
            run_id: self.id.clone(),
            sequence,
            document,
            changes,
        })
    }

    pub(crate) fn finished(
        &self,
        status: &str,
        reason: &str,
        error: Option<Failure>,
        elapsed: Duration,
        at: &str,
    ) -> io::Result<BatchEvent> {
        let elapsed = u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX);
        let changes = serde_json::json!({"status":status,"endedAt":at,"endReason":reason,"error":error,"wait":null,"task":null,"continuation":null});
        let mut changes = changes;
        let active = self.active_milliseconds.saturating_add(elapsed);
        if active > 0 {
            changes["activeMilliseconds"] = active.into();
        }
        self.event(
            &format!("run/{status}"),
            at,
            None,
            error.map(serde_json::to_value).transpose()?,
            changes,
        )
    }
}

/// Preserve JSON number spellings and cap array results at complete element boundaries.
pub(crate) fn project(raw: &RawValue, max: usize) -> Result<(Box<RawValue>, bool), Failure> {
    let compact = elysian_go_compat::compact_json_for_go(raw.get());
    let invalid = || Failure::new("invalid-result", "工具返回了无效的 JSON 结果");
    if compact.starts_with('[') {
        let mut output = String::from("[");
        let elements: Vec<Box<RawValue>> = serde_json::from_str(&compact).map_err(|_| invalid())?;
        let mut accepted = 0;
        for element in &elements {
            let comma = usize::from(accepted != 0);
            if accepted == 200
                || output
                    .len()
                    .saturating_add(comma)
                    .saturating_add(element.get().len())
                    .saturating_add(1)
                    > max
            {
                break;
            }
            if comma != 0 {
                output.push(',');
            }
            output.push_str(element.get());
            accepted += 1;
        }
        output.push(']');
        return RawValue::from_string(output)
            .map(|raw| (raw, accepted != elements.len()))
            .map_err(|_| invalid());
    }
    if compact.len() > max {
        return Err(Failure::new(
            "result-too-large",
            &format!("工具结果超过 {max} 字节限制"),
        ));
    }
    RawValue::from_string(compact)
        .map(|raw| (raw, false))
        .map_err(|_| invalid())
}
