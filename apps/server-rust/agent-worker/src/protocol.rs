use crate::json::{self, Json};
use serde::{Serialize, de::DeserializeOwned};
use serde_json::value::RawValue;
use std::collections::HashSet;
use std::io::{BufRead, Write};

pub const MAX_FRAME_BYTES: usize = 512 * 1024;
const MAX_STEPS: usize = 256;

#[derive(Clone, Debug, Default, Serialize)]
pub struct Step {
    pub tool: String,
    pub args: Option<Box<RawValue>>,
}

#[derive(Clone, Debug, Default, Serialize)]
pub struct ToolCall {
    pub id: String,
    pub name: String,
    pub args: Option<Box<RawValue>>,
}

#[derive(Clone, Debug)]
pub struct ModelResponse {
    pub id: String,
    pub tool_calls: Vec<ToolCall>,
    pub final_result: bool,
    pub start_index: i64,
}

#[derive(Default)]
pub(crate) struct ResponseIds {
    responses: HashSet<String>,
    calls: HashSet<String>,
}

impl ResponseIds {
    pub(crate) fn accept(&mut self, mut response: ModelResponse) -> Result<ModelResponse, String> {
        if response.start_index < 0
            || (!response.final_result
                && response.start_index as usize >= response.tool_calls.len())
            || (response.final_result && response.start_index != 0)
        {
            return Err("模型恢复位置无效".into());
        }
        if !identifier(&response.id) || self.responses.contains(&response.id) {
            return Err("模型响应编号无效或重复".into());
        }
        if response.final_result != response.tool_calls.is_empty() {
            return Err("模型响应必须提供工具调用或最终结果标记".into());
        }
        let mut local = HashSet::new();
        let mut steps = Vec::with_capacity(response.tool_calls.len());
        for call in &response.tool_calls {
            if !identifier(&call.id)
                || self.calls.contains(&call.id)
                || !local.insert(call.id.clone())
            {
                return Err("模型工具调用编号无效或重复".into());
            }
            steps.push(Step {
                tool: call.name.clone(),
                args: call.args.clone(),
            });
        }
        for (call, step) in response.tool_calls.iter_mut().zip(copy_steps(&steps)?) {
            call.args = step.args;
        }
        self.responses.insert(response.id.clone());
        self.calls.extend(local);
        Ok(response)
    }
}

#[derive(Clone, Debug, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Frame {
    #[serde(skip_serializing_if = "zero")]
    pub start_index: i64,
    pub version: i64,
    pub generation: String,
    #[serde(rename = "type")]
    pub kind: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub run_id: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub request_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub index: Option<i64>,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub tool: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub args: Option<Box<RawValue>>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub steps: Vec<Step>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub value: Option<Box<RawValue>>,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub error: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub status: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub driver: String,
    #[serde(skip_serializing_if = "zero")]
    pub driver_version: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub operation: Option<i64>,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub response_id: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub call_id: String,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub tool_calls: Vec<ToolCall>,
    #[serde(rename = "final", skip_serializing_if = "is_false")]
    pub final_result: bool,
}
fn zero(n: &i64) -> bool {
    *n == 0
}
fn is_false(value: &bool) -> bool {
    !value
}

pub fn identifier(text: &str) -> bool {
    !text.is_empty()
        && text.len() <= 128
        && text
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || c == b'_' || c == b'-')
}

fn field_name(name: &str) -> String {
    name.replace('ſ', "s")
        .replace('K', "k")
        .to_ascii_lowercase()
}
fn type_error(value: &Json, path: &str, target: &str) -> String {
    let source = match value {
        Json::Array(_) => "array".into(),
        Json::Object(_) => "object".into(),
        Json::String(_) => "string".into(),
        Json::Scalar(text) if text == "true" || text == "false" => "bool".into(),
        Json::Scalar(text) if target == "int" => format!("number {text}"),
        Json::Scalar(_) => "number".into(),
        Json::Null => "null".into(),
    };
    let destination = if path.is_empty() {
        format!("Go value of type {target}")
    } else if target.starts_with("worker.") {
        format!("{path} of type {target}")
    } else {
        format!("Go struct field {path} of type {target}")
    };
    format!("工作进程消息格式无效：json: cannot unmarshal {source} into {destination}")
}
fn scalar<T: DeserializeOwned>(
    target: &mut T,
    value: &Json,
    path: &str,
    kind: &str,
) -> Result<(), String> {
    if !value.is_null() {
        *target =
            serde_json::from_str(&value.encode()).map_err(|_| type_error(value, path, kind))?;
    }
    Ok(())
}
fn optional_integer(value: &Json, path: &str) -> Result<Option<i64>, String> {
    let mut result = None;
    scalar(&mut result, value, path, "int")?;
    Ok(result)
}
fn raw(value: &Json) -> Box<RawValue> {
    RawValue::from_string(value.encode()).expect("已解析的 JSON")
}
fn object<'a>(value: &'a Json, path: &str, kind: &str) -> Result<&'a [(String, Json)], String> {
    match value {
        Json::Null => Ok(&[]),
        Json::Object(entries) => Ok(entries),
        _ => Err(type_error(value, path, kind)),
    }
}
fn array<T>(
    value: &Json,
    decode: impl Fn(&Json, &str) -> Result<T, String>,
    path: &str,
    kind: &str,
) -> Result<Vec<T>, String> {
    match value {
        Json::Null => Ok(Vec::new()),
        Json::Array(values) => values
            .iter()
            .enumerate()
            .map(|(index, value)| decode(value, &format!("{path}.{index}")))
            .collect(),
        _ => Err(type_error(value, path, kind)),
    }
}
fn unknown(name: &str) -> String {
    format!(
        "工作进程消息格式无效：json: unknown field {}",
        json::quote(name)
    )
}

impl Step {
    fn decode(value: &Json, path: &str) -> Result<Self, String> {
        let mut step = Self::default();
        for (name, value) in object(value, path, "worker.Step")? {
            match field_name(name).as_str() {
                "tool" => scalar(&mut step.tool, value, &format!("{path}.tool"), "string")?,
                "args" => step.args = Some(raw(value)),
                _ => return Err(unknown(name)),
            }
        }
        Ok(step)
    }
}
impl ToolCall {
    fn decode(value: &Json, path: &str) -> Result<Self, String> {
        let mut call = Self::default();
        for (name, value) in object(value, path, "worker.AgentToolCall")? {
            match field_name(name).as_str() {
                "id" => scalar(&mut call.id, value, &format!("{path}.id"), "string")?,
                "name" => scalar(&mut call.name, value, &format!("{path}.name"), "string")?,
                "args" => call.args = Some(raw(value)),
                _ => return Err(unknown(name)),
            }
        }
        Ok(call)
    }
}

impl Frame {
    pub(crate) fn decode_for_parent(bytes: &[u8]) -> Result<Self, String> {
        let mut frame = Self::decode(bytes)?;
        if frame.args.is_some() {
            frame.args = json::raw_field(bytes, |name| field_name(name) == "args")?;
        }
        Ok(frame)
    }

    pub fn decode(bytes: &[u8]) -> Result<Self, String> {
        let value = json::parse(bytes)?;
        let mut frame = Self::default();
        for (name, value) in object(&value, "", "worker.frame")? {
            match field_name(name).as_str() {
                "version" => scalar(&mut frame.version, value, "frame.version", "int")?,
                "generation" => scalar(&mut frame.generation, value, "frame.generation", "string")?,
                "type" => scalar(&mut frame.kind, value, "frame.type", "string")?,
                "runid" => scalar(&mut frame.run_id, value, "frame.runId", "string")?,
                "requestid" => scalar(&mut frame.request_id, value, "frame.requestId", "string")?,
                "index" => frame.index = optional_integer(value, "frame.index")?,
                "tool" => scalar(&mut frame.tool, value, "frame.tool", "string")?,
                "args" => frame.args = Some(raw(value)),
                "steps" => {
                    frame.steps = array(value, Step::decode, "frame.steps", "[]worker.Step")?
                }
                "value" => frame.value = Some(raw(value)),
                "error" => scalar(&mut frame.error, value, "frame.error", "string")?,
                "status" => scalar(&mut frame.status, value, "frame.status", "string")?,
                "driver" => scalar(&mut frame.driver, value, "frame.driver", "string")?,
                "driverversion" => scalar(
                    &mut frame.driver_version,
                    value,
                    "frame.driverVersion",
                    "int",
                )?,
                "operation" => frame.operation = optional_integer(value, "frame.operation")?,
                "responseid" => {
                    scalar(&mut frame.response_id, value, "frame.responseId", "string")?
                }
                "callid" => scalar(&mut frame.call_id, value, "frame.callId", "string")?,
                "toolcalls" => {
                    frame.tool_calls = array(
                        value,
                        ToolCall::decode,
                        "frame.toolCalls",
                        "[]worker.AgentToolCall",
                    )?
                }
                "final" => scalar(&mut frame.final_result, value, "frame.final", "bool")?,
                "startindex" => scalar(&mut frame.start_index, value, "frame.startIndex", "int")?,
                _ => return Err(unknown(name)),
            }
        }
        Ok(frame)
    }
    pub fn new(generation: &str, kind: &str) -> Self {
        Self {
            version: 1,
            generation: generation.into(),
            kind: kind.into(),
            ..Self::default()
        }
    }
    pub fn for_run(&self, kind: &str) -> Self {
        Self {
            run_id: self.run_id.clone(),
            request_id: self.request_id.clone(),
            ..Self::new(&self.generation, kind)
        }
    }
    pub fn basic(&self, generation: &str) -> Result<(), String> {
        if self.version != 1 || self.generation != generation {
            return Err("工作进程协议版本或激活代不匹配".into());
        }
        Ok(())
    }
    pub fn no_agent_fields(&self) -> bool {
        self.operation.is_none()
            && self.response_id.is_empty()
            && self.call_id.is_empty()
            && self.tool_calls.is_empty()
            && !self.final_result
            && self.start_index == 0
    }
    pub fn run_only(&self) -> bool {
        self.index.is_none()
            && self.tool.is_empty()
            && self.args.is_none()
            && self.steps.is_empty()
            && self.value.is_none()
            && self.error.is_empty()
            && self.driver.is_empty()
            && self.driver_version == 0
            && self.no_agent_fields()
    }
    pub fn control_only(&self) -> bool {
        self.run_id.is_empty()
            && self.request_id.is_empty()
            && self.status.is_empty()
            && self.run_only()
    }
}

pub fn copy_steps(steps: &[Step]) -> Result<Vec<Step>, String> {
    if steps.len() > MAX_STEPS {
        return Err("任务步骤不得超过 256 条".into());
    }
    steps
        .iter()
        .enumerate()
        .map(|(index, step)| {
            if step.tool.is_empty()
                || step.tool.len() > 64
                || !step
                    .tool
                    .bytes()
                    .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'_')
            {
                return Err(format!("第 {} 步工具名称无效", index + 1));
            }
            let args = step.args.as_ref().map_or("{}", |value| value.get());
            if !args.trim_start().starts_with('{') {
                return Err(format!("第 {} 步工具参数必须是 JSON 对象", index + 1));
            }
            let value = json::parse(args.as_bytes())
                .map_err(|error| format!("第 {} 步工具参数无效：{}", index + 1, error))?;
            Ok(Step {
                tool: step.tool.clone(),
                args: Some(raw(&value)),
            })
        })
        .collect()
}

pub fn read_frame(input: &mut impl BufRead) -> Result<Option<Frame>, String> {
    let mut line = Vec::new();
    loop {
        let buffer = input.fill_buf().map_err(|error| error.to_string())?;
        if buffer.is_empty() {
            return if line.is_empty() {
                Ok(None)
            } else {
                Err("工作进程消息缺少换行结尾".into())
            };
        }
        let (count, complete) = append_frame_chunk(&mut line, buffer)?;
        input.consume(count);
        if complete {
            return Frame::decode(&line).map(Some);
        }
    }
}

pub(crate) fn append_frame_chunk(
    line: &mut Vec<u8>,
    buffer: &[u8],
) -> Result<(usize, bool), String> {
    let end = buffer.iter().position(|byte| *byte == b'\n');
    let count = end.map_or(buffer.len(), |index| index + 1);
    if line.len() + count > MAX_FRAME_BYTES + 1 {
        return Err("工作进程消息超过 512 KiB".into());
    }
    line.extend_from_slice(&buffer[..count]);
    Ok((count, end.is_some()))
}

pub fn encode_frame(frame: &Frame) -> Result<Vec<u8>, String> {
    let encoded =
        serde_json::to_string(frame).map_err(|error| format!("编码工作进程消息失败：{error}"))?;
    let mut data = elysian_go_compat::escape_json_for_go(&encoded).into_bytes();
    if data.len() > MAX_FRAME_BYTES {
        return Err("工作进程消息超过 512 KiB".into());
    }
    data.push(b'\n');
    Ok(data)
}

pub fn write_frame(output: &mut impl Write, frame: &Frame) -> Result<(), String> {
    output
        .write_all(&encode_frame(frame)?)
        .and_then(|()| output.flush())
        .map_err(|error| error.to_string())
}
