//! Shared Docker views for Web and Agent.
pub(crate) mod agent_creation;
pub(crate) mod agent_service;
mod container_create;
pub(crate) mod container_exec;
mod container_mutations;
pub(crate) mod container_operations;
pub(crate) mod container_update;
pub(crate) mod database_access;
mod events;
mod identity;
mod image_mutations;
pub(crate) mod image_tasks;
mod inventory;
mod logs;
mod published_ports;
mod pull_progress;
pub(crate) mod recreate;
mod registry;
mod registry_catalog;
mod registry_probe;
mod stats;
mod targets;
pub(crate) mod terminal;
mod views;
mod website_build;
mod website_containers;
mod website_fetch;

use crate::firewall::ContainerFirewall;
use crate::unix_http::{self, RequestError, StreamResponse};
use axum::http::{Method, StatusCode};
pub(crate) use container_mutations::{
    ContainerMutation, LifecycleFailure, MutationAccess, MutationReply, valid_web_id,
};
use futures_util::{Stream, StreamExt, stream};
use hyper::body::Bytes;
use nix::errno::Errno;
pub(crate) use published_ports::PublishedPort;
pub(crate) use published_ports::check_install_ports;
pub(crate) use pull_progress::Progress as PullProgress;
use serde_json::{Value, value::RawValue};
use std::{
    convert::Infallible,
    fmt, io,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};
use tokio::{net::UnixStream, sync::Mutex};
use tokio_util::sync::CancellationToken;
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
    agent_kind: Option<AgentErrorKind>,
    status: StatusCode,
}

#[derive(Clone, Copy, Debug)]
pub(crate) enum AgentErrorKind {
    Observation,
    Rejected,
    InvalidRequest,
    Logs,
    RegistryQuery,
}

type Result<T> = std::result::Result<T, Error>;
impl Error {
    fn message(message: impl Into<String>) -> Self {
        Self::http(StatusCode::INTERNAL_SERVER_ERROR, message)
    }
    fn http(status: StatusCode, message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            agent_kind: None,
            status,
        }
    }
    fn observation(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            agent_kind: Some(AgentErrorKind::Observation),
            status: StatusCode::INTERNAL_SERVER_ERROR,
        }
    }
    pub(crate) fn rejected(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            agent_kind: Some(AgentErrorKind::Rejected),
            status: StatusCode::BAD_REQUEST,
        }
    }
    fn invalid_request(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            agent_kind: Some(AgentErrorKind::InvalidRequest),
            status: StatusCode::BAD_REQUEST,
        }
    }
    fn logs() -> Self {
        Self {
            message: "读取容器日志失败".into(),
            agent_kind: Some(AgentErrorKind::Logs),
            status: StatusCode::INTERNAL_SERVER_ERROR,
        }
    }
    pub(crate) fn registry_query(_: Self) -> Self {
        Self {
            message: "镜像源查询不可用；可用 docker_registry_list 选择其他源，已知镜像名可直接查询版本；搜索不可用不表示镜像不存在".into(),
            agent_kind: Some(AgentErrorKind::RegistryQuery),
            status: StatusCode::INTERNAL_SERVER_ERROR,
        }
    }
    pub(crate) fn business(&self) -> Option<(AgentErrorKind, &str)> {
        self.agent_kind.map(|kind| (kind, self.message.as_str()))
    }
    pub(crate) fn status(&self) -> StatusCode {
        self.status
    }
}
impl fmt::Display for Error {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        out.write_str(&self.message)
    }
}
impl std::error::Error for Error {}

#[derive(Clone)]
pub struct Docker(Arc<State>, Mode);

enum State {
    Demo,
    Disconnected(Error, Engine),
    Ready(Box<Service>),
}

pub struct Service {
    engine: Engine,
    events: events::Events,
    image_pull: Mutex<()>,
    pull_tasks: Option<Arc<image_tasks::PullTasks>>,
    mutations: Option<Arc<container_mutations::Mutations>>,
    recreate_plans: recreate::Plans,
    firewall: Option<ContainerFirewall>,
    stop: CancellationToken,
    policy: Policy,
    self_id: String,
    runtime: &'static str,
}

impl Docker {
    pub async fn discover(mode: Mode, socket: PathBuf, policy: Policy) -> Self {
        Self::discover_inner(mode, socket, policy, None).await
    }

    pub(crate) async fn discover_with_state(
        mode: Mode,
        socket: PathBuf,
        policy: Policy,
        root: &Path,
        provision: Arc<dyn crate::task_records::ContainerProvisionGuard>,
    ) -> Self {
        let mutations = container_mutations::Mutations::new(root, provision);
        Self::discover_inner(mode, socket, policy, Some((Arc::new(mutations), root))).await
    }

    async fn discover_inner(
        mode: Mode,
        socket: PathBuf,
        policy: Policy,
        state: Option<(Arc<container_mutations::Mutations>, &Path)>,
    ) -> Self {
        let state = if mode == Mode::Demo {
            State::Demo
        } else {
            let engine = Engine(socket);
            match engine.version().await {
                Err(error) => State::Disconnected(error, engine),
                Ok(()) => {
                    let (mutations, firewall, pull_tasks) =
                        state.map_or((None, None, None), |(mutations, root)| {
                            let firewall = (mode == Mode::Host && cfg!(target_os = "linux"))
                                .then(|| ContainerFirewall::new(engine.clone(), root));
                            (
                                Some(mutations),
                                firewall,
                                Some(Arc::new(image_tasks::PullTasks::new(root))),
                            )
                        });
                    let (self_id, runtime) = identity::inspect(&engine, mode).await;
                    match events::Events::new(engine.clone(), self_id.clone()) {
                        Ok(events) => State::Ready(Box::new(Service {
                            engine,
                            events,
                            image_pull: Mutex::default(),
                            pull_tasks,
                            mutations,
                            recreate_plans: recreate::Plans::default(),
                            firewall,
                            stop: CancellationToken::new(),
                            policy,
                            self_id,
                            runtime,
                        })),
                        Err(error) => {
                            State::Disconnected(Error::message(error.to_string()), engine)
                        }
                    }
                }
            }
        };
        Self(Arc::new(state), mode)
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
            State::Disconnected(error, _) => Some(format!("Docker 服务未就绪：{error}")),
            State::Ready(_) => None,
        }
    }

    pub(crate) fn mode(&self) -> Mode {
        self.1
    }

    pub(crate) async fn published_ports(&self) -> io::Result<Vec<PublishedPort>> {
        match &*self.0 {
            State::Demo => Err(io::Error::other("Docker Engine 未装配")),
            State::Disconnected(_, engine) => engine.running_ports().await,
            State::Ready(service) => service.engine.running_ports().await,
        }
    }

    pub(crate) async fn watch_firewall(&self, stop: CancellationToken, logs: crate::logs::Logs) {
        let Some(firewall) = self.service().and_then(|service| service.firewall.as_ref()) else {
            return;
        };
        let mut tick = tokio::time::interval(Duration::from_secs(30));
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let mut last_error = None;
        loop {
            tokio::select! {
                biased;
                _ = stop.cancelled() => return,
                _ = tick.tick() => (),
            }
            let failure = firewall
                .reconcile(Duration::from_secs(25))
                .await
                .err()
                .map(|failure| failure.to_string());
            if !stop.is_cancelled()
                && failure != last_error
                && let Some(message) = &failure
            {
                logs.runtime(
                    "warn",
                    "docker.firewall",
                    &format!("Docker 放行规则清理未确认：{message}"),
                );
            }
            last_error = failure;
        }
    }

    pub(crate) async fn close(&self) {
        if let Some(service) = self.service() {
            service.stop.cancel();
            tokio::join!(
                service.events.close(),
                async {
                    if let Some(mutations) = &service.mutations {
                        mutations.close().await;
                    }
                },
                async {
                    if let Some(pulls) = &service.pull_tasks {
                        pulls.close().await;
                    }
                }
            );
        }
    }
}

impl Service {
    pub(crate) async fn check_build_registry(host: &str) -> Result<()> {
        registry::allow_image_registry(host).await.map(|_| ())
    }

    pub(crate) async fn build_repository_occupied(&self, repository: &str) -> Result<bool> {
        let images = self.build_repository_images(repository).await?;
        Ok(images
            .iter()
            .any(|image| image["Labels"]["elysian.managed"] != "true"))
    }

    pub(crate) async fn build_repository_images(&self, repository: &str) -> Result<Vec<Value>> {
        let filters = serde_json::json!({"reference": [repository]}).to_string();
        let query: String = form_urlencoded::Serializer::new(String::new())
            .append_pair("filters", &filters)
            .finish();
        let response = inventory::within_deadline(
            self.engine.json(&format!("/images/json?{query}"), 32 << 20),
        )
        .await?;
        if response.status != StatusCode::OK {
            return Err(Error::message(format!(
                "查询镜像占用失败（HTTP {}）",
                response.status.as_u16()
            )));
        }
        let tagged = format!("{repository}:");
        let items = match response.value {
            Value::Null => Vec::new(),
            Value::Array(items) => items,
            _ => return Err(Error::message("查询镜像占用响应无效")),
        };
        Ok(items
            .into_iter()
            .filter(|image| {
                image["RepoTags"].as_array().is_some_and(|tags| {
                    tags.iter()
                        .filter_map(Value::as_str)
                        .any(|tag| tag == repository || tag.starts_with(&tagged))
                })
            })
            .collect())
    }

    pub(crate) async fn start_workspace_build(
        &self,
        query: &str,
        tar: tokio::fs::File,
        length: u64,
    ) -> Result<StreamResponse> {
        let uri = format!("{API_PREFIX}/build?{query}");
        let stream = self.engine.connect(&uri).await?;
        unix_http::stream_tar(stream, &uri, tar, length)
            .await
            .map_err(transport_error)
    }

    pub(crate) async fn workspace_build_image(&self, reference: &str) -> Result<String> {
        let response = self
            .engine
            .json(&format!("/images/{reference}/json"), 4 << 20)
            .await
            .map_err(|err| Error::message(format!("构建完成后回查产物镜像失败：{err}")))?;
        if response.status != StatusCode::OK && response.status != StatusCode::NOT_FOUND {
            return Err(Error::message(format!(
                "构建完成后回查产物镜像失败（HTTP {}）",
                response.status.as_u16()
            )));
        }
        response.value["Id"]
            .as_str()
            .filter(|id| response.status == StatusCode::OK && !id.is_empty())
            .map(str::to_owned)
            .ok_or_else(|| Error::message("构建完成但未找到产物镜像"))
    }

    pub(crate) async fn delete_workspace_build_tag(&self, reference: &str) -> Result<()> {
        let (status, _) = inventory::within_deadline(self.engine.request(
            Method::DELETE,
            &format!("/images/{reference}"),
            1 << 20,
        ))
        .await?;
        if matches!(status, StatusCode::OK | StatusCode::NO_CONTENT) {
            Ok(())
        } else {
            Err(Error::message(format!(
                "HTTP {}，镜像可能正在使用，已保留",
                status.as_u16()
            )))
        }
    }
    pub(crate) fn event_stream(
        &self,
        last: &str,
    ) -> Option<impl Stream<Item = std::result::Result<Bytes, Infallible>> + use<>> {
        self.events.subscribe(last)
    }

    pub(crate) async fn agent_image_inspect(&self, id: &str) -> Result<Image> {
        inventory::within_deadline(async {
            let id = id.strip_prefix("sha256:").unwrap_or(id);
            validate_object_id(id).map_err(Error::invalid_request)?;
            let response = self
                .engine
                .json(&format!("/images/{id}/json"), MAX_JSON)
                .await?;
            if response.status == StatusCode::NOT_FOUND {
                return Err(Error::invalid_request("镜像不存在，删除失败"));
            }
            if !response.status.is_success() {
                return Err(Error::message("读取镜像详情失败"));
            }
            let image = views::image(Value::Null, response.value)?;
            if image.id != id {
                return Err(Error::message("镜像详情与请求 ID 不匹配"));
            }
            Ok(image)
        })
        .await
    }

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
            _ => Err(Error::message("读取容器详情失败")),
        }
    }

    pub(crate) async fn set_website_container_running(
        &self,
        id: &str,
        running: bool,
    ) -> Result<()> {
        let (route, action) = if running {
            ("start", "启动")
        } else {
            ("stop?t=10", "停止")
        };
        let route = format!("/containers/{}/{route}", encode_id(id));
        let response = tokio::time::timeout(
            Duration::from_secs(15),
            self.engine.json_request(Method::POST, &route, 1024 * 1024),
        )
        .await
        .map_err(|_| Error::message("Docker 请求超时"))??;
        match response.status {
            StatusCode::NO_CONTENT | StatusCode::NOT_MODIFIED | StatusCode::OK => Ok(()),
            StatusCode::NOT_FOUND => Err(Error::http(
                StatusCode::NOT_FOUND,
                "站点容器已不存在，请删除站点后重建",
            )),
            status => {
                let fallback = format!("HTTP {}", status.as_u16());
                let detail = image_mutations::engine_message(&response.value, &fallback);
                Err(Error::message(format!("{action}站点容器失败：{detail}")))
            }
        }
    }

    pub async fn containers(&self) -> Result<Vec<Container>> {
        self.engine
            .list(Kind::Container, |_, response| {
                views::container(&response.value, &response.body, &self.self_id)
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

pub(crate) fn registry_presets() -> &'static RawValue {
    serde_json::from_str(include_str!(
        "../../../../packages/foundation/contracts/src/container/registry-presets.json"
    ))
    .expect("valid bundled Docker registry presets")
}

#[derive(Clone)]
pub(crate) struct Engine(PathBuf);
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
        self.request(Method::GET, route, max).await
    }

    async fn request(
        &self,
        method: Method,
        route: &str,
        max: usize,
    ) -> Result<(StatusCode, Bytes)> {
        self.request_body(method, route, max, None).await
    }

    async fn request_body(
        &self,
        method: Method,
        route: &str,
        max: usize,
        body: Option<Bytes>,
    ) -> Result<(StatusCode, Bytes)> {
        let uri = format!("{API_PREFIX}{route}");
        let socket = self.connect(&uri).await?;
        unix_http::request_body(socket, method, &uri, max, body)
            .await
            .map_err(transport_error)
    }

    async fn open_stream(&self, method: Method, route: &str) -> Result<StreamResponse> {
        let uri = format!("{API_PREFIX}{route}");
        let socket = self.connect(&uri).await?;
        unix_http::open_stream(socket, method, &uri)
            .await
            .map_err(transport_error)
    }

    async fn connect(&self, uri: &str) -> Result<UnixStream> {
        UnixStream::connect(&self.0)
            .await
            .map_err(|error| connection_error(&self.0, uri, error))
    }

    async fn json(&self, route: &str, max: usize) -> Result<Response> {
        self.json_request(Method::GET, route, max).await
    }

    async fn json_request(&self, method: Method, route: &str, max: usize) -> Result<Response> {
        self.json_request_body(method, route, max, None).await
    }

    async fn json_request_body(
        &self,
        method: Method,
        route: &str,
        max: usize,
        body: Option<Bytes>,
    ) -> Result<Response> {
        let (status, body) = self.request_body(method, route, max, body).await?;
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

fn transport_error(error: RequestError) -> Error {
    match error {
        RequestError::TooLarge => Error::message("Docker 响应过大"),
        RequestError::Timeout => Error::message("Docker 请求超时"),
        RequestError::Io(_) | RequestError::Protocol => Error::message("Docker 连接异常"),
    }
}

fn query(params: &[(&str, &str)]) -> String {
    form_urlencoded::Serializer::new(String::new())
        .extend_pairs(params)
        .finish()
}

fn validate_object_id(id: &str) -> std::result::Result<(), &'static str> {
    if id.len() != 64 {
        return Err("Docker 详情查询必须使用列表返回的完整对象 ID");
    }
    if !inventory::valid_container_id(id) {
        return Err("Docker 对象 ID 无效");
    }
    Ok(())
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
