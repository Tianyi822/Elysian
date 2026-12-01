use super::{
    MAX_CALLS, Problem, Progress, Protocol, chat, invalid_stream, null_default, parse,
    response_problem, transport,
};
use elysian_go_compat::json;
use serde::{Deserialize, Serialize};
use serde_json::value::{RawValue, to_raw_value};
use std::collections::BTreeMap;

pub(super) async fn collect(
    mut response: reqwest::Response,
    protocol: Protocol,
    limit: usize,
    progress: &mut Progress<'_>,
) -> Result<Vec<u8>, Problem> {
    let mut stream = match protocol {
        Protocol::Chat => Stream::Chat(Chat::default()),
        Protocol::Anthropic => Stream::Anthropic(Anthropic::default()),
        Protocol::Responses => Stream::Responses(None),
    };
    let mut event = Event::default();
    let mut incomplete_line = Vec::new();
    let mut received = 0;
    while let Some(chunk) = response.chunk().await.map_err(transport::transport_error)? {
        if chunk.len() > limit - received {
            return Err(transport::too_large());
        }
        received += chunk.len();
        for part in chunk.split_inclusive(|byte| *byte == b'\n') {
            if let Some(line) = part.strip_suffix(b"\n") {
                let line = if incomplete_line.is_empty() {
                    line
                } else {
                    incomplete_line.extend_from_slice(line);
                    &incomplete_line
                };
                if event.line(line, &mut stream, progress)? {
                    return stream.body();
                }
                incomplete_line.clear();
            } else {
                incomplete_line.extend_from_slice(part);
            }
        }
    }
    if !incomplete_line.is_empty() {
        event.line(&incomplete_line, &mut stream, progress)?;
    }
    event.dispatch(&mut stream, progress)?;
    stream.body()
}

#[derive(Default)]
struct Event {
    data: Vec<u8>,
    present: bool,
}

impl Event {
    fn line(
        &mut self,
        line: &[u8],
        stream: &mut Stream,
        progress: &mut Progress<'_>,
    ) -> Result<bool, Problem> {
        let line = line.strip_suffix(b"\r").unwrap_or(line);
        if line.is_empty() {
            return self.dispatch(stream, progress);
        }
        if let Some(data) = line.strip_prefix(b"data:") {
            if self.present {
                self.data.push(b'\n');
            }
            self.present = true;
            self.data
                .extend_from_slice(data.strip_prefix(b" ").unwrap_or(data));
        }
        Ok(false)
    }

    fn dispatch(
        &mut self,
        stream: &mut Stream,
        progress: &mut Progress<'_>,
    ) -> Result<bool, Problem> {
        if !self.present {
            return Ok(false);
        }
        let complete = stream.consume(&self.data, progress)?;
        self.data.clear();
        self.present = false;
        Ok(complete)
    }
}

enum Stream {
    Chat(Chat),
    Anthropic(Anthropic),
    Responses(Option<Box<RawValue>>),
}

impl Stream {
    fn consume(&mut self, data: &[u8], progress: &mut Progress<'_>) -> Result<bool, Problem> {
        if data == b"[DONE]" {
            if let Self::Chat(state) = self
                && !state.finish.is_empty()
            {
                state.done = true;
                return Ok(true);
            }
            return Err(invalid_stream());
        }
        match self {
            Self::Chat(state) => {
                state.consume(data, progress)?;
                Ok(false)
            }
            Self::Anthropic(state) => state.consume(data, progress),
            Self::Responses(result) => {
                let event: ResponsesEvent = parse(data, invalid_stream)?;
                match event.kind.as_str() {
                    "response.output_text.delta" => content(progress, &event.delta),
                    "response.reasoning_summary_text.delta" => reasoning(progress, &event.delta),
                    "response.reasoning_summary_part.done" => reasoning(progress, "\n"),
                    "response.completed" | "response.incomplete" => {
                        *result = Some(event.response.ok_or_else(invalid_stream)?);
                        return Ok(true);
                    }
                    "error" | "response.failed" => return Err(invalid_stream()),
                    _ => (),
                }
                Ok(false)
            }
        }
    }

    fn body(self) -> Result<Vec<u8>, Problem> {
        match self {
            Self::Chat(state) if state.done => state.body(),
            Self::Anthropic(state) if state.done => state.body(),
            Self::Responses(Some(body)) => Ok(body.get().as_bytes().to_vec()),
            _ => Err(response_problem("model-stream-incomplete")),
        }
    }
}

fn reasoning(progress: &mut Progress<'_>, text: &str) {
    if !text.is_empty() {
        progress.reasoning(text);
    }
}
fn content(progress: &mut Progress<'_>, text: &str) {
    if !text.is_empty() {
        progress.content(text);
    }
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct ResponsesEvent {
    #[serde(rename = "type", deserialize_with = "null_default")]
    kind: String,
    #[serde(deserialize_with = "null_default")]
    delta: String,
    #[serde(deserialize_with = "raw_option")]
    response: Option<Box<RawValue>>,
}

fn raw_option<'de, D: serde::Deserializer<'de>>(
    input: D,
) -> Result<Option<Box<RawValue>>, D::Error> {
    Box::<RawValue>::deserialize(input).map(Some)
}

#[derive(Default)]
struct Chat {
    answer: chat::Answer,
    finish: String,
    usage: Option<Box<RawValue>>,
    done: bool,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct ChatFrame {
    error: Option<Box<RawValue>>,
    #[serde(deserialize_with = "null_default")]
    choices: Vec<ChatChoice>,
    usage: Option<Box<RawValue>>,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct ChatChoice {
    #[serde(deserialize_with = "null_default")]
    index: i64,
    #[serde(deserialize_with = "null_default")]
    delta: ChatDelta,
    finish_reason: Option<String>,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct ChatDelta {
    #[serde(deserialize_with = "null_default")]
    role: String,
    #[serde(deserialize_with = "null_default")]
    content: String,
    #[serde(deserialize_with = "null_default")]
    reasoning_content: String,
    #[serde(deserialize_with = "null_default")]
    tool_calls: Vec<ChatCallDelta>,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct ChatCallDelta {
    #[serde(deserialize_with = "null_default")]
    index: i64,
    #[serde(flatten)]
    call: chat::Call,
}

impl Chat {
    fn consume(&mut self, body: &[u8], progress: &mut Progress<'_>) -> Result<(), Problem> {
        let frame: Option<ChatFrame> = parse(body, invalid_stream)?;
        let Some(frame) = frame else {
            return Ok(());
        };
        if frame.choices.len() > 1 || frame.error.is_some() {
            return Err(invalid_stream());
        }
        if frame.usage.is_some() {
            self.usage = frame.usage;
        }
        let Some(choice) = frame.choices.into_iter().next() else {
            return Ok(());
        };
        let delta = choice.delta;
        if choice.index != 0
            || !self.finish.is_empty()
            || !matches!(delta.role.as_str(), "" | "assistant")
        {
            return Err(invalid_stream());
        }
        self.answer.content.push_str(&delta.content);
        self.answer
            .reasoning_content
            .push_str(&delta.reasoning_content);
        reasoning(progress, &delta.reasoning_content);
        content(progress, &delta.content);
        for delta in delta.tool_calls {
            let index = usize::try_from(delta.index).map_err(|_| invalid_stream())?;
            if index >= MAX_CALLS || index > self.answer.tool_calls.len() {
                return Err(invalid_stream());
            }
            if index == self.answer.tool_calls.len() {
                self.answer.tool_calls.push(chat::Call::default());
            }
            let call = &mut self.answer.tool_calls[index];
            if !delta.call.id.is_empty() {
                if !call.id.is_empty() && call.id != delta.call.id {
                    return Err(invalid_stream());
                }
                call.id = delta.call.id;
            }
            if !delta.call.kind.is_empty() {
                if delta.call.kind != "function" {
                    return Err(invalid_stream());
                }
                call.kind = delta.call.kind;
            }
            call.function.name.push_str(&delta.call.function.name);
            call.function
                .arguments
                .push_str(&delta.call.function.arguments);
        }
        if let Some(finish) = choice.finish_reason {
            self.finish = finish;
        }
        Ok(())
    }

    fn body(mut self) -> Result<Vec<u8>, Problem> {
        #[derive(Serialize)]
        struct Choice {
            index: u32,
            message: chat::Answer,
            finish_reason: String,
        }
        #[derive(Serialize)]
        struct Envelope {
            choices: [Choice; 1],
            usage: Option<Box<RawValue>>,
        }
        self.answer.role = "assistant".into();
        body(&Envelope {
            choices: [Choice {
                index: 0,
                message: self.answer,
                finish_reason: self.finish,
            }],
            usage: self.usage,
        })
    }
}

type Fields = BTreeMap<String, Box<RawValue>>;

#[derive(Default)]
struct Anthropic {
    started: bool,
    blocks: Vec<Fields>,
    open: Option<usize>,
    input: String,
    text: Option<(&'static str, String)>,
    finish: String,
    usage: Fields,
    done: bool,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct AnthropicEvent {
    #[serde(rename = "type", deserialize_with = "null_default")]
    kind: String,
    #[serde(deserialize_with = "null_default")]
    index: i64,
    message: Option<Fields>,
    content_block: Option<Fields>,
    #[serde(deserialize_with = "null_default")]
    delta: AnthropicDelta,
    #[serde(deserialize_with = "null_default")]
    usage: Fields,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct AnthropicDelta {
    #[serde(rename = "type", deserialize_with = "null_default")]
    kind: String,
    #[serde(deserialize_with = "null_default")]
    text: String,
    #[serde(deserialize_with = "null_default")]
    thinking: String,
    #[serde(deserialize_with = "null_default")]
    partial_json: String,
    #[serde(deserialize_with = "null_default")]
    stop_reason: String,
}

impl Anthropic {
    fn consume(&mut self, body: &[u8], progress: &mut Progress<'_>) -> Result<bool, Problem> {
        let event: AnthropicEvent = parse(body, invalid_stream)?;
        let index = usize::try_from(event.index).ok();
        match event.kind.as_str() {
            "message_start" if !self.started => {
                let message = event.message.ok_or_else(invalid_stream)?;
                if text_field(&message, "type") != "message"
                    || text_field(&message, "role") != "assistant"
                {
                    return Err(invalid_stream());
                }
                self.usage = message
                    .get("usage")
                    .and_then(|usage| serde_json::from_str(usage.get()).ok())
                    .unwrap_or_default();
                self.started = true;
            }
            "content_block_start"
                if self.started
                    && self.finish.is_empty()
                    && self.open.is_none()
                    && index == Some(self.blocks.len()) =>
            {
                let block = event.content_block.ok_or_else(invalid_stream)?;
                match text_field(&block, "type").as_str() {
                    "text" => content(progress, &text_field(&block, "text")),
                    "thinking" => reasoning(progress, &text_field(&block, "thinking")),
                    _ => (),
                }
                self.blocks.push(block);
                self.open = index;
            }
            "content_block_delta" if self.open.is_some() && self.open == index => {
                let block = &mut self.blocks[self.open.expect("checked open block")];
                let kind = text_field(block, "type");
                let delta = event.delta;
                match (delta.kind.as_str(), kind.as_str()) {
                    ("text_delta", "text") => {
                        append_text(&mut self.text, block, "text", &delta.text);
                        content(progress, &delta.text);
                    }
                    ("thinking_delta", "thinking") => {
                        append_text(&mut self.text, block, "thinking", &delta.thinking);
                        reasoning(progress, &delta.thinking);
                    }
                    ("input_json_delta", "tool_use") => self.input.push_str(&delta.partial_json),
                    ("signature_delta", "thinking") => (),
                    _ => return Err(invalid_stream()),
                }
            }
            "content_block_stop" if self.open.is_some() && self.open == index => {
                let index = self.open.take().expect("checked open block");
                if let Some((name, text)) = self.text.take() {
                    self.blocks[index].insert(
                        name.into(),
                        to_raw_value(&text).map_err(|_| invalid_stream())?,
                    );
                }
                if !self.input.is_empty() {
                    let value = json::parse(self.input.as_bytes()).map_err(|_| invalid_stream())?;
                    let input =
                        RawValue::from_string(value.encode()).map_err(|_| invalid_stream())?;
                    self.blocks[index].insert("input".into(), input);
                    self.input.clear();
                }
            }
            "message_delta" if self.started && self.open.is_none() && self.finish.is_empty() => {
                self.finish = event.delta.stop_reason;
                self.usage.extend(event.usage);
            }
            "message_stop" if self.started && self.open.is_none() && !self.finish.is_empty() => {
                self.done = true;
                return Ok(true);
            }
            "ping" => (),
            _ => return Err(invalid_stream()),
        }
        Ok(false)
    }

    fn body(self) -> Result<Vec<u8>, Problem> {
        #[derive(Serialize)]
        struct Envelope<'a> {
            #[serde(rename = "type")]
            kind: &'a str,
            role: &'a str,
            content: Vec<Fields>,
            stop_reason: String,
            usage: Fields,
        }
        body(&Envelope {
            kind: "message",
            role: "assistant",
            content: self.blocks,
            stop_reason: self.finish,
            usage: self.usage,
        })
    }
}

fn text_field(fields: &Fields, name: &str) -> String {
    fields
        .get(name)
        .and_then(|value| serde_json::from_str(value.get()).ok())
        .unwrap_or_default()
}

fn append_text(
    buffer: &mut Option<(&'static str, String)>,
    fields: &Fields,
    name: &'static str,
    delta: &str,
) {
    buffer
        .get_or_insert_with(|| (name, text_field(fields, name)))
        .1
        .push_str(delta);
}

fn body(value: &impl Serialize) -> Result<Vec<u8>, Problem> {
    serde_json::to_vec(value).map_err(|_| invalid_stream())
}
