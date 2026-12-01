use super::{
    DEEPSEEK, PendingCall, PendingResponse, Problem, Request, ResolvedProfile, deepseek_thinking,
    effort, invalid_request, invalid_response, null_default, parse, response_problem,
};
use base64::{Engine, engine::general_purpose::STANDARD};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json, value::RawValue};

#[derive(Serialize)]
struct WireRequest<'a> {
    model: &'a str,
    max_tokens: i64,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    system: Vec<Block>,
    messages: Vec<WireMessage<'a>>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    tools: Vec<WireTool<'a>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    tool_choice: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    thinking: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    output_config: Option<Value>,
    stream: bool,
}

#[derive(Serialize)]
struct WireMessage<'a> {
    role: &'a str,
    content: Vec<Block>,
}

#[derive(Serialize)]
struct WireTool<'a> {
    name: &'a str,
    #[serde(skip_serializing_if = "str::is_empty")]
    description: &'a str,
    input_schema: &'a RawValue,
    #[serde(skip_serializing_if = "Option::is_none")]
    cache_control: Option<CacheControl>,
}

#[derive(Default, Deserialize, Serialize)]
#[serde(default)]
pub(super) struct Block {
    #[serde(rename = "type", deserialize_with = "null_default")]
    pub kind: String,
    #[serde(
        skip_serializing_if = "String::is_empty",
        deserialize_with = "null_default"
    )]
    pub text: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub thinking: Option<String>,
    #[serde(
        skip_serializing_if = "String::is_empty",
        deserialize_with = "null_default"
    )]
    id: String,
    #[serde(
        skip_serializing_if = "String::is_empty",
        deserialize_with = "null_default"
    )]
    name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub input: Option<Box<RawValue>>,
    #[serde(
        skip_serializing_if = "String::is_empty",
        deserialize_with = "null_default"
    )]
    tool_use_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    content: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    source: Option<WireImage>,
    #[serde(skip_serializing_if = "Option::is_none")]
    cache_control: Option<CacheControl>,
}

#[derive(Deserialize, Serialize)]
struct CacheControl {
    #[serde(rename = "type", default, deserialize_with = "null_default")]
    kind: String,
}

#[derive(Default, Deserialize, Serialize)]
#[serde(default)]
struct WireImage {
    #[serde(rename = "type", deserialize_with = "null_default")]
    kind: String,
    #[serde(deserialize_with = "null_default")]
    media_type: String,
    #[serde(deserialize_with = "null_default")]
    data: String,
}

pub(super) fn encode(
    profile: &ResolvedProfile,
    request: &Request,
    stream: bool,
    show_reasoning: bool,
) -> Result<Vec<u8>, Problem> {
    let cache = || {
        Some(CacheControl {
            kind: "ephemeral".into(),
        })
    };
    let text = |value: &str| Block {
        kind: "text".into(),
        text: value.into(),
        ..Default::default()
    };
    let mut system = Vec::new();
    let mut messages: Vec<WireMessage> = Vec::new();
    let mut tools: Vec<_> = request
        .tools
        .iter()
        .map(|tool| WireTool {
            name: &tool.name,
            description: &tool.description,
            input_schema: &tool.parameters,
            cache_control: None,
        })
        .collect();
    let deepseek = profile.profile.provider == DEEPSEEK;
    let deepseek_enabled = deepseek_thinking(profile, request);
    for message in &request.messages {
        if message.role == "system" {
            if !message.content.is_empty() {
                system.push(text(&message.content));
            }
            continue;
        }
        let mut role = message.role.as_str();
        let mut blocks = Vec::new();
        if role == "tool" {
            role = "user";
            blocks.push(Block {
                kind: "tool_result".into(),
                tool_use_id: message.tool_call_id.clone(),
                content: Some(message.content.clone()),
                ..Default::default()
            });
        } else {
            if deepseek_enabled && role == "assistant" && !message.tool_calls.is_empty() {
                blocks.push(Block {
                    kind: "thinking".into(),
                    thinking: Some(message.reasoning.clone()),
                    ..Default::default()
                });
            }
            if !message.content.is_empty() {
                blocks.push(text(&message.content));
            }
            blocks.extend(message.images.iter().map(|image| Block {
                kind: "image".into(),
                source: Some(WireImage {
                    kind: "base64".into(),
                    media_type: image.mime_type.clone(),
                    data: STANDARD.encode(&image.data),
                }),
                ..Default::default()
            }));
            blocks.extend(message.tool_calls.iter().map(|call| Block {
                kind: "tool_use".into(),
                id: call.id.clone(),
                name: call.name.clone(),
                input: Some(call.arguments.clone()),
                ..Default::default()
            }));
        }
        if blocks.is_empty() {
            return Err(invalid_request());
        }
        if let Some(previous) = messages.last_mut().filter(|previous| previous.role == role) {
            previous.content.append(&mut blocks);
        } else {
            messages.push(WireMessage {
                role,
                content: blocks,
            });
        }
    }
    if messages.is_empty() {
        return Err(invalid_request());
    }
    if let Some(last) = system.last_mut() {
        last.cache_control = cache();
    }
    if let Some(last) = tools.last_mut() {
        last.cache_control = cache();
    }
    if let [.., previous, _] = messages.as_mut_slice() {
        previous
            .content
            .last_mut()
            .expect("messages have at least one block")
            .cache_control = cache();
    }
    let level = effort(&request.reasoning_level);
    let thinking = if deepseek {
        Some(json!({"type": if deepseek_enabled { "enabled" } else { "disabled" }}))
    } else if level != "none"
        && (!level.is_empty()
            || show_reasoning && matches!(request.tool_choice.as_str(), "" | "auto" | "none"))
    {
        None
    } else {
        Some(json!({"type":"disabled"}))
    };
    super::encode(&WireRequest {
        model: &profile.profile.model,
        max_tokens: request.max_tokens,
        system,
        messages,
        tools,
        thinking,
        stream,
        output_config: (!matches!(level, "" | "none")).then(|| json!({"effort":level})),
        tool_choice: match request.tool_choice.as_str() {
            "" => None,
            choice @ ("none" | "auto") => Some(json!({"type":choice})),
            "required" => Some(json!({"type":"any"})),
            name => Some(json!({"type":"tool","name":name})),
        },
    })
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct WireResponse {
    #[serde(rename = "type", deserialize_with = "null_default")]
    kind: String,
    #[serde(deserialize_with = "null_default")]
    role: String,
    #[serde(deserialize_with = "null_default")]
    content: Vec<Block>,
    #[serde(deserialize_with = "null_default")]
    stop_reason: String,
    usage: Option<WireUsage>,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct WireUsage {
    input_tokens: Option<i64>,
    output_tokens: Option<i64>,
    cache_read_input_tokens: Option<i64>,
    cache_creation_input_tokens: Option<i64>,
}

pub(super) fn decode(body: &[u8]) -> Result<PendingResponse, Problem> {
    let wire: WireResponse = parse(body, invalid_response)?;
    if wire.kind != "message" || wire.role != "assistant" {
        return Err(invalid_response());
    }
    let mut result = PendingResponse::default();
    for block in wire.content {
        match block.kind.as_str() {
            "text" => result.content.push_str(&block.text),
            "tool_use" => result.tool_calls.push(PendingCall {
                id: block.id,
                name: block.name,
                arguments: block.input.map_or_else(String::new, |raw| raw.get().into()),
            }),
            "thinking" => result
                .reasoning
                .push_str(block.thinking.as_deref().unwrap_or_default()),
            "redacted_thinking" => (),
            _ => return Err(invalid_response()),
        }
    }
    result.finish_reason = match wire.stop_reason.as_str() {
        "end_turn" | "stop_sequence" => "stop",
        "tool_use" => "tool_calls",
        "max_tokens" => "length",
        "refusal" => "content_filter",
        _ => return Err(response_problem("model-finish-reason-invalid")),
    }
    .into();
    if let Some(usage) = wire.usage {
        let invalid = || response_problem("model-usage-invalid");
        let (input, output, read, written) = (
            usage.input_tokens,
            usage.output_tokens,
            usage.cache_read_input_tokens,
            usage.cache_creation_input_tokens,
        );
        if [input, output, read, written]
            .into_iter()
            .flatten()
            .any(|tokens| tokens < 0)
        {
            return Err(invalid());
        }
        result.usage.completion_tokens = output;
        result.usage.cached_tokens = read;
        if let Some(input) = input {
            let prompt = input
                .checked_add(read.unwrap_or(0))
                .and_then(|total| total.checked_add(written.unwrap_or(0)))
                .ok_or_else(invalid)?;
            result.usage.prompt_tokens = Some(prompt);
            if let Some(output) = output {
                result.usage.total_tokens = Some(prompt.checked_add(output).ok_or_else(invalid)?);
            }
        }
    }
    Ok(result)
}
