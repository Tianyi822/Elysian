use crate::{
    caddy::{self, ConfigError},
    fixed_window::FixedWindow,
    unix_http::{RequestError, get},
};
use hyper::body::Bytes;
use nix::errno::Errno;
use serde::Serialize;
use serde_json::{Value, json};
use std::{
    io,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};
use tokio::net::UnixStream;

const ENGINE_MINIMUM: &str = "Docker Engine API 版本过低，需要 1.41 及以上";

#[derive(Clone)]
pub struct Dependencies(Arc<Probe>);

struct Probe {
    docker: PathBuf,
    caddy: PathBuf,
    limit: FixedWindow,
}

#[derive(Serialize)]
pub(crate) struct Report {
    docker: Reading,
    caddy: Reading,
}

#[derive(Serialize)]
struct Reading {
    state: &'static str,
    detail: Option<String>,
}

impl Dependencies {
    pub fn new(docker: PathBuf, caddy: PathBuf) -> Self {
        Self(Arc::new(Probe {
            docker,
            caddy,
            limit: FixedWindow::new(30, Duration::from_secs(60)),
        }))
    }

    pub(crate) fn take(&self) -> Result<(), u64> {
        self.0.limit.take()
    }

    pub(crate) async fn probe(&self) -> Report {
        let (docker, caddy) = tokio::join!(
            docker_probe(&self.0.docker),
            caddy::current_config(&self.0.caddy),
        );
        Report {
            docker,
            caddy: caddy_reading(caddy),
        }
    }

    pub(crate) async fn agent_states(&self) -> Value {
        let report = self.probe().await;
        json!({"docker": report.docker.state, "caddy": report.caddy.state})
    }
}

async fn docker_probe(socket: &Path) -> Reading {
    let response = tokio::time::timeout(Duration::from_secs(3), async {
        let conn = UnixStream::connect(socket)
            .await
            .map_err(RequestError::Io)?;
        get(conn, "/v1.41/version", 1 << 20).await
    })
    .await;
    match response {
        Ok(Ok((_, bytes))) => docker_reading(bytes),
        Ok(Err(error)) => docker_request_error(error),
        Err(_) => docker_request_error(RequestError::Timeout),
    }
}

fn docker_reading(bytes: Bytes) -> Reading {
    let json = if bytes.is_empty() {
        Value::Null
    } else {
        match serde_json::from_slice::<Value>(&bytes) {
            Ok(value) => value,
            Err(_) => {
                return Reading {
                    state: "error",
                    detail: Some("Docker 响应不是有效 JSON".into()),
                };
            }
        }
    };
    let error =
        (!json["ApiVersion"].as_str().is_some_and(supported_api)).then(|| ENGINE_MINIMUM.into());
    Reading {
        state: if error.is_some() { "error" } else { "ok" },
        detail: error,
    }
}

fn docker_request_error(error: RequestError) -> Reading {
    let state = match error {
        RequestError::Io(ref error)
            if matches!(
                error.raw_os_error().map(Errno::from_raw),
                Some(Errno::ENOENT | Errno::EACCES | Errno::ECONNREFUSED)
            ) =>
        {
            "missing"
        }
        _ => "error",
    };
    let detail = if state == "missing" {
        "Docker 未安装或未接通"
    } else {
        match error {
            RequestError::Io(error) if error.kind() == io::ErrorKind::TimedOut => "Docker 请求超时",
            RequestError::Timeout => "Docker 请求超时",
            RequestError::TooLarge => "Docker 响应过大",
            RequestError::Io(_) | RequestError::Protocol => "Docker 连接异常",
        }
    };
    Reading {
        state,
        detail: Some(detail.into()),
    }
}

fn caddy_reading(result: Result<Value, ConfigError>) -> Reading {
    match result {
        Ok(_) => Reading {
            state: "ok",
            detail: None,
        },
        Err(error) => Reading {
            state: if matches!(error, ConfigError::Unavailable) {
                "missing"
            } else {
                "error"
            },
            detail: Some(error.detail()),
        },
    }
}

fn supported_api(version: &str) -> bool {
    let mut parts = version.split('.');
    let number = |text: Option<&str>| {
        text.and_then(|s| s.trim().parse::<f64>().ok())
            .unwrap_or(0.0)
    };
    let major = number(parts.next());
    let minor = number(parts.next());
    major > 1.0 || (major == 1.0 && minor >= 41.0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::StatusCode;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    #[tokio::test]
    async fn hyper_reads_http_over_unix_without_waiting_for_eof() {
        let (client, mut engine) = UnixStream::pair().unwrap();
        let recorded = tokio::spawn(async move {
            let mut received = Vec::new();
            while !received.ends_with(b"\r\n\r\n") {
                received.push(engine.read_u8().await.unwrap());
            }
            let request = String::from_utf8(received).unwrap();
            assert!(request.starts_with("GET /v1.41/version HTTP/1.1\r\n"));
            engine
                .write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Length: 21\r\n\r\n{\"ApiVersion\":\"1.41\"}",
                )
                .await
                .unwrap();
            engine.read_u8().await
        });
        let (_, body) =
            tokio::time::timeout(Duration::from_secs(1), get(client, "/v1.41/version", 128))
                .await
                .unwrap()
                .unwrap();
        let reading = docker_reading(body);
        assert_eq!(reading.state, "ok");
        assert!(reading.detail.is_none());
        assert!(recorded.await.unwrap().is_err());
    }

    #[tokio::test]
    async fn oversized_engine_responses_are_bounded_and_bad_json_is_not_missing() {
        let (client, mut engine) = UnixStream::pair().unwrap();
        let task = tokio::spawn(async move {
            let mut buffer = Vec::new();
            while !buffer.ends_with(b"\r\n\r\n") {
                buffer.push(engine.read_u8().await.unwrap());
            }
            engine.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 32\r\n\r\n01234567890123456789012345678901").await.unwrap();
        });
        assert!(matches!(
            get(client, "/config/", 8).await,
            Err(RequestError::TooLarge)
        ));
        task.await.unwrap();
        let invalid = caddy_reading(caddy::decode_config(StatusCode::OK, b"<html>"));
        assert_eq!(invalid.state, "error");
        assert_eq!(invalid.detail.as_deref(), Some("Caddy 响应不是有效 JSON"));
        let error = caddy_reading(caddy::decode_config(
            StatusCode::FORBIDDEN,
            br#"{"message":"disabled"}"#,
        ));
        assert_eq!(error.detail.as_deref(), Some("disabled"));
        assert_eq!(
            docker_reading(Bytes::from_static(br#"{"ApiVersion":"1.40"}"#))
                .detail
                .as_deref(),
            Some(ENGINE_MINIMUM)
        );
    }
}
