use axum::extract::ws::{CloseFrame, Message};
use serde::Deserialize;

pub(super) const FRAME_BYTES: usize = 8192;
pub(super) const DATA_BYTES: usize = 32 * 1024;
pub(super) const CREDIT: usize = 256 * 1024;
pub(super) const ATTACH_INVALID: &str = "终端接管请求无效";

#[derive(Clone, Copy, Debug)]
pub(crate) struct Close(pub(crate) u16, pub(crate) &'static str);

impl Close {
    pub(crate) const REVOKED: Self = Self(1008, "面板会话已失效，连接已关闭");
    pub(super) const ENDED: Self = Self(4004, "终端会话已结束");
    pub(super) const STALLED: Self = Self(4001, "终端输出未能及时送达，连接已断开");
    pub(super) const INTERRUPTED: Self = Self(1011, "终端连接中断");

    pub(super) fn invalid(reason: &'static str) -> Self {
        Self(1008, reason)
    }

    pub(crate) fn message(self) -> Message {
        Message::Close(Some(CloseFrame {
            code: self.0,
            reason: self.1.into(),
        }))
    }
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct First {
    #[serde(rename = "type")]
    kind: Option<String>,
    session: Option<String>,
    offset: Option<i64>,
}

pub(super) enum FirstFrame {
    Open,
    Attach { id: String, offset: u64 },
}

pub(super) fn first(text: &str) -> Result<FirstFrame, Close> {
    let frame: First = parse(text)?;
    match frame.kind.as_deref() {
        Some("open") => Ok(FirstFrame::Open),
        Some("attach") => {
            let offset = u64::try_from(frame.offset.unwrap_or_default())
                .map_err(|_| Close::invalid(ATTACH_INVALID))?;
            let id = frame
                .session
                .filter(|id| valid_session(id))
                .ok_or_else(|| Close::invalid(ATTACH_INVALID))?;
            Ok(FirstFrame::Attach { id, offset })
        }
        _ => Err(Close::invalid("终端消息类型不允许")),
    }
}

fn valid_session(id: &str) -> bool {
    id.len() == 36
        && id.bytes().enumerate().all(|(index, byte)| match index {
            8 | 13 | 18 | 23 => byte == b'-',
            14 => byte == b'4',
            19 => b"89ab".contains(&byte),
            _ => byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte),
        })
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct Client {
    #[serde(rename = "type")]
    kind: Option<String>,
    cols: Option<i64>,
    rows: Option<i64>,
    bytes: Option<i64>,
}

pub(super) enum ClientFrame {
    Resize([u16; 2]),
    Ack(usize),
    Ping,
    Claim,
}

pub(super) fn client(text: &str) -> Result<ClientFrame, Close> {
    let frame: Client = parse(text)?;
    match frame.kind.as_deref() {
        Some("resize") => {
            let cols = frame.cols.unwrap_or_default();
            let rows = frame.rows.unwrap_or_default();
            if !(1..=1000).contains(&cols) || !(1..=1000).contains(&rows) {
                return Err(Close::invalid("终端窗口尺寸无效"));
            }
            Ok(ClientFrame::Resize([cols as u16, rows as u16]))
        }
        Some("ack") => {
            let bytes = frame.bytes.unwrap_or_default();
            if !(1..=CREDIT as i64).contains(&bytes) {
                return Err(Close::invalid("终端输出确认无效"));
            }
            Ok(ClientFrame::Ack(bytes as usize))
        }
        Some("ping") => Ok(ClientFrame::Ping),
        Some("claim") => Ok(ClientFrame::Claim),
        _ => Err(Close::invalid("终端消息类型不允许")),
    }
}

fn parse<T: serde::de::DeserializeOwned + Default>(text: &str) -> Result<T, Close> {
    if text.is_empty() || text.len() > FRAME_BYTES {
        return Err(Close::invalid("终端消息过大"));
    }
    if text.trim_start().starts_with('[') {
        return Err(Close::invalid("终端消息不是有效 JSON"));
    }
    serde_json::from_str::<Option<T>>(text)
        .map(Option::unwrap_or_default)
        .map_err(|_| Close::invalid("终端消息不是有效 JSON"))
}
