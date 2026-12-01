use super::{
    MAX_CALLS, PendingCall, PendingResponse, Problem, Request, ResolvedProfile, Usage,
    deepseek_thinking, effort, invalid_response, null_default, parse, response_problem,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json, value::RawValue};

#[derive(Serialize)]
struct WireRequest<'a> {
    model: &'a str,
    messages: Vec<WireMessage<'a>>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    tools: Vec<WireTool<'a>>,
    max_tokens: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    tool_choice: Option<Value>,
    #[serde(skip_serializing_if = "str::is_empty")]
    reasoning_effort: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    thinking: Option<Value>,
    stream: bool,
}

#[derive(Serialize)]
struct WireMessage<'a> {
    role: &'a str,
    content: Value,
    #[serde(skip_serializing_if = "Option::is_none")]
    reasoning_content: Option<&'a str>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    tool_calls: Vec<Call>,
    #[serde(skip_serializing_if = "str::is_empty")]
    tool_call_id: &'a str,
}

#[derive(Serialize)]
struct WireTool<'a> {
    #[serde(rename = "type")]
    kind: &'static str,
    function: FunctionDefinition<'a>,
}

#[derive(Serialize)]
struct FunctionDefinition<'a> {
    name: &'a str,
    #[serde(skip_serializing_if = "str::is_empty")]
    description: &'a str,
    parameters: &'a RawValue,
}

#[derive(Default, Deserialize, Serialize)]
#[serde(default)]
pub(super) struct Call {
    #[serde(deserialize_with = "null_default")]
    pub id: String,
    #[serde(rename = "type", deserialize_with = "null_default")]
    pub kind: String,
    #[serde(deserialize_with = "null_default")]
    pub function: Function,
}

#[derive(Default, Deserialize, Serialize)]
#[serde(default)]
pub(super) struct Function {
    #[serde(deserialize_with = "null_default")]
    pub name: String,
    #[serde(deserialize_with = "null_default")]
    pub arguments: String,
}

pub(super) fn encode(
    profile: &ResolvedProfile,
    request: &Request,
    stream: bool,
) -> Result<Vec<u8>, Problem> {
    let deepseek = profile.profile.provider == super::DEEPSEEK;
    let thinking = deepseek_thinking(profile, request);
    let wire = WireRequest {
        model: &profile.profile.model,
        messages: request
            .messages
            .iter()
            .map(|message| {
                let content = if message.images.is_empty() {
                    json!(message.content)
                } else {
                    let mut parts = Vec::new();
                    if !message.content.is_empty() {
                        parts.push(json!({"type":"text","text":message.content}));
                    }
                    parts.extend(message.images.iter().map(
                        |image| json!({"type":"image_url","image_url":{"url":image.data_url()}}),
                    ));
                    json!(parts)
                };
                WireMessage {
                    role: &message.role,
                    content,
                    reasoning_content: (thinking
                        && message.role == "assistant"
                        && !message.tool_calls.is_empty())
                    .then_some(&message.reasoning),
                    tool_calls: message
                        .tool_calls
                        .iter()
                        .map(|call| Call {
                            id: call.id.clone(),
                            kind: "function".into(),
                            function: Function {
                                name: call.name.clone(),
                                arguments: call.arguments.get().into(),
                            },
                        })
                        .collect(),
                    tool_call_id: &message.tool_call_id,
                }
            })
            .collect(),
        tools: request
            .tools
            .iter()
            .map(|tool| WireTool {
                kind: "function",
                function: FunctionDefinition {
                    name: &tool.name,
                    description: &tool.description,
                    parameters: &tool.parameters,
                },
            })
            .collect(),
        max_tokens: request.max_tokens,
        tool_choice: match request.tool_choice.as_str() {
            "" => None,
            choice @ ("auto" | "none" | "required") => Some(json!(choice)),
            name => Some(json!({"type":"function","function":{"name":name}})),
        },
        reasoning_effort: if deepseek && !thinking {
            ""
        } else {
            effort(&request.reasoning_level)
        },
        thinking: deepseek.then(|| json!({"type": if thinking { "enabled" } else { "disabled" }})),
        stream,
    };
    super::encode(&wire)
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct WireResponse {
    #[serde(deserialize_with = "null_default")]
    choices: Vec<Choice>,
    usage: Option<WireUsage>,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct Choice {
    #[serde(deserialize_with = "null_default")]
    index: i64,
    #[serde(deserialize_with = "null_default")]
    message: Answer,
    #[serde(deserialize_with = "null_default")]
    finish_reason: String,
}

#[derive(Default, Deserialize, Serialize)]
#[serde(default)]
pub(super) struct Answer {
    #[serde(deserialize_with = "null_default")]
    pub role: String,
    #[serde(deserialize_with = "null_default")]
    pub content: String,
    #[serde(deserialize_with = "null_default")]
    pub reasoning_content: String,
    #[serde(deserialize_with = "null_default")]
    pub tool_calls: Vec<Call>,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct WireUsage {
    prompt_tokens: Option<i64>,
    completion_tokens: Option<i64>,
    total_tokens: Option<i64>,
    prompt_tokens_details: Option<PromptDetails>,
    prompt_cache_hit_tokens: Option<i64>,
}

#[derive(Deserialize)]
struct PromptDetails {
    cached_tokens: Option<i64>,
}

pub(super) fn decode(body: &[u8]) -> Result<PendingResponse, Problem> {
    let wire: WireResponse = parse(body, invalid_response)?;
    let [choice] = wire.choices.try_into().map_err(|_| invalid_response())?;
    let message = choice.message;
    if choice.index != 0 || message.role != "assistant" || message.tool_calls.len() > MAX_CALLS {
        return Err(invalid_response());
    }
    let finish_reason = match choice.finish_reason.as_str() {
        "sensitive" => "content_filter".into(),
        "network_error" => {
            return Err(Problem::new(
                502,
                "model-inference-failed",
                "模型推理异常，请重试",
            ));
        }
        "model_context_window_exceeded" => {
            return Err(Problem::new(
                502,
                "model-context-exceeded",
                "请求超出模型上下文窗口",
            ));
        }
        "insufficient_system_resource" => {
            return Err(response_problem("model-resource-unavailable"));
        }
        _ => choice.finish_reason,
    };
    let calls = message
        .tool_calls
        .into_iter()
        .map(|call| {
            if call.kind != "function" {
                return Err(response_problem("model-tool-call-invalid"));
            }
            Ok(PendingCall {
                id: call.id,
                name: call.function.name,
                arguments: call.function.arguments,
            })
        })
        .collect::<Result<_, _>>()?;
    let usage = wire.usage.map_or_else(Usage::default, |usage| Usage {
        prompt_tokens: usage.prompt_tokens,
        completion_tokens: usage.completion_tokens,
        total_tokens: usage.total_tokens,
        cached_tokens: usage
            .prompt_tokens_details
            .and_then(|details| details.cached_tokens)
            .or(usage.prompt_cache_hit_tokens),
    });
    Ok(PendingResponse {
        content: message.content,
        reasoning: message.reasoning_content,
        tool_calls: calls,
        finish_reason,
        usage,
    })
}
