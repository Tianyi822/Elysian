mod anthropic;
mod chat;
mod fingerprint;
mod responses;
mod stream;

use super::{
    ANTHROPIC_MESSAGES, CHAT_COMPLETIONS, DEEPSEEK, Problem, RESPONSES, ResolvedProfile, base_url,
    clean_text,
    transport::{self, BASE_RESPONSE_LIMIT, Transport},
    validate,
};
use base64::{Engine, engine::general_purpose::STANDARD};
use elysian_go_compat::json::{self, Json};
use reqwest::{Method, header};
use serde::{Deserialize, Deserializer, Serialize, de::DeserializeOwned};
use serde_json::value::RawValue;
use std::{collections::HashSet, time::Duration};
use tokio_util::sync::CancellationToken;

const MAX_REQUEST_BYTES: usize = 16 * 1024 * 1024;
const MAX_TOOLS: usize = 128;
const MAX_CALLS: usize = 64;

#[derive(Default)]
pub struct Request {
    pub messages: Vec<Message>,
    pub tools: Vec<Tool>,
    pub reasoning_level: String,
    pub max_tokens: i64,
    pub tool_choice: String,
    pub continuous: bool,
}

#[derive(Default)]
pub struct Message {
    pub reasoning: String,
    pub role: String,
    pub content: String,
    pub images: Vec<Image>,
    pub tool_calls: Vec<ToolCall>,
    pub tool_call_id: String,
}

pub struct Image {
    pub mime_type: String,
    pub data: Vec<u8>,
}

impl Image {
    fn data_url(&self) -> String {
        format!(
            "data:{};base64,{}",
            self.mime_type,
            STANDARD.encode(&self.data)
        )
    }
}

pub struct Tool {
    pub name: String,
    pub description: String,
    pub parameters: Box<RawValue>,
}

#[derive(Clone, Deserialize, Serialize)]
pub struct ToolCall {
    pub id: String,
    pub name: String,
    pub arguments: Box<RawValue>,
}

#[derive(Default, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", default)]
pub struct Usage {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub prompt_tokens: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub completion_tokens: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub total_tokens: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cached_tokens: Option<i64>,
}

#[derive(Default, Deserialize, Serialize)]
#[serde(default, rename_all = "camelCase")]
pub struct Response {
    pub content: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub reasoning: String,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub tool_calls: Vec<ToolCall>,
    pub finish_reason: String,
    pub usage: Usage,
}

type Emit<'a> = Option<&'a mut (dyn FnMut(&str) + Send)>;

/// Display callbacks never release tool intents. Only a validated Response carries calls.
#[derive(Default)]
pub struct Progress<'a> {
    pub reasoning: Emit<'a>,
    pub content: Emit<'a>,
}

impl Progress<'_> {
    pub(in crate::harness) fn reborrow(&mut self) -> Progress<'_> {
        Progress {
            reasoning: self.reasoning.as_mut().map(|emit| &mut **emit as _),
            content: self.content.as_mut().map(|emit| &mut **emit as _),
        }
    }

    fn streaming(&self) -> bool {
        self.reasoning.is_some() || self.content.is_some()
    }
    fn reasoning(&mut self, value: &str) {
        if let Some(emit) = self.reasoning.as_mut() {
            emit(value);
        }
    }
    fn content(&mut self, value: &str) {
        if let Some(emit) = self.content.as_mut() {
            emit(value);
        }
    }
}

#[derive(Clone, Default)]
pub struct CompletionClient {
    transport: Transport,
}

impl CompletionClient {
    pub async fn complete(
        &self,
        profile: &ResolvedProfile,
        request: &Request,
        progress: Progress<'_>,
        cancel: &CancellationToken,
    ) -> Result<Response, Problem> {
        tokio::select! {
            biased;
            _ = cancel.cancelled() => Err(Problem::new(499, "model-cancelled", "模型请求已取消")),
            result = self.generate(profile, request, progress) => result,
        }
    }

    async fn generate(
        &self,
        profile: &ResolvedProfile,
        request: &Request,
        mut progress: Progress<'_>,
    ) -> Result<Response, Problem> {
        let selected = &profile.profile;
        validate(selected, &profile.credential)?;
        let protocol = match selected.api_format.as_str() {
            CHAT_COMPLETIONS => Protocol::Chat,
            ANTHROPIC_MESSAGES => Protocol::Anthropic,
            RESPONSES => Protocol::Responses,
            _ => return Err(super::invalid("模型 API 格式无效")),
        };
        let names = validate_request(profile, request)?;
        let streaming = progress.streaming();
        let base = base_url(&selected.base_url);
        let (path, body) = match protocol {
            Protocol::Chat => (
                "/chat/completions",
                chat::encode(profile, request, streaming)?,
            ),
            Protocol::Anthropic => (
                if base.ends_with("/v1") {
                    "/messages"
                } else {
                    "/v1/messages"
                },
                anthropic::encode(profile, request, streaming, progress.reasoning.is_some())?,
            ),
            Protocol::Responses => (
                "/responses",
                responses::encode(profile, request, streaming, progress.reasoning.is_some())?,
            ),
        };
        let timeout = Duration::from_secs(if request.continuous { 1800 } else { 120 });
        let outbound = self
            .transport
            .request(
                Method::POST,
                &format!("{base}{path}"),
                &profile.credential,
                matches!(protocol, Protocol::Anthropic),
                timeout,
            )
            .await?
            .header(header::CONTENT_TYPE, "application/json")
            .header(
                header::ACCEPT,
                if streaming {
                    "text/event-stream, application/json"
                } else {
                    "application/json"
                },
            )
            .body(body);
        let remote = transport::send(outbound).await?;
        let limit = BASE_RESPONSE_LIMIT + request.max_tokens as usize * 512;
        let sse = streaming
            && remote
                .headers()
                .get(header::CONTENT_TYPE)
                .and_then(|value| value.to_str().ok())
                .is_some_and(|content_type| content_type.starts_with("text/event-stream"));
        let body = if sse {
            stream::collect(remote, protocol, limit, &mut progress).await?
        } else {
            transport::read(remote, limit).await?
        };
        let response = match protocol {
            Protocol::Chat => chat::decode(&body)?,
            Protocol::Anthropic => anthropic::decode(&body)?,
            Protocol::Responses => responses::decode(&body)?,
        };
        let response = validate_response(response, &names, &request.tool_choice)?;
        if streaming && !sse {
            progress.reasoning(&response.reasoning);
            progress.content(&response.content);
        }
        Ok(response)
    }
}

#[derive(Clone, Copy)]
enum Protocol {
    Chat,
    Anthropic,
    Responses,
}

#[derive(Default)]
struct PendingResponse {
    content: String,
    reasoning: String,
    tool_calls: Vec<PendingCall>,
    finish_reason: String,
    usage: Usage,
}

struct PendingCall {
    id: String,
    name: String,
    arguments: String,
}

fn validate_request<'a>(
    profile: &ResolvedProfile,
    request: &'a Request,
) -> Result<HashSet<&'a str>, Problem> {
    let capabilities = &profile.profile.capabilities;
    if !request.reasoning_level.is_empty()
        && !capabilities
            .reasoning_levels
            .contains(&request.reasoning_level)
    {
        return Err(Problem::new(
            400,
            "unsupported-reasoning-level",
            "当前模型不支持所选思考等级，请重新选择",
        ));
    }
    if !capabilities.text
        || (!request.tools.is_empty() && !capabilities.tools)
        || (!capabilities.image
            && request
                .messages
                .iter()
                .any(|message| !message.images.is_empty()))
    {
        return Err(Problem::new(
            400,
            "model-capability-unavailable",
            "所选模型不支持本次请求需要的能力",
        ));
    }
    if request.tools.len() > MAX_TOOLS {
        return Err(Problem::new(
            400,
            "model-tool-limit",
            "本次模型请求的工具目录超过 128 项，请在执行范围中减少工具后重试",
        ));
    }
    if request.messages.is_empty()
        || !(1..=profile.profile.output_tokens).contains(&request.max_tokens)
    {
        return Err(invalid_request());
    }
    let mut names = HashSet::new();
    for tool in &request.tools {
        if !function_name(&tool.name) || !names.insert(tool.name.as_str()) {
            return Err(invalid_request());
        }
        let Ok(Json::Object(schema)) = json::parse(tool.parameters.get().as_bytes()) else {
            return Err(invalid_request());
        };
        let mut object = false;
        for (_, kind) in schema
            .iter()
            .filter(|(key, _)| key.eq_ignore_ascii_case("type"))
        {
            match kind {
                Json::String(kind) => object = kind == "object",
                Json::Null => (),
                _ => return Err(invalid_request()),
            }
        }
        if !object {
            return Err(invalid_request());
        }
    }
    match request.tool_choice.as_str() {
        "" | "none" => (),
        "auto" | "required" if !names.is_empty() => (),
        name if names.contains(name) => (),
        _ => return Err(invalid_request()),
    }
    let mut seen = HashSet::new();
    let mut pending = HashSet::new();
    let incomplete = || {
        Problem::new(
            400,
            "incomplete-tool-history",
            "模型上下文包含未完成的工具调用",
        )
    };
    for message in &request.messages {
        if message.tool_calls.len() > MAX_CALLS {
            return Err(invalid_request());
        }
        if message.role != "tool" && !pending.is_empty() {
            return Err(incomplete());
        }
        let has_calls = !message.tool_calls.is_empty();
        let has_id = !message.tool_call_id.is_empty();
        let has_images = !message.images.is_empty();
        match message.role.as_str() {
            "system" if !has_calls && !has_id && !has_images => (),
            "user" if !has_calls && !has_id => {
                if message.images.iter().any(|image| {
                    !matches!(image.mime_type.as_str(), "image/jpeg" | "image/png")
                        || image.data.is_empty()
                }) {
                    return Err(invalid_request());
                }
            }
            "assistant" if !has_id && !has_images => {
                for call in &message.tool_calls {
                    if !valid_call_id(&call.id)
                        || !seen.insert(call.id.as_str())
                        || !function_name(&call.name)
                        || !matches!(
                            json::parse(call.arguments.get().as_bytes()),
                            Ok(Json::Object(_))
                        )
                    {
                        return Err(invalid_request());
                    }
                    pending.insert(call.id.as_str());
                }
            }
            "tool"
                if !has_calls && !has_images && pending.remove(message.tool_call_id.as_str()) => {}
            _ => return Err(invalid_request()),
        }
    }
    if !pending.is_empty() {
        return Err(incomplete());
    }
    Ok(names)
}

fn validate_response(
    draft: PendingResponse,
    names: &HashSet<&str>,
    choice: &str,
) -> Result<Response, Problem> {
    if draft.tool_calls.len() > MAX_CALLS {
        return Err(invalid_response());
    }
    match draft.finish_reason.as_str() {
        "stop" | "length" | "content_filter" if !draft.tool_calls.is_empty() => {
            return Err(response_problem(if draft.finish_reason == "length" {
                "model-tool-output-truncated"
            } else {
                "model-tool-choice-mismatch"
            }));
        }
        "stop" if !matches!(choice, "" | "auto" | "none") => {
            return Err(response_problem("model-tool-choice-mismatch"));
        }
        "stop" | "length" | "content_filter" => (),
        "tool_calls" if !draft.tool_calls.is_empty() && choice != "none" => (),
        "tool_calls" => return Err(response_problem("model-tool-choice-mismatch")),
        _ => return Err(response_problem("model-finish-reason-invalid")),
    }
    let mut seen = HashSet::new();
    let mut missing = Vec::new();
    let mut calls = Vec::with_capacity(draft.tool_calls.len());
    for call in draft.tool_calls {
        if !valid_call_id(&call.id) || !seen.insert(call.id.clone()) || !function_name(&call.name) {
            return Err(response_problem("model-tool-call-invalid"));
        }
        let Ok(value @ Json::Object(_)) = json::parse(call.arguments.as_bytes()) else {
            return Err(response_problem("model-tool-arguments-invalid"));
        };
        if !matches!(choice, "" | "auto" | "required") && choice != call.name {
            return Err(response_problem("model-tool-choice-mismatch"));
        }
        if !names.contains(call.name.as_str()) {
            missing.push(format!("{}:{}", call.name, fingerprint::arguments(&value)));
        }
        calls.push(ToolCall {
            id: call.id,
            name: call.name,
            arguments: RawValue::from_string(value.encode())
                .map_err(|_| response_problem("model-tool-arguments-invalid"))?,
        });
    }
    let usage = &draft.usage;
    if [
        usage.prompt_tokens,
        usage.completion_tokens,
        usage.total_tokens,
        usage.cached_tokens,
    ]
    .into_iter()
    .flatten()
    .any(|count| !(0..=10_000_000).contains(&count))
        || usage
            .cached_tokens
            .zip(usage.prompt_tokens)
            .is_some_and(|(cached, prompt)| cached > prompt)
    {
        return Err(response_problem("model-usage-invalid"));
    }
    if !missing.is_empty() {
        let mut error = response_problem("model-tool-not-loaded");
        missing.sort();
        error.correction_key = crate::tools::digest(missing.join("|").as_bytes());
        return Err(error);
    }
    Ok(Response {
        content: draft.content,
        reasoning: draft.reasoning,
        tool_calls: calls,
        finish_reason: draft.finish_reason,
        usage: draft.usage,
    })
}

fn function_name(name: &str) -> bool {
    (1..=64).contains(&name.len())
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
}

pub(crate) fn correction_fingerprint(calls: &[ToolCall]) -> String {
    let mut parts = Vec::with_capacity(calls.len());
    for call in calls {
        let Ok(value @ Json::Object(_)) = json::parse(call.arguments.get().as_bytes()) else {
            return String::new();
        };
        parts.push(format!("{}:{}", call.name, fingerprint::arguments(&value)));
    }
    parts.sort();
    crate::tools::digest(parts.join("|").as_bytes())
}

pub(crate) fn recovery_method(tool: &str, arguments: &RawValue) -> (String, String) {
    let Ok(value) = json::parse(arguments.get().as_bytes()) else {
        return (format!("{tool}|{tool}:"), tool.into());
    };
    let Json::Object(fields) = &value else {
        return (format!("{tool}|{tool}:"), tool.into());
    };
    let target = ["id", "name", "target"]
        .into_iter()
        .find_map(|name| {
            fields.iter().find_map(|(key, value)| match value {
                Json::String(value) if key == name && !value.is_empty() => Some(value.as_str()),
                _ => None,
            })
        })
        .unwrap_or(tool);
    (
        format!("{target}|{tool}:{}", fingerprint::arguments(&value)),
        target.into(),
    )
}

fn valid_call_id(id: &str) -> bool {
    clean_text(id, 200) && !id.chars().any(char::is_whitespace)
}

fn effort(level: &str) -> &str {
    if level == "disabled" { "none" } else { level }
}

fn deepseek_thinking(profile: &ResolvedProfile, request: &Request) -> bool {
    profile.profile.provider == DEEPSEEK
        && if request.reasoning_level.is_empty() {
            matches!(request.tool_choice.as_str(), "" | "auto" | "none")
        } else {
            effort(&request.reasoning_level) != "none"
        }
}

fn encode(body: &impl Serialize) -> Result<Vec<u8>, Problem> {
    let body = serde_json::to_vec(body);
    body.ok()
        .filter(|body| body.len() <= MAX_REQUEST_BYTES)
        .ok_or_else(|| Problem::new(413, "model-request-too-large", "模型请求超过允许的大小"))
}

fn parse<T: DeserializeOwned>(body: &[u8], invalid_fields: fn() -> Problem) -> Result<T, Problem> {
    let value = json::parse(body).map_err(|_| response_problem("model-response-json-invalid"))?;
    serde_json::from_str(&value.encode()).map_err(|_| invalid_fields())
}

fn null_default<'de, T: Default + Deserialize<'de>, D: Deserializer<'de>>(
    input: D,
) -> Result<T, D::Error> {
    Ok(Option::<T>::deserialize(input)?.unwrap_or_default())
}

fn invalid_request() -> Problem {
    Problem::new(
        400,
        "invalid-model-request",
        "模型请求的消息、工具或输出上限无效",
    )
}

fn invalid_response() -> Problem {
    Problem::new(
        502,
        "invalid-model-response",
        "模型响应不符合公开消息与函数调用协议",
    )
}

fn invalid_stream() -> Problem {
    response_problem("model-stream-invalid")
}

fn response_problem(code: &'static str) -> Problem {
    let message = match code {
        "model-tool-not-loaded" => {
            "模型调用了本次尚未加载的工具，本批操作均未执行；需要先搜索加载工具后重新提议"
        }
        "model-tool-arguments-invalid" => {
            "模型返回的工具参数不是完整且无重复键的 JSON 对象，本批操作均未执行"
        }
        "model-tool-call-invalid" => "模型返回的工具调用标识、名称或类型无效，本批操作均未执行",
        "model-tool-output-truncated" => "模型输出达到上限，工具调用未完整结束，本批操作均未执行",
        "model-tool-choice-mismatch" => {
            "模型返回的工具调用与本次调用要求或结束标记不一致，本批操作均未执行"
        }
        "model-finish-reason-invalid" => "模型响应的结束原因缺失或不受支持，未确认本次响应",
        "model-stream-incomplete" => "模型响应流未收到完整结束标记，本批操作均未执行",
        "model-stream-invalid" => "模型响应流的事件格式或顺序无效，本批操作均未执行",
        "model-response-json-invalid" => "模型响应包含无效 JSON 或重复字段，未确认本次响应",
        "model-usage-invalid" => "模型响应的用量字段无效，未确认本次响应",
        "model-resource-unavailable" => "模型服务因资源不足中止生成，请稍后重试",
        _ => return invalid_response(),
    };
    Problem::new(502, code, message)
}
