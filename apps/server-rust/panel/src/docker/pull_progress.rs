use super::{Error, Result, transport_error};
use crate::unix_http::StreamResponse;
use axum::http::StatusCode;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::time::Duration;
use tokio::{
    sync::mpsc,
    time::{Instant, timeout, timeout_at},
};

const MAX_BYTES: usize = 64 * 1024 * 1024;
const MAX_LINE: usize = 128 * 1024;
const IDLE: Duration = Duration::from_secs(120);
const IDLE_MESSAGE: &str =
    "Docker 连续 120 秒未返回镜像拉取数据，请检查 Docker 服务与所选镜像源后重试";

#[derive(Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Progress {
    pub(crate) phase: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) message: Option<String>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub(crate) layer_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) current_bytes: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) total_bytes: Option<f64>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Mode {
    Web,
    Agent,
}

impl Mode {
    fn idle(self) -> Duration {
        match self {
            Self::Web => IDLE,
            Self::Agent => Duration::from_secs(300),
        }
    }
}

pub(super) enum Failure {
    Confirmed(Error),
    Unknown(Error),
    Idle,
    Deadline,
}

impl From<Error> for Failure {
    fn from(error: Error) -> Self {
        Self::Unknown(error)
    }
}

impl Failure {
    pub(super) fn error(self) -> Error {
        match self {
            Self::Confirmed(error) | Self::Unknown(error) => error,
            Self::Idle => Error::message(IDLE_MESSAGE),
            Self::Deadline => Error::message("镜像拉取请求超时，请刷新镜像列表核实结果"),
        }
    }
}

pub(super) async fn status(
    output: Option<&mpsc::Sender<Progress>>,
    phase: &'static str,
    message: &'static str,
) -> Result<()> {
    emit(
        output,
        Progress {
            phase: phase.into(),
            message: Some(message.into()),
            layer_id: String::new(),
            current_bytes: None,
            total_bytes: None,
        },
    )
    .await
}

async fn emit(output: Option<&mpsc::Sender<Progress>>, progress: Progress) -> Result<()> {
    if let Some(output) = output {
        output
            .send(progress)
            .await
            .map_err(|_| Error::message("拉取已取消"))?;
    }
    Ok(())
}

pub(super) async fn read(
    mut response: StreamResponse,
    output: Option<&mpsc::Sender<Progress>>,
    mode: Mode,
) -> std::result::Result<(), Failure> {
    let mut count = 0;
    let mut line = Vec::new();
    let mut error_body = Vec::new();
    let mut decoder = Decoder::default();
    let mut reported = None;
    loop {
        let chunk = if let Some((_, deadline)) = &reported {
            timeout_at(*deadline, response.next_chunk())
                .await
                .map_err(|_| Error::message("Engine 失败响应未正常结束"))?
        } else {
            timeout(mode.idle(), response.next_chunk())
                .await
                .map_err(|_| Failure::Idle)?
        };
        let Some(chunk) = chunk.map_err(transport_error)? else {
            break;
        };
        count += chunk.len();
        if count > MAX_BYTES {
            return Err(Error::message("拉取进度过大").into());
        }
        if reported.is_some() {
            continue;
        }
        if response.status != StatusCode::OK {
            error_body.extend_from_slice(&chunk);
        }
        for part in chunk.split_inclusive(|byte| *byte == b'\n') {
            let complete = part.last() == Some(&b'\n');
            let content = if complete {
                &part[..part.len() - 1]
            } else {
                part
            };
            if line.len() + content.len() > MAX_LINE {
                return Err(Error::invalid_request("拉取进度行过大").into());
            }
            line.extend_from_slice(content);
            if complete {
                match decoder.decode(&line) {
                    Ok(Some(progress)) => emit(output, progress).await?,
                    Ok(None) => {}
                    Err(error) if mode == Mode::Agent => {
                        reported = Some((error, Instant::now() + Duration::from_secs(2)));
                        break;
                    }
                    Err(error) => return Err(error.into()),
                }
                line.clear();
            }
        }
    }
    if response.status != StatusCode::OK {
        let repaired = elysian_go_compat::repair_json(&error_body);
        let detail = serde_json::from_slice(&repaired).unwrap_or(Value::Null);
        let message = super::image_mutations::engine_message(&detail, "Docker 未返回具体原因");
        let error = Error::message(format!(
            "拉取镜像失败（HTTP {}）：{message}",
            response.status.as_u16()
        ));
        return Err(
            if mode == Mode::Agent
                && (response.status.is_client_error() || response.status.is_server_error())
            {
                Failure::Confirmed(error)
            } else {
                Failure::Unknown(error)
            },
        );
    }
    if let Some((error, _)) = reported {
        return Err(Failure::Confirmed(error));
    }
    let progress = decoder.decode(&line).map_err(|error| {
        if mode == Mode::Agent {
            Failure::Confirmed(error)
        } else {
            Failure::Unknown(error)
        }
    })?;
    if let Some(progress) = progress {
        emit(output, progress).await?;
    }
    Ok(())
}

pub(super) async fn open(
    engine: &super::Engine,
    route: &str,
    mode: Mode,
) -> std::result::Result<StreamResponse, Failure> {
    Ok(timeout(
        mode.idle(),
        engine.open_stream(axum::http::Method::POST, route),
    )
    .await
    .map_err(|_| Failure::Idle)??)
}

#[derive(Default)]
struct Decoder {
    last: Option<(&'static str, String, Option<u32>)>,
}

impl Decoder {
    fn decode(&mut self, line: &[u8]) -> Result<Option<Progress>> {
        if line.is_empty() {
            return Ok(None);
        }
        let repaired = elysian_go_compat::repair_json(line);
        let Ok(value) = serde_json::from_slice::<Value>(&repaired) else {
            return Ok(None);
        };
        if let Some(message) = value["errorDetail"]["message"]
            .as_str()
            .filter(|value| !value.is_empty())
            .or_else(|| value["error"].as_str().filter(|value| !value.is_empty()))
        {
            return Err(Error::invalid_request(message));
        }
        let Some(status) = value["status"].as_str() else {
            return Ok(None);
        };
        let starting = status.starts_with("Pulling from ");
        let phase = match status {
            "Downloading" => "downloading",
            "Extracting" => "extracting",
            "Pulling fs layer" | "Waiting" => "preparing",
            _ if starting => "preparing",
            _ => "finalizing",
        };
        let layer = value["id"]
            .as_str()
            .filter(|id| !starting && id.len() <= 64)
            .unwrap_or_default();
        let bytes = if matches!(phase, "downloading" | "extracting") {
            let detail = &value["progressDetail"];
            detail["current"]
                .as_f64()
                .zip(detail["total"].as_f64())
                .filter(|(current, total)| {
                    current.is_finite() && *current >= 0.0 && total.is_finite() && *total > 0.0
                })
                .map(|(current, total)| (current.min(total), total))
        } else {
            None
        };
        let key = (
            phase,
            layer.to_owned(),
            bytes.map(|(current, total)| (current / total * 100.0) as u32),
        );
        if self.last.as_ref() == Some(&key) {
            return Ok(None);
        }
        self.last = Some(key);
        Ok(Some(Progress {
            phase: phase.into(),
            message: None,
            layer_id: layer.into(),
            current_bytes: bytes.map(|pair| pair.0),
            total_bytes: bytes.map(|pair| pair.1),
        }))
    }
}
