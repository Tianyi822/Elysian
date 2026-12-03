use crate::startup::network::{default_ports, read_ports};
use percent_encoding::{NON_ALPHANUMERIC, utf8_percent_encode};
use reqwest::{Client, Method, Response, StatusCode, header};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use std::{error::Error as _, fmt, io, path::Path, time::Duration};

#[derive(Debug)]
pub(super) enum Error {
    Transport(reqwest::Error),
    Status(StatusCode, String),
    Response(String),
}

impl Error {
    pub(super) fn status(&self) -> Option<StatusCode> {
        match self {
            Self::Status(status, _) => Some(*status),
            _ => None,
        }
    }

    pub(super) fn disconnected(&self) -> bool {
        matches!(self, Self::Transport(_))
    }

    fn refused(&self) -> bool {
        let Self::Transport(error) = self else {
            return false;
        };
        let mut cause = error.source();
        while let Some(error) = cause {
            if error
                .downcast_ref::<io::Error>()
                .is_some_and(|error| error.kind() == io::ErrorKind::ConnectionRefused)
            {
                return true;
            }
            cause = error.source();
        }
        false
    }
}

impl fmt::Display for Error {
    fn fmt(&self, output: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Transport(error) => write!(output, "面板连接异常：{error}"),
            Self::Status(status, message) if message.is_empty() => {
                write!(output, "面板返回 {status}")
            }
            Self::Status(_, message) | Self::Response(message) => output.write_str(message),
        }
    }
}

impl std::error::Error for Error {}

fn client(timeout: Duration) -> Result<Client, Error> {
    Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .retry(reqwest::retry::never())
        .timeout(timeout)
        .build()
        .map_err(Error::Transport)
}

#[derive(Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub(super) struct Health {
    pub(super) ok: bool,
    pub(super) commit: String,
    ports: HealthPorts,
}

#[derive(Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct HealthPorts {
    backend_port: u16,
}

pub(super) async fn discover(home: &Path) -> Result<Option<(String, Health)>, Error> {
    let port = read_ports(home)
        .map_err(|error| Error::Response(error.to_string()))?
        .backend_port;
    let fallback = default_ports().backend_port;
    let http = client(Duration::from_millis(1200))?;
    for candidate in [Some(port), (port != fallback).then_some(fallback)]
        .into_iter()
        .flatten()
    {
        let base = format!("http://127.0.0.1:{candidate}");
        let result = async {
            let reply = checked(
                http.get(format!("{base}/api/health"))
                    .header(header::ORIGIN, &base)
                    .send()
                    .await
                    .map_err(Error::Transport)?,
            )
            .await?;
            if reply.status() != StatusCode::OK {
                return Err(Error::Status(reply.status(), String::new()));
            }
            decode::<Health>(reply, 64 << 10).await
        }
        .await;
        match result {
            Err(error) if error.refused() => continue,
            Err(error) => return Err(error),
            Ok(health) => {
                let actual = health.ports.backend_port;
                let base = if actual == 0 {
                    base
                } else {
                    format!("http://127.0.0.1:{actual}")
                };
                return Ok(Some((base, health)));
            }
        }
    }
    Ok(None)
}

pub(super) struct Panel {
    pub(super) base: String,
    pub(super) cookie: String,
    http: Client,
}

impl Panel {
    pub(super) fn new(base: String) -> Result<Self, Error> {
        Ok(Self {
            base,
            cookie: String::new(),
            http: client(Duration::from_secs(30))?,
        })
    }

    pub(super) async fn authenticate(
        &mut self,
        username: &str,
        password: &str,
    ) -> Result<(), Error> {
        let response = self
            .request(Method::POST, "/api/auth/login", &[])
            .header(header::CONTENT_TYPE, "application/json")
            .body(
                serde_json::json!({"username": username, "password": password, "client": "cli"})
                    .to_string(),
            )
            .send()
            .await
            .map_err(Error::Transport)?;
        let response = checked(response).await?;
        let cookie = response
            .headers()
            .get_all(header::SET_COOKIE)
            .iter()
            .filter_map(|value| value.to_str().ok())
            .filter_map(|value| value.split(';').next())
            .find_map(|pair| {
                pair.trim()
                    .strip_prefix("elysian_session=")
                    .filter(|value| !value.is_empty())
            })
            .map(str::to_owned);
        if !decode::<Health>(response, 4 << 20).await?.ok {
            return Err(Error::Response("登录响应异常：面板未确认成功".into()));
        }
        self.cookie = cookie.ok_or_else(|| Error::Response("登录响应缺少会话 Cookie".into()))?;
        Ok(())
    }

    pub(super) async fn session(&self) -> Result<bool, Error> {
        #[derive(Deserialize)]
        struct Session {
            #[serde(default)]
            authenticated: bool,
        }
        match self
            .get::<Session>("/api/auth/session", &[("passive", "1")])
            .await
        {
            Ok(session) => Ok(session.authenticated),
            Err(error) if error.status() == Some(StatusCode::UNAUTHORIZED) => Ok(false),
            Err(error) => Err(error),
        }
    }

    pub(super) async fn by_request(&self, id: &str) -> Result<Option<Task>, Error> {
        let path = format!("/api/panel/tasks/by-request/{}", escaped(id));
        match self.get(&path, &[]).await {
            Ok(task) => Ok(Some(task)),
            Err(error) if error.status() == Some(StatusCode::NOT_FOUND) => Ok(None),
            Err(error) => Err(error),
        }
    }

    pub(super) async fn report(&self, id: &str, offset: u64) -> Result<TaskReport, Error> {
        self.get(
            &format!("/api/panel/tasks/{}", escaped(id)),
            &[("offset", &offset.to_string())],
        )
        .await
    }

    pub(super) async fn retry_registration(&self, id: &str) -> Result<Task, Error> {
        self.post(
            &format!("/api/panel/tasks/{}/cli-registration/retry", escaped(id)),
            &serde_json::json!({}),
        )
        .await
    }

    pub(super) async fn get<T: DeserializeOwned>(
        &self,
        path: &str,
        query: &[(&str, &str)],
    ) -> Result<T, Error> {
        decode(
            checked(
                self.request(Method::GET, path, query)
                    .send()
                    .await
                    .map_err(Error::Transport)?,
            )
            .await?,
            4 << 20,
        )
        .await
    }

    pub(super) async fn post<T: DeserializeOwned>(
        &self,
        path: &str,
        data: &impl Serialize,
    ) -> Result<T, Error> {
        let body = serde_json::to_vec(data).map_err(|error| Error::Response(error.to_string()))?;
        let response = self
            .request(Method::POST, path, &[])
            .header(header::CONTENT_TYPE, "application/json")
            .body(body)
            .send()
            .await
            .map_err(Error::Transport)?;
        decode(checked(response).await?, 4 << 20).await
    }

    fn request(
        &self,
        method: Method,
        path: &str,
        query: &[(&str, &str)],
    ) -> reqwest::RequestBuilder {
        let request = self
            .http
            .request(method, format!("{}{path}", self.base))
            .query(query)
            .header(header::ORIGIN, &self.base);
        if self.cookie.is_empty() {
            request
        } else {
            request.header(header::COOKIE, format!("elysian_session={}", self.cookie))
        }
    }
}

fn escaped(id: &str) -> impl fmt::Display + '_ {
    utf8_percent_encode(id, NON_ALPHANUMERIC)
}

async fn checked(response: Response) -> Result<Response, Error> {
    let status = response.status();
    if status.is_success() {
        return Ok(response);
    }
    #[derive(Deserialize)]
    struct Failure {
        #[serde(default, alias = "error")]
        message: String,
    }
    let message = decode::<Failure>(response, 64 << 10)
        .await
        .map(|failure| failure.message)
        .unwrap_or_default();
    Err(Error::Status(status, message))
}

async fn decode<T: DeserializeOwned>(mut response: Response, limit: usize) -> Result<T, Error> {
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(Error::Transport)? {
        if chunk.len() > limit - bytes.len() {
            return Err(Error::Response("面板响应超过大小上限".into()));
        }
        bytes.extend_from_slice(&chunk);
    }
    serde_json::from_slice(&bytes)
        .map_err(|error| Error::Response(format!("面板响应解析失败：{error}")))
}

#[derive(Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub(super) struct Info {
    pub(super) available: bool,
    pub(super) reason: String,
    pub(super) active_task: Option<Task>,
    pub(super) update_delivery: String,
    pub(super) resource_preflight_version: u32,
}

#[derive(Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub(super) struct Update {
    pub(super) available: bool,
    pub(super) source: String,
    pub(super) channel: String,
    pub(super) release_tag: String,
    pub(super) current_commit: String,
    pub(super) target_commit: String,
    pub(super) message: String,
}

#[derive(Default, Deserialize, Serialize)]
#[serde(default, rename_all = "camelCase")]
pub(super) struct UpdateInput {
    pub(super) source: String,
    pub(super) channel: String,
    pub(super) target_commit: String,
    pub(super) release_tag: String,
    pub(super) request_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) resource_plan: Option<ResourcePlan>,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct ResourcePlan {
    pub(super) preflight_id: String,
    pub(super) targets: Vec<String>,
    pub(super) stop_panel: bool,
}

#[derive(Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub(super) struct Task {
    pub(super) id: String,
    pub(super) kind: String,
    pub(super) state: String,
    pub(super) phase: String,
    pub(super) target_commit: String,
    pub(super) error: String,
    pub(super) cli_registration: Option<Registration>,
}

#[derive(Default, Deserialize)]
#[serde(default)]
pub(super) struct Registration {
    pub(super) status: String,
    pub(super) error: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct TaskReport {
    pub(super) task: Task,
    pub(super) logs: String,
    pub(super) next_offset: u64,
    pub(super) has_more: bool,
}
