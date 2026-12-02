use crate::unix_http::{RequestError, request_body};
use axum::{
    body::Bytes,
    http::{Method, StatusCode},
};
use nix::errno::Errno;
use serde_json::Value;
use std::{io, path::Path, time::Duration};
use tokio::net::UnixStream;

#[derive(Debug)]
pub(crate) enum ConfigError {
    Unavailable,
    Failed(String),
}

impl ConfigError {
    pub(crate) fn detail(self) -> String {
        match self {
            Self::Unavailable => "宿主未提供 Caddy 管理通道".into(),
            Self::Failed(message) => message,
        }
    }
}

pub(crate) async fn current_config(socket: &Path) -> Result<Value, ConfigError> {
    let (status, bytes) = request(socket, Method::GET, "/config/", None).await?;
    decode_config(status, &bytes)
}

pub(crate) async fn load(socket: &Path, config: &Value) -> Result<(), ConfigError> {
    let (status, _) = request(
        socket,
        Method::POST,
        "/load",
        Some(config.to_string().into()),
    )
    .await?;
    if status.is_success() {
        Ok(())
    } else {
        Err(ConfigError::Failed(format!(
            "Caddy 拒绝路由或证书配置（HTTP {}）",
            status.as_u16()
        )))
    }
}

async fn request(
    socket: &Path,
    method: Method,
    path: &str,
    body: Option<Bytes>,
) -> Result<(StatusCode, Bytes), ConfigError> {
    tokio::time::timeout(Duration::from_secs(5), async {
        let stream = UnixStream::connect(socket)
            .await
            .map_err(RequestError::Io)?;
        request_body(stream, method, path, 4 * 1024 * 1024, body).await
    })
    .await
    .unwrap_or(Err(RequestError::Timeout))
    .map_err(request_error)
}

pub(crate) fn decode_config(status: StatusCode, body: &[u8]) -> Result<Value, ConfigError> {
    let value: Value = if body.is_empty() {
        Value::Null
    } else {
        let repaired = elysian_go_compat::repair_json(body);
        serde_json::from_slice(&repaired)
            .map_err(|_| ConfigError::Failed("Caddy 响应不是有效 JSON".into()))?
    };
    if status == StatusCode::OK {
        Ok(value)
    } else {
        Err(ConfigError::Failed(
            value["message"]
                .as_str()
                .filter(|message| !message.is_empty())
                .map_or_else(|| format!("HTTP {}", status.as_u16()), str::to_owned),
        ))
    }
}

fn request_error(error: RequestError) -> ConfigError {
    let failed = |detail: &str| ConfigError::Failed(detail.into());
    match error {
        RequestError::Io(error)
            if matches!(
                error.raw_os_error().map(Errno::from_raw),
                Some(Errno::ENOENT | Errno::EACCES | Errno::ECONNREFUSED)
            ) =>
        {
            ConfigError::Unavailable
        }
        RequestError::Io(error) if error.kind() == io::ErrorKind::TimedOut => {
            failed("Caddy 请求超时")
        }
        RequestError::Timeout => failed("Caddy 请求超时"),
        RequestError::TooLarge => failed("Caddy 响应过大"),
        RequestError::Io(_) | RequestError::Protocol => failed("Caddy 连接异常"),
    }
}
