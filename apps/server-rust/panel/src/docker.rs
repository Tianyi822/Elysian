//! Shared Docker views for Web and Agent.
mod identity;
mod inventory;
mod views;

use crate::unix_http::{RequestError, get};
use axum::http::StatusCode;
use futures_util::{StreamExt, stream};
use hyper::body::Bytes;
use nix::errno::Errno;
use serde_json::Value;
use std::{
    fmt,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};
use tokio::net::UnixStream;
pub use views::{Container, Image, Policy};

const API_PREFIX: &str = "/v1.41";
const MAX_LIST: usize = 500;
const INSPECT_CONCURRENCY: usize = 8;
const LIST_TIMEOUT: Duration = Duration::from_secs(10);
const MAX_JSON: usize = 32 * 1024 * 1024;
const API_TOO_LOW: &str = "Docker Engine API 版本过低，需要 1.41 及以上";

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    Demo,
    Host,
    Container,
}

#[derive(Debug)]
pub struct Error {
    message: String,
    observation: bool,
}
type Result<T> = std::result::Result<T, Error>;
impl Error {
    fn message(message: impl Into<String>) -> Self {
        Self { message: message.into(), observation: false }
    }
    fn observation(message: impl Into<String>) -> Self {
        Self { message: message.into(), observation: true }
    }
    pub(crate) fn observation_message(&self) -> Option<&str> {
        self.observation.then_some(self.message.as_str())
    }
}
impl fmt::Display for Error {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        out.write_str(&self.message)
    }
}
impl std::error::Error for Error {}

#[derive(Clone)]
pub struct Docker(Arc<State>);

enum State {
    Demo,
    Disconnected(Error),
    Ready(Service),
}

pub struct Service {
    engine: Engine,
    policy: Policy,
    self_id: String,
    runtime: &'static str,
}

impl Docker {
    pub async fn discover(mode: Mode, socket: PathBuf, policy: Policy) -> Self {
        Self(Arc::new(if mode == Mode::Demo {
            State::Demo
        } else {
            let engine = Engine(socket);
            match engine.version().await {
                Err(error) => State::Disconnected(error),
                Ok(()) => {
                    let (self_id, runtime) = identity::inspect(&engine, mode).await;
                    State::Ready(Service {
                        engine,
                        policy,
                        self_id,
                        runtime,
                    })
                }
            }
        }))
    }

    pub fn service(&self) -> Option<&Service> {
        match &*self.0 {
            State::Ready(service) => Some(service),
            _ => None,
        }
    }

    pub(crate) fn unavailable(&self) -> Option<String> {
        match &*self.0 {
            State::Demo => Some("真实容器管理仅在 Docker 容器内可用".into()),
            State::Disconnected(error) => Some(format!("Docker 服务未就绪：{error}")),
            State::Ready(_) => None,
        }
    }
}

impl Service {
    pub(crate) async fn container_log_tail(&self, id: &str) -> Result<Bytes> {
        let route = format!(
            "/containers/{}/logs?stderr=1&stdout=1&tail=200",
            encode_id(id)
        );
        let (status, body) = tokio::time::timeout(
            Duration::from_secs(15),
            self.engine.bytes(&route, 1024 * 1024),
        )
        .await
        .map_err(|_| Error::message("Docker 请求超时"))??;
        if status == StatusCode::OK {
            Ok(body)
        } else {
            Err(Error::message("读取容器日志失败"))
        }
    }

    pub(crate) async fn inspect_container(&self, id: &str) -> Result<Option<Value>> {
        let route = format!("/containers/{}/json", encode_id(id));
        let response = tokio::time::timeout(
            Duration::from_secs(15),
            self.engine.json(&route, 4 * 1024 * 1024),
        )
        .await
        .map_err(|_| Error::message("Docker 请求超时"))??;
        match response.status {
            StatusCode::OK if response.value["Id"].as_str() == Some(id) => Ok(Some(response.value)),
            StatusCode::OK => Err(Error::message("容器身份核对失败")),
            StatusCode::NOT_FOUND => Ok(None),
            _ => Err(Error::message("读取站点容器失败")),
        }
    }

    pub async fn containers(&self) -> Result<Vec<Container>> {
        self.engine
            .list(Kind::Container, |_, response| {
                views::container(response.value, &response.body, &self.self_id)
            })
            .await
    }

    pub async fn images(&self) -> Result<Vec<Image>> {
        self.engine
            .list(Kind::Image, |summary, response| {
                views::image(summary, response.value)
            })
            .await
    }

    pub fn policy(&self) -> &Policy {
        &self.policy
    }
    pub fn self_id(&self) -> &str {
        &self.self_id
    }
    pub fn panel_runtime(&self) -> &'static str {
        self.runtime
    }
}

struct Engine(PathBuf);
struct Response {
    status: StatusCode,
    value: Value,
    body: Bytes,
}

#[derive(Clone, Copy)]
enum Kind {
    Container,
    Image,
}
impl Kind {
    fn list(self) -> &'static str {
        match self {
            Self::Container => "/containers/json?all=1",
            Self::Image => "/images/json",
        }
    }
    fn resource(self) -> &'static str {
        match self {
            Self::Container => "containers",
            Self::Image => "images",
        }
    }
    fn label(self) -> &'static str {
        match self {
            Self::Container => "容器",
            Self::Image => "镜像",
        }
    }
}

impl Engine {
    async fn bytes(&self, route: &str, max: usize) -> Result<(StatusCode, Bytes)> {
        let uri = format!("{API_PREFIX}{route}");
        let socket = UnixStream::connect(&self.0)
            .await
            .map_err(|error| connection_error(&self.0, &uri, error))?;
        get(socket, &uri, max).await.map_err(|error| match error {
            RequestError::TooLarge => Error::message("Docker 响应过大"),
            RequestError::Timeout => Error::message("Docker 请求超时"),
            RequestError::Io(_) | RequestError::Protocol => Error::message("Docker 连接异常"),
        })
    }

    async fn json(&self, route: &str, max: usize) -> Result<Response> {
        let (status, body) = self.bytes(route, max).await?;
        let value = if body.is_empty() {
            Value::Null
        } else {
            let repaired = elysian_go_compat::repair_json(&body);
            serde_json::from_slice(&repaired)
                .map_err(|_| Error::message("Docker 响应不是有效 JSON"))?
        };
        Ok(Response {
            status,
            value,
            body,
        })
    }

    async fn version(&self) -> Result<()> {
        let response = tokio::time::timeout(Duration::from_secs(3), self.json("/version", 1 << 20))
            .await
            .map_err(|_| Error::message("Docker 请求超时"))??;
        if response.value["ApiVersion"]
            .as_str()
            .is_some_and(supported_api)
        {
            Ok(())
        } else {
            Err(Error::message(API_TOO_LOW))
        }
    }

    async fn list<T>(
        &self,
        kind: Kind,
        map: impl Fn(Value, Response) -> Result<T> + Sync,
    ) -> Result<Vec<T>> {
        tokio::time::timeout(LIST_TIMEOUT, async {
            let response = self.json(kind.list(), MAX_JSON).await?;
            let label = kind.label();
            if !response.status.is_success() {
                return Err(Error::message(format!(
                    "获取{label}列表失败（HTTP {}）",
                    response.status.as_u16()
                )));
            }
            let Value::Array(summaries) = response.value else {
                return Err(Error::message(format!("{label}列表格式无效")));
            };
            if summaries.len() > MAX_LIST {
                return Err(Error::message(format!("{label}数量超过上限 {MAX_LIST}")));
            }
            let mut queued = Vec::with_capacity(summaries.len());
            for (index, summary) in summaries.into_iter().enumerate() {
                let id = summary["Id"]
                    .as_str()
                    .filter(|id| !id.is_empty())
                    .ok_or_else(|| Error::message(format!("{label}摘要缺少 Id")))?;
                let path = format!("/{}/{}/json", kind.resource(), encode_id(id));
                queued.push((index, path, summary));
            }
            let project = &map;
            let mut results =
                stream::iter(queued.into_iter().map(|(index, path, summary)| async move {
                    let response = self.json(&path, MAX_JSON).await?;
                    if !response.status.is_success() {
                        return Err(Error::message(format!(
                            "获取{label}详情失败（HTTP {}）",
                            response.status.as_u16()
                        )));
                    }
                    project(summary, response).map(|value| (index, value))
                }))
                .buffer_unordered(INSPECT_CONCURRENCY);
            let mut output = Vec::new();
            let mut error = None;
            while let Some(result) = results.next().await {
                match result {
                    Ok(item) => output.push(item),
                    Err(cause) => {
                        error.get_or_insert(cause);
                    }
                }
            }
            if let Some(error) = error {
                return Err(error);
            }
            output.sort_unstable_by_key(|(index, _)| *index);
            Ok(output.into_iter().map(|(_, item)| item).collect())
        })
        .await
        .map_err(|_| Error::message("Docker 列表请求超时"))?
    }
}

fn encode_id(id: &str) -> String {
    use std::fmt::Write;
    let mut result = String::new();
    for byte in id.bytes() {
        if byte.is_ascii_alphanumeric() || b"-_.!~*'()".contains(&byte) {
            result.push(char::from(byte));
        } else {
            write!(&mut result, "%{byte:02X}").expect("encoding into a String");
        }
    }
    result
}

fn connection_error(socket: &Path, uri: &str, error: std::io::Error) -> Error {
    let cause = error
        .raw_os_error()
        .map(|errno| Errno::from_raw(errno).desc().to_ascii_lowercase())
        .unwrap_or_else(|| error.to_string());
    Error::message(format!(
        "Get \"http://localhost{uri}\": dial unix {}: connect: {cause}",
        socket.display()
    ))
}

pub(crate) fn supported_api(value: &str) -> bool {
    fn part(value: &str) -> Option<u64> {
        value
            .bytes()
            .all(|byte| byte.is_ascii_digit())
            .then(|| value.parse().ok())
            .flatten()
    }
    let mut parts = value.split('.');
    matches!((parts.next().and_then(part),part(parts.next().unwrap_or("0"))),
        (Some(major),Some(minor)) if major>1 || (major==1 && minor>=41))
}
