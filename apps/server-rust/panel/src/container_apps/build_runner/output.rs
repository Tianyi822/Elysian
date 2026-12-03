use axum::http::StatusCode;
use serde_json::Value;

const LIMIT: usize = 128 << 10;

#[derive(Default)]
pub(super) struct Output {
    pending: Vec<u8>,
    tail: Vec<u8>,
    error: Option<String>,
}

impl Output {
    pub(super) fn consume(&mut self, chunk: &[u8]) -> Vec<Vec<u8>> {
        let start = chunk.len().saturating_sub(LIMIT);
        let chunk_tail = &chunk[start..];
        let overflow = (self.tail.len() + chunk_tail.len()).saturating_sub(LIMIT);
        self.tail.drain(..overflow);
        self.tail.extend_from_slice(chunk_tail);

        let mut output = Vec::new();
        for part in chunk.split_inclusive(|byte| *byte == b'\n') {
            let line = part.strip_suffix(b"\n").unwrap_or(part);
            for piece in line.chunks(LIMIT) {
                if self.pending.len() + piece.len() > LIMIT {
                    let room = LIMIT - self.pending.len();
                    self.pending.extend_from_slice(&piece[..room]);
                    self.flush(&mut output);
                    self.pending.extend_from_slice(&piece[room..]);
                } else {
                    self.pending.extend_from_slice(piece);
                }
            }
            if part.ends_with(b"\n") {
                self.flush(&mut output);
            }
        }
        output
    }

    fn flush(&mut self, output: &mut Vec<Vec<u8>>) {
        let bytes = std::mem::take(&mut self.pending);
        let line = bytes.strip_suffix(b"\r").unwrap_or(&bytes);
        if let Some(value) = parse(line) {
            if let Some(error) = frame_error(&value) {
                self.error.get_or_insert_with(|| error.to_owned());
                return;
            }
            if let Some(stream) = value["stream"].as_str().filter(|stream| !stream.is_empty()) {
                output.push(stream.trim_end_matches('\n').as_bytes().to_vec());
                return;
            }
        }
        output.push(line.to_vec());
    }

    pub(super) fn failure(self, status: StatusCode) -> Option<String> {
        if let Some(error) = self.error {
            return Some(format!("构建失败：{error}"));
        }
        if status == StatusCode::OK {
            return None;
        }
        for line in self.tail.split(|byte| *byte == b'\n') {
            if let Some(error) =
                parse(line).and_then(|value| frame_error(&value).map(str::to_owned))
            {
                return Some(format!("构建失败：{error}"));
            }
        }
        Some(format!("Docker 构建请求失败（HTTP {}）", status.as_u16()))
    }
}

fn parse(line: &[u8]) -> Option<Value> {
    serde_json::from_slice(&elysian_go_compat::repair_json(line)).ok()
}

fn frame_error(value: &Value) -> Option<&str> {
    value["errorDetail"]["message"]
        .as_str()
        .filter(|value| !value.is_empty())
        .or_else(|| value["error"].as_str().filter(|value| !value.is_empty()))
}
