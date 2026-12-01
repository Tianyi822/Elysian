use super::{
    DEEPSEEK, PendingCall, PendingResponse, Problem, Request, ResolvedProfile, Usage, effort,
    invalid_response, null_default, parse,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json, value::RawValue};

#[derive(Serialize)]
struct WireRequest<'a> {
    model: &'a str,
    input: Vec<Value>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    tools: Vec<WireTool<'a>>,
    max_output_tokens: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    tool_choice: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    reasoning: Option<Value>,
    store: bool,
    stream: bool,
}

#[derive(Serialize)]
struct WireTool<'a> {
    #[serde(rename = "type")]
    kind: &'static str,
    name: &'a str,
    #[serde(skip_serializing_if = "str::is_empty")]
    description: &'a str,
    parameters: &'a RawValue,
    strict: bool,
}

pub(super) fn encode(
    profile: &ResolvedProfile,
    request: &Request,
    stream: bool,
    show_reasoning: bool,
) -> Result<Vec<u8>, Problem> {
    let mut input = Vec::new();
    for message in &request.messages {
        if message.role == "tool" {
            input.push(json!({"type":"function_call_output","call_id":message.tool_call_id,"output":message.content}));
            continue;
        }
        if !message.content.is_empty() || message.tool_calls.is_empty() {
            let mut item = json!({"type":"message","role":message.role});
            if !message.images.is_empty() {
                let mut parts = Vec::new();
                if !message.content.is_empty() {
                    parts.push(json!({"type":"input_text","text":message.content}));
                }
                parts.extend(
                    message
                        .images
                        .iter()
                        .map(|image| json!({"type":"input_image","image_url":image.data_url()})),
                );
                item["content"] = json!(parts);
            } else if !message.content.is_empty() {
                item["content"] = json!(message.content);
            }
            input.push(item);
        }
        input.extend(message.tool_calls.iter().map(|call| json!({"type":"function_call","call_id":call.id,"name":call.name,"arguments":call.arguments.get()})));
    }
    let explicit_effort = effort(&request.reasoning_level);
    let reasoning = if !explicit_effort.is_empty() {
        let mut value = json!({"effort":explicit_effort});
        if show_reasoning && explicit_effort != "none" {
            value["summary"] = json!("auto");
        }
        Some(value)
    } else if show_reasoning && !profile.profile.capabilities.reasoning_levels.is_empty() {
        Some(json!({"summary":"auto"}))
    } else if profile.profile.provider == DEEPSEEK {
        Some(json!({"effort":"none"}))
    } else {
        None
    };
    super::encode(&WireRequest {
        model: &profile.profile.model,
        input,
        max_output_tokens: request.max_tokens,
        tools: request
            .tools
            .iter()
            .map(|tool| WireTool {
                kind: "function",
                name: &tool.name,
                description: &tool.description,
                parameters: &tool.parameters,
                strict: false,
            })
            .collect(),
        reasoning,
        tool_choice: match request.tool_choice.as_str() {
            "" => None,
            choice @ ("auto" | "none" | "required") => Some(json!(choice)),
            name => Some(json!({"type":"function","name":name})),
        },
        store: false,
        stream,
    })
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct WireResponse {
    #[serde(deserialize_with = "null_default")]
    object: String,
    #[serde(deserialize_with = "null_default")]
    status: String,
    error: Option<Box<RawValue>>,
    incomplete_details: Option<Incomplete>,
    #[serde(deserialize_with = "null_default")]
    output: Vec<Item>,
    usage: Option<WireUsage>,
}

#[derive(Deserialize)]
struct Incomplete {
    #[serde(default, deserialize_with = "null_default")]
    reason: String,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct Item {
    #[serde(rename = "type", deserialize_with = "null_default")]
    kind: String,
    #[serde(deserialize_with = "null_default")]
    role: String,
    #[serde(deserialize_with = "null_default")]
    status: String,
    #[serde(deserialize_with = "null_default")]
    call_id: String,
    #[serde(deserialize_with = "null_default")]
    name: String,
    #[serde(deserialize_with = "null_default")]
    arguments: String,
    #[serde(deserialize_with = "null_default")]
    summary: Vec<Part>,
    #[serde(deserialize_with = "null_default")]
    content: Vec<Part>,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct Part {
    #[serde(rename = "type", deserialize_with = "null_default")]
    kind: String,
    #[serde(deserialize_with = "null_default")]
    text: String,
    #[serde(deserialize_with = "null_default")]
    refusal: String,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct WireUsage {
    input_tokens: Option<i64>,
    output_tokens: Option<i64>,
    total_tokens: Option<i64>,
    input_tokens_details: Option<InputDetails>,
}

#[derive(Deserialize)]
struct InputDetails {
    cached_tokens: Option<i64>,
}

pub(super) fn decode(body: &[u8]) -> Result<PendingResponse, Problem> {
    let wire: WireResponse = parse(body, invalid_response)?;
    if wire.object != "response" || wire.error.is_some() {
        return Err(invalid_response());
    }
    let mut result = PendingResponse {
        finish_reason: "stop".into(),
        ..Default::default()
    };
    for item in wire.output {
        match item.kind.as_str() {
            "reasoning" => {
                for part in item
                    .summary
                    .into_iter()
                    .filter(|part| part.kind == "summary_text")
                {
                    if !result.reasoning.is_empty() {
                        result.reasoning.push('\n');
                    }
                    result.reasoning.push_str(&part.text);
                }
            }
            "message"
                if item.role == "assistant"
                    && matches!(item.status.as_str(), "" | "completed" | "incomplete") =>
            {
                for block in item.content {
                    match block.kind.as_str() {
                        "output_text" => result.content.push_str(&block.text),
                        "refusal" => {
                            result.finish_reason = "content_filter".into();
                            result.content.push_str(&block.refusal);
                        }
                        _ => return Err(invalid_response()),
                    }
                }
            }
            "function_call" if matches!(item.status.as_str(), "" | "completed") => {
                result.tool_calls.push(PendingCall {
                    id: item.call_id,
                    name: item.name,
                    arguments: item.arguments,
                })
            }
            _ => return Err(invalid_response()),
        }
    }
    match wire.status.as_str() {
        "completed" if result.tool_calls.is_empty() => (),
        "completed" if result.finish_reason != "content_filter" => {
            result.finish_reason = "tool_calls".into();
        }
        "incomplete" => {
            let details = wire.incomplete_details.ok_or_else(invalid_response)?;
            result.finish_reason = match details.reason.as_str() {
                "max_output_tokens" => "length".into(),
                "content_filter" => "content_filter".into(),
                _ => return Err(invalid_response()),
            };
        }
        _ => return Err(invalid_response()),
    }
    if let Some(usage) = wire.usage {
        result.usage = Usage {
            prompt_tokens: usage.input_tokens,
            completion_tokens: usage.output_tokens,
            total_tokens: usage.total_tokens,
            cached_tokens: usage
                .input_tokens_details
                .and_then(|details| details.cached_tokens),
        };
    }
    Ok(result)
}
