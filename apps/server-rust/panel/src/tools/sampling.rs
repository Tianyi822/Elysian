use super::{NAME, PLATFORM_SAMPLE_V2, catalog_digest, digest};
use crate::platform::Scope;
use serde_json::Value;

#[derive(Clone, Copy)]
pub(super) enum Sampling {
    Pilot,
    V2,
    GoSample,
    GoMemory,
    GoMetrics,
}

impl Sampling {
    pub(super) fn for_digest(expected: &str) -> Option<Self> {
        [
            Self::Pilot,
            Self::V2,
            Self::GoSample,
            Self::GoMemory,
            Self::GoMetrics,
        ]
        .into_iter()
        .find(|sampling| sampling.digest() == expected)
    }

    fn digest(self) -> String {
        self.descriptor()
            .map_or_else(catalog_digest, |descriptor| digest(descriptor.as_bytes()))
    }

    pub(super) fn descriptor(self) -> Option<&'static str> {
        let descriptor = match self {
            Self::Pilot => return None,
            Self::V2 => PLATFORM_SAMPLE_V2,
            Self::GoSample => include_str!("platform-sample-v1.json"),
            Self::GoMemory => include_str!("platform-memory-v1.json"),
            Self::GoMetrics => include_str!("platform-metrics-v1.json"),
        };
        Some(descriptor.trim_end())
    }

    pub(super) fn name(self) -> &'static str {
        match self {
            Self::GoMemory => "platform_memory",
            Self::GoMetrics => "platform_metrics",
            _ => NAME,
        }
    }

    pub(super) fn go_memory_fields(self) -> bool {
        matches!(self, Self::GoSample | Self::GoMemory)
    }

    pub(super) fn scope(self, args: &Value) -> Result<Scope, &'static str> {
        let args = args
            .as_object()
            .ok_or("tool-arguments-rejected: 参数必须为 JSON 对象")?;
        match self {
            Self::Pilot
                if args.len() == 1 && args.get("scope").and_then(Value::as_str) == Some("host") =>
            {
                Ok(Scope::Host)
            }
            Self::Pilot => Err("tool-arguments-rejected: 当前试点只接受 scope=host"),
            Self::GoMemory if args.is_empty() => Ok(Scope::Process),
            Self::GoMetrics if args.is_empty() => Ok(Scope::Host),
            Self::GoMemory | Self::GoMetrics => Err("tool-arguments-rejected: 此工具不接受参数"),
            Self::GoSample | Self::V2 => {
                match (args.len(), args.get("scope").and_then(Value::as_str)) {
                    (0, None) | (1, Some("process")) => Ok(Scope::Process),
                    (1, Some("host")) => Ok(Scope::Host),
                    (1, Some("both")) => Ok(Scope::Both),
                    _ => Err("tool-arguments-rejected: scope 必须是 process、host 或 both"),
                }
            }
        }
    }
}
