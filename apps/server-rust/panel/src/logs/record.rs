use super::{
    Kind,
    query::{CATEGORIES, OUTCOMES, js_space, valid_time},
};
use serde::Serialize;
use serde_json::Value;
use std::net::{IpAddr, SocketAddr};

pub(super) const MAX_BYTES: usize = 64 * 1024;

#[derive(Serialize)]
pub(super) struct Runtime {
    pub(super) at: String,
    pub(super) level: String,
    pub(super) source: String,
    pub(super) message: String,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct Operation {
    pub(super) at: String,
    pub(super) category: String,
    pub(super) action: String,
    pub(super) target: Option<String>,
    pub(super) result: String,
    pub(super) http_status: Option<i64>,
    pub(super) method: Option<String>,
    pub(super) path: Option<String>,
    pub(super) summary: String,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct Login {
    pub(super) at: String,
    pub(super) ip: String,
    pub(super) location: String,
    pub(super) user_agent: String,
    pub(super) status: String,
}

pub(super) enum Record {
    Runtime(Runtime),
    Operation(Operation),
    Login(Login),
}

impl Record {
    pub(super) fn runtime(at: &str, level: &str, source: &str, message: &str) -> Self {
        Self::Runtime(Runtime {
            at: at.into(),
            level: level.into(),
            source: normalize(source, 64),
            message: normalize(message, 4096),
        })
    }

    pub(super) fn login(
        at: &str,
        peer: Option<SocketAddr>,
        user_agent: &str,
        result: &str,
    ) -> Self {
        let peer = peer
            .filter(|peer| match peer {
                SocketAddr::V4(_) => true,
                SocketAddr::V6(peer) => peer.scope_id() == 0,
            })
            .map(|peer| peer.ip());
        let user_agent = normalize(user_agent, 512);
        Self::Login(Login {
            at: at.into(),
            ip: peer
                .map(|ip| ip.to_string())
                .unwrap_or_else(|| "未知".into()),
            location: location(peer).into(),
            user_agent: if user_agent.is_empty() {
                "未知".into()
            } else {
                user_agent
            },
            status: result.into(),
        })
    }

    pub(super) fn parse(kind: Kind, line: &[u8]) -> Option<Self> {
        let entry = serde_json::from_slice::<Value>(line).ok()?;
        let time = entry["at"].as_str().filter(|value| valid_time(value))?;
        integer(&entry["seq"])?;
        let text = |key: &str| entry.get(key)?.as_str();
        let selection =
            |key: &str, allowed: &[&str]| text(key).filter(|value| allowed.contains(value));
        let optional_text = |key: &str, length| match &entry[key] {
            Value::Null => Some(None),
            Value::String(value) => Some(Some(normalize(value, length))),
            _ => None,
        };
        match kind {
            Kind::Runtime => Some(Self::runtime(
                time,
                selection("level", &["debug", "info", "warning", "error"])?,
                text("source")?,
                text("message")?,
            )),
            Kind::Operation => Some(Self::Operation(Operation {
                at: time.into(),
                category: selection("category", CATEGORIES)?.into(),
                action: normalize(text("action")?, 64),
                target: optional_text("target", 64)?,
                result: selection("result", OUTCOMES)?.into(),
                http_status: match &entry["httpStatus"] {
                    Value::Null => None,
                    number => Some(integer(number)?),
                },
                method: optional_text("method", 16)?,
                path: optional_text("path", 2048)?,
                summary: normalize(text("summary")?, 200),
            })),
            Kind::Login => Some(Self::Login(Login {
                at: time.into(),
                ip: normalize(text("ip")?, 64),
                location: normalize(text("location")?, 32),
                user_agent: normalize(text("userAgent")?, 512),
                status: selection("status", OUTCOMES)?.into(),
            })),
        }
    }

    pub(super) fn bytes(&self) -> usize {
        match self {
            Self::Runtime(record) => serde_json::to_vec(record),
            Self::Operation(record) => serde_json::to_vec(record),
            Self::Login(record) => serde_json::to_vec(record),
        }
        .expect("log record contains only strings and integers")
        .len()
    }
}

fn integer(value: &Value) -> Option<i64> {
    let number = value.as_f64()?;
    (number.is_finite() && number.trunc() == number).then_some(
        if number >= 9_223_372_036_854_775_808.0 {
            i64::MIN
        } else {
            number as i64
        },
    )
}

pub(super) fn normalize(text: &str, limit: usize) -> String {
    const MARKER: &str = "…（已截断）";
    const MARKER_LEN: usize = 6;
    let text = text
        .split(|ch: char| ch.is_control() || js_space(ch))
        .filter(|word| !word.is_empty())
        .collect::<Vec<_>>()
        .join(" ");
    let units = text
        .encode_utf16()
        .take(limit.saturating_add(1))
        .collect::<Vec<_>>();
    if units.len() <= limit {
        return text;
    }
    if limit <= MARKER_LEN {
        return String::from_utf16_lossy(&units[..limit]);
    }
    let mut trimmed = String::from_utf16_lossy(&units[..limit - MARKER_LEN]);
    trimmed.push_str(MARKER);
    trimmed
}

fn location(peer: Option<IpAddr>) -> &'static str {
    match peer.map(|peer| peer.to_canonical()) {
        Some(IpAddr::V4(ip)) if ip.is_loopback() => "本机",
        Some(IpAddr::V6(ip)) if ip.is_loopback() => "本机",
        Some(IpAddr::V4(ip)) if ip.is_private() || ip.is_link_local() => "内网",
        Some(IpAddr::V6(ip)) if ip.is_unique_local() || ip.segments()[0] == 0xfe80 => "内网",
        _ => "未知",
    }
}
