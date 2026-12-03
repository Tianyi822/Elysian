pub mod batch;
pub mod batch_execution;
pub mod chat;
pub mod chat_context;
pub mod chat_input;
pub(crate) mod chat_timeline;
pub(crate) mod local_tool;
pub mod model_request;
pub(crate) mod report;
pub mod tool_execution;

use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use serde::{Deserialize, Serialize};
use std::io;
use time::{OffsetDateTime, format_description::well_known::Rfc3339};

/// Durable Agent chat session. Request-only model notices never enter this record.
#[derive(Clone, Debug, Default, Deserialize, PartialEq, Eq, Serialize)]
#[serde(default, rename_all = "camelCase")]
pub struct Session {
    #[serde(skip_serializing_if = "String::is_empty")]
    pub active_workflow_id: String,
    pub id: String,
    pub title: String,
    pub created_at: String,
    pub last_activity_at: String,
    pub model_profile_id: String,
    pub model_revision: i64,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub active_run_id: String,
    pub last_seq: String,
}

impl Session {
    pub(crate) fn persistence_sequence(&self) -> io::Result<i64> {
        if self.id.is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "Agent 会话编号为空",
            ));
        }
        number_cursor(&self.last_seq)
    }
}

pub enum SessionOrder {
    Created(i64),
    Activity(Option<ActivityCursor>),
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ActivityCursor {
    v: i64,
    pub ms: i64,
    pub id: String,
}

impl ActivityCursor {
    pub fn parse(raw: &str) -> Option<Self> {
        if raw.len() > 256 {
            return None;
        }
        let bytes = URL_SAFE_NO_PAD.decode(raw).ok()?;
        let cursor: Self = serde_json::from_slice(&bytes).ok()?;
        (cursor.v == 1 && !cursor.id.is_empty()).then_some(cursor)
    }

    pub(crate) fn encode(ms: i64, id: String) -> io::Result<String> {
        let payload = serde_json::to_string(&Self { v: 1, ms, id }).map_err(io::Error::other)?;
        Ok(URL_SAFE_NO_PAD.encode(elysian_go_compat::escape_json_for_go(&payload)))
    }
}

#[derive(Default, Deserialize, Serialize)]
#[serde(default, rename_all = "camelCase")]
pub(crate) struct ChatMessage {
    #[serde(skip_serializing_if = "String::is_empty")]
    pub(super) origin: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub(super) replaces_message_id: String,
    #[serde(skip_serializing_if = "is_false")]
    pub quarantined: bool,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub(super) attachments: Vec<MessageAttachment>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub run_config: Option<MessageRunConfig>,
    pub(super) id: String,
    pub(super) session_id: String,
    pub(super) task_id: String,
    pub(super) run_id: String,
    pub(super) seq: String,
    pub(super) role: String,
    pub(super) content: String,
    pub(super) created_at: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub run_status: String,
}

#[derive(Default, Deserialize, Serialize)]
#[serde(default, rename_all = "camelCase")]
pub struct MessageAttachment {
    pub id: String,
    pub name: String,
    pub mime_type: String,
    pub bytes: i64,
    pub width: i64,
    pub height: i64,
}

#[derive(Default, Deserialize, Serialize)]
#[serde(default, rename_all = "camelCase")]
pub(crate) struct MessageRunConfig {
    pub model_name: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub model_service: String,
    pub model_profile_id: String,
    pub model_revision: i64,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub reasoning_level: String,
}

fn is_false(value: &bool) -> bool {
    !value
}

pub(crate) fn valid_request_id(value: &str) -> bool {
    let bytes = value.as_bytes();
    bytes.len() <= 128
        && bytes.first().is_some_and(u8::is_ascii_alphanumeric)
        && bytes
            .iter()
            .all(|&byte| byte.is_ascii_alphanumeric() || b"._:-".contains(&byte))
}

pub(crate) fn number_cursor(raw: &str) -> io::Result<i64> {
    if raw.is_empty() {
        return Ok(0);
    }
    raw.parse::<i64>()
        .ok()
        .filter(|number| *number >= 0 && number.to_string() == raw)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "分页游标无效"))
}

pub(crate) fn page_size(limit: i64, default: i64) -> io::Result<i64> {
    match limit {
        0 => Ok(default),
        1..=200 => Ok(limit),
        _ => Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "每页条数必须在 1 到 200 之间",
        )),
    }
}

pub(crate) fn stamp() -> io::Result<String> {
    OffsetDateTime::now_utc()
        .format(&Rfc3339)
        .map_err(io::Error::other)
}

pub(crate) fn random_id() -> io::Result<String> {
    let mut bytes = [0; 16];
    getrandom::fill(&mut bytes).map_err(|error| io::Error::other(error.to_string()))?;
    Ok(format!("{:032x}", u128::from_be_bytes(bytes)))
}
