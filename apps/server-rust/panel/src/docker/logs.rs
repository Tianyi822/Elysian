use super::{AgentErrorKind, Error, Result, Service, inventory::within_deadline};
use axum::http::StatusCode;
use elysian_go_compat::repair_utf8;
use serde::Serialize;
use std::collections::VecDeque;

const ENGINE_LIMIT: usize = 1 << 20;
const RESULT_LIMIT: usize = 64 << 10;

#[derive(Serialize)]
pub(crate) struct Logs {
    lines: Option<Vec<Line>>,
    truncated: bool,
}

#[derive(Serialize)]
struct Line {
    #[serde(rename = "t")]
    timestamp: String,
    stream: &'static str,
    line: String,
}

impl Service {
    pub(crate) async fn agent_logs(&self, id: &str, tail: i64, legacy: bool) -> Result<Logs> {
        within_deadline(async {
            if id.len() != 64 {
                return Err(Error::rejected("容器日志必须使用完整 ID"));
            }
            if !id.bytes().all(|byte| byte.is_ascii_hexdigit()) {
                return Err(Error::rejected("容器 ID 无效"));
            }
            let tail = if tail == 0 { 100 } else { tail };
            if !(1..=500).contains(&tail) {
                return Err(Error::rejected("日志行数必须在 1 至 500 之间"));
            }
            if legacy {
                let inspect = self.inspect_agent_container(id).await?.value;
                if !inspect.is_object() {
                    return Err(Error::logs());
                }
                if inspect["Config"]["Labels"]["elysian.managed"] != "true"
                    || self.is_panel_container(&inspect)
                {
                    return Err(Error::rejected("Agent 只读取面板纳管容器的日志"));
                }
            } else {
                self.read_host_target(id).await?;
            }
            let path = format!("/containers/{id}/logs?stderr=1&stdout=1&tail={tail}&timestamps=1");
            let (status, body) = self.engine.bytes(&path, ENGINE_LIMIT).await?;
            if status != StatusCode::OK {
                return Err(Error::logs());
            }
            Ok(project(&body))
        })
        .await
        .map_err(|error| match error.business() {
            Some((AgentErrorKind::Rejected, _)) => error,
            Some((AgentErrorKind::InvalidRequest, message)) => Error::rejected(message),
            _ => Error::logs(),
        })
    }
}

fn project(mut body: &[u8]) -> Logs {
    let mut lines = VecDeque::new();
    let mut bytes = 0;
    let mut truncated = false;
    let mut seen = false;
    let mut push = |stream, timestamp: &[u8], mut line: &[u8]| {
        seen = true;
        while let Some(trimmed) = line.strip_suffix(b"\n") {
            line = trimmed;
        }
        let size = timestamp.len() + line.len() + 8;
        bytes += size;
        lines.push_back((
            size,
            Line {
                timestamp: repair_utf8(timestamp),
                stream,
                line: repair_utf8(line),
            },
        ));
        while bytes > RESULT_LIMIT {
            let Some((size, _)) = lines.pop_front() else {
                break;
            };
            bytes -= size;
            truncated = true;
        }
    };
    if matches!(body.first(), Some(1 | 2)) {
        while let Some((header, rest)) = body.split_at_checked(8) {
            let size = u32::from_be_bytes(header[4..8].try_into().expect("Docker header"));
            let Some((payload, next)) = rest.split_at_checked(size as usize) else {
                break;
            };
            let stream = if header[0] == 2 { "stderr" } else { "stdout" };
            let (timestamp, line) = match payload.iter().position(|byte| *byte == b' ') {
                Some(index) if index > 0 => (&payload[..index], &payload[index + 1..]),
                _ => (payload, &[][..]),
            };
            push(stream, timestamp, line);
            body = next;
        }
    } else if !body.is_empty() {
        push("stdout", b"", body);
    }
    Logs {
        lines: seen.then(|| lines.into_iter().map(|(_, line)| line).collect()),
        truncated,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json, to_value};

    #[test]
    fn projects_complete_frames_and_preserves_null_empty_and_size_boundary() {
        fn frame(stream: u8, mut payload: Vec<u8>) -> Vec<u8> {
            let mut header = vec![stream, 0, 0, 0];
            header.extend((payload.len() as u32).to_be_bytes());
            header.append(&mut payload);
            header
        }
        let first = frame(1, vec![b't', b' ', 0xe2, 0x82, b'\n']);
        let second = frame(2, b"t second\n\n".to_vec());
        let mut body = [first, second, vec![1, 0, 0]].concat();
        assert_eq!(
            to_value(project(&body)).unwrap(),
            json!({"lines":[{"t":"t","stream":"stdout","line":"��"},
                            {"t":"t","stream":"stderr","line":"second"}],"truncated":false})
        );
        assert_eq!(
            to_value(project(&body[body.len() - 3..])).unwrap()["lines"],
            Value::Null
        );
        let huge = frame(1, vec![b'a'; RESULT_LIMIT]);
        let output = to_value(project(&huge)).unwrap();
        assert_eq!(output, json!({"lines":[],"truncated":true}));
        body.splice(..0, huge);
        let output = to_value(project(&body)).unwrap();
        assert_eq!(output["lines"].as_array().unwrap().len(), 2);
        assert_eq!(output["truncated"], true);
        let tty = vec![b'a'; RESULT_LIMIT - 8];
        let output = to_value(project(&tty)).unwrap();
        assert_eq!(
            output["lines"][0]["line"].as_str().unwrap().len(),
            RESULT_LIMIT - 8
        );
        assert_eq!(output["lines"][0]["t"], "");
        assert_eq!(output["truncated"], false);
    }
}
