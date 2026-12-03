mod agent;
mod assets;
mod container_apps;
mod databases;
mod docker;
mod files;
mod firewall;
mod panel_operations;
mod ssh;
mod terminals;
mod users;
mod websites;

use crate::{
    auth::{Auth, Change, ChangeError, Session},
    container_apps::Service as ContainerApps,
    gateway::{self, Gateway, TrustedPeer, panel_ip_host},
    logs::{Audit, Error as LogError, Kind as LogKind, Logs},
    maintenance::{Error as MaintenanceError, Maintenance, Permit},
    metrics::{Metrics, range_ms},
    platform::{dependencies::Dependencies, memory},
    websites::Websites,
};
pub use assets::Assets;
use axum::{
    Json, Router,
    body::{Body, Bytes, to_bytes},
    extract::{ConnectInfo, Request, State},
    http::{HeaderMap, HeaderValue, Method, StatusCode, header, uri::Authority},
    middleware::{self, Next},
    response::{IntoResponse, Response},
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{io, net::SocketAddr, path::Path, sync::Arc};

#[derive(Clone, Copy, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Ports {
    pub frontend_port: u16,
    pub backend_port: u16,
}

#[derive(Clone, Copy)]
pub enum Entry {
    Public,
    Private,
    Single,
}

#[derive(Clone, Copy)]
struct Ingress {
    entry: Entry,
    frontend_port: u16,
}

#[derive(Clone)]
pub struct Panel {
    auth: Auth,
    assets: Assets,
    ports: Ports,
    commit: String,
    metrics: Option<Metrics>,
    logs: Option<Logs>,
    dependencies: Option<Dependencies>,
    docker: Option<crate::docker::Docker>,
    container_apps: Option<Arc<ContainerApps>>,
    firewall: Option<crate::firewall::Service>,
    ssh: Option<crate::security::ssh::Ssh>,
    users: Option<crate::security::users::Users>,
    files: Option<crate::files::Files>,
    sqlite: Option<std::sync::Arc<crate::database::sqlite::Sqlite>>,
    container_databases: Option<std::sync::Arc<crate::database::containers::Service>>,
    websites: Option<Arc<Websites>>,
    maintenance: Maintenance,
    maintenance_guard: bool,
    terminals: Option<crate::terminals::Registry>,
    agent: agent::Agent,
}

impl Panel {
    pub fn open(
        state_dir: &Path,
        dev_auth: bool,
        secure_cookie: bool,
        assets: Assets,
        ports: Ports,
        commit: String,
    ) -> io::Result<Self> {
        Ok(Self {
            auth: Auth::open(state_dir, dev_auth, secure_cookie)?,
            assets,
            ports,
            commit,
            metrics: None,
            logs: None,
            dependencies: None,
            docker: None,
            container_apps: None,
            firewall: None,
            ssh: None,
            users: None,
            files: None,
            sqlite: None,
            container_databases: None,
            websites: None,
            maintenance: Maintenance::new(state_dir),
            maintenance_guard: false,
            terminals: None,
            agent: agent::Agent::default(),
        })
    }

    pub fn with_metrics(mut self, metrics: Metrics) -> Self {
        self.metrics = Some(metrics);
        self
    }

    pub fn with_logs(mut self, logs: Logs) -> Self {
        self.logs = Some(logs);
        self
    }

    pub fn with_docker(mut self, docker: crate::docker::Docker) -> Self {
        self.agent.docker = Some(docker.clone());
        self.docker = Some(docker);
        self
    }

    pub(crate) fn with_container_apps(mut self, service: Arc<ContainerApps>) -> Self {
        self.container_apps = Some(service);
        self
    }

    pub(crate) fn with_firewall(mut self, firewall: Option<crate::firewall::Service>) -> Self {
        self.firewall = firewall;
        self
    }

    pub(crate) fn with_users(mut self, users: Option<crate::security::users::Users>) -> Self {
        self.users = users;
        self
    }

    pub(crate) fn with_ssh(mut self, ssh: Option<crate::security::ssh::Ssh>) -> Self {
        self.ssh = ssh;
        self
    }

    pub(crate) fn with_files(mut self, files: crate::files::Files) -> Self {
        self.files = Some(files);
        self
    }

    pub(crate) fn with_websites(mut self, websites: Arc<Websites>) -> Self {
        self.websites = Some(websites);
        self
    }

    pub fn with_sqlite(
        mut self,
        root: &Path,
        options: crate::sqlite_worker::process::Options,
    ) -> Self {
        self.sqlite = Some(std::sync::Arc::new(crate::database::sqlite::Sqlite::new(
            root, options,
        )));
        self
    }

    pub fn with_container_databases(self, root: &Path, docker: crate::docker::Docker) -> Self {
        let service =
            crate::database::containers::Service::new(root, docker, self.firewall.clone())
                .map(std::sync::Arc::new);
        self.with_database_service(service)
    }

    pub(crate) fn with_database_service(
        mut self,
        service: Option<std::sync::Arc<crate::database::containers::Service>>,
    ) -> Self {
        self.container_databases = service;
        self
    }

    pub(crate) fn with_agent_task_recovery(
        mut self,
        recovery: Option<std::sync::Arc<dyn crate::harness::reconciliation::DomainTasks>>,
    ) -> Self {
        self.agent.recovery = recovery;
        self
    }

    pub fn with_dependencies(mut self, dependencies: Dependencies) -> Self {
        self.dependencies = Some(dependencies);
        self
    }

    pub fn with_maintenance(mut self, maintenance: Maintenance) -> Self {
        self.maintenance = maintenance;
        self.maintenance_guard = true;
        self
    }

    pub(crate) fn with_terminals(mut self) -> Self {
        self.terminals = Some(crate::terminals::Registry::new(self.auth.clone()));
        self
    }

    pub(crate) async fn close_terminals(&self) -> io::Result<()> {
        if let Some(terminals) = &self.terminals {
            terminals.shutdown().await?;
        }
        Ok(())
    }

    pub fn with_agent(mut self, service: crate::harness::batch::pool::BatchService) -> Self {
        self.agent.batch = Some(service);
        self
    }

    pub(crate) fn with_mcp(mut self, store: Arc<crate::mcp::Store>) -> Self {
        self.agent.mcp = Some(store);
        self
    }

    pub(crate) fn with_mcp_engine(mut self, engine: elysian_execution::engine::Engine) -> Self {
        self.agent.mcp_engine = Some(engine);
        self
    }

    pub(crate) fn with_skills(mut self, store: Arc<crate::skills::Store>) -> Self {
        self.agent.skills = Some(store);
        self
    }

    pub(crate) fn with_execution_config(
        mut self,
        store: Arc<crate::execution_config::Store>,
    ) -> Self {
        self.agent.execution = Some(store);
        self
    }

    pub(crate) async fn close_skills(&self) {
        if let Some(store) = &self.agent.skills {
            store.close().await;
        }
    }

    pub fn with_chat_snapshot(mut self, resolver: crate::harness::chat::SnapshotResolver) -> Self {
        self.agent.chat_snapshot = Some(resolver);
        self
    }

    pub(crate) fn with_chat_environment(
        mut self,
        resolver: crate::harness::chat::EnvironmentResolver,
    ) -> Self {
        self.agent.chat_environment = Some(resolver);
        self
    }

    pub(crate) fn with_agent_tool_catalog(
        mut self,
        resolver: crate::harness::chat::ToolCatalogResolver,
    ) -> Self {
        self.agent.tool_catalog = Some(resolver);
        self
    }

    pub fn with_model_runtime(
        mut self,
        runtime: &crate::harness::model_runtime::ModelRuntime,
    ) -> Self {
        self.agent.drafts = runtime.drafts();
        self
    }

    pub fn with_model_profiles(mut self, store: crate::harness::model::Store) -> Self {
        self.agent.models = Some(agent::Models::new(store));
        self
    }

    pub fn router(&self, entry: Entry) -> Router {
        Router::new()
            .fallback(route)
            .with_state((
                self.clone(),
                Ingress {
                    entry,
                    frontend_port: self.ports.frontend_port,
                },
            ))
            .layer(middleware::from_fn(with_request_id))
    }

    pub(crate) fn private_router(&self, gateway: Gateway) -> Router {
        self.router(Entry::Private).layer(middleware::from_fn(
            move |mut req: Request, next: Next| {
                gateway.accept_private(&mut req);
                next.run(req)
            },
        ))
    }
}

async fn with_request_id(req: Request, next: Next) -> Response {
    const REQUEST_ID: &str = "x-request-id";
    let supplied = req.headers().get(REQUEST_ID).filter(|value| {
        let bytes = value.as_bytes();
        (1..=128).contains(&bytes.len()) && bytes.iter().all(u8::is_ascii_graphic)
    });
    let id = if let Some(value) = supplied {
        value.clone()
    } else {
        let mut bytes = [0; 8];
        if getrandom::fill(&mut bytes).is_err() {
            return internal();
        }
        HeaderValue::from_str(&format!("{:016x}", u64::from_be_bytes(bytes))).unwrap()
    };
    let mut response = next.run(req).await;
    response.headers_mut().insert(REQUEST_ID, id);
    response
}

async fn route(State((panel, mut ingress)): State<(Panel, Ingress)>, mut req: Request) -> Response {
    let trusted = req.extensions().get::<TrustedPeer>().copied();
    let peer = if let Some(trusted) = trusted {
        ingress.entry = Entry::Public;
        ingress.frontend_port = trusted.frontend_port;
        Some(trusted.addr)
    } else {
        req.extensions()
            .get::<ConnectInfo<SocketAddr>>()
            .map(|addr| SocketAddr::new(addr.0.ip().to_canonical(), addr.0.port()))
    };
    gateway::strip_source_headers(req.headers_mut());
    if let Some(peer) = peer {
        req.extensions_mut().insert(peer);
    }
    let host = host(req.headers());
    if matches!(ingress.entry, Entry::Public)
        && !host.is_some_and(|host| panel_ip_host(host, ingress.frontend_port))
    {
        return error(
            StatusCode::FORBIDDEN,
            "面板仅允许通过 IP 地址或本机地址访问",
        );
    }
    let path = req.uri().path().to_owned();
    let path = path
        .strip_suffix('/')
        .filter(|base| !base.is_empty())
        .unwrap_or(&path);
    if !path.starts_with("/api/") && path != "/api" {
        return panel.assets.serve(&req);
    }
    let Some(logs) = panel.logs.clone() else {
        return dispatch(panel, ingress, req, path).await;
    };
    let audit = Audit::new(
        req.method().as_str(),
        path,
        peer,
        req.headers()
            .get(header::USER_AGENT)
            .and_then(|value| value.to_str().ok())
            .unwrap_or(""),
    );
    let mut response = dispatch(panel, ingress, req, path).await;
    let status = response.status().as_u16();
    if audit.captures(status) {
        let audit = audit.with_target(
            response
                .extensions_mut()
                .remove::<crate::logs::AuditTarget>(),
        );
        let summary = response
            .extensions_mut()
            .remove::<crate::logs::AuditSummary>();
        let _ =
            tokio::task::spawn_blocking(move || logs.record_audit(audit, status, summary)).await;
    }
    response
}

async fn dispatch(panel: Panel, ingress: Ingress, req: Request, path: &str) -> Response {
    let method = req.method().clone();
    let cookie = session_cookie(req.headers());
    let session = if !matches!(
        path,
        "/api/health" | "/api/auth/login" | "/api/auth/session" | "/api/auth/logout"
    ) {
        let Some(id) = &cookie else {
            return unauthorized();
        };
        let id = id.clone();
        let auth = panel.auth.clone();
        let passive = method == Method::GET
            && (agent::is_output(path)
                || path == "/api/terminals/ws"
                || terminals::container_id(path).is_some());
        let session = match blocking(move || auth.session(&id, !passive)).await {
            Ok(Some(session)) => session,
            Ok(None) => return unauthorized(),
            Err(response) => return *response,
        };
        if session.client == "cli" && (path == "/api/agent" || path.starts_with("/api/agent/")) {
            return error(StatusCode::FORBIDDEN, "请在 Web 面板中使用 Agent");
        }
        Some(session)
    } else {
        None
    };
    let permit = if panel.maintenance_guard && Maintenance::protects(&method, path) {
        match panel.maintenance.admit().await {
            Ok(permit) => Some(permit),
            Err(MaintenanceError::Active) => {
                return error(
                    StatusCode::CONFLICT,
                    "面板正在维护，暂不能修改配置或执行部署",
                );
            }
            Err(MaintenanceError::Busy) => {
                return error(
                    StatusCode::CONFLICT,
                    "面板正在维护，暂不能修改配置或执行部署，请稍后重试",
                );
            }
            Err(MaintenanceError::State(failure)) => {
                if let Some(logs) = panel.logs {
                    let _ = tokio::task::spawn_blocking(move || {
                        logs.runtime("error", "panel.maintenance", &failure.to_string());
                    })
                    .await;
                }
                return internal();
            }
        }
    } else {
        None
    };
    let auth_path = path == "/api/auth" || path.starts_with("/api/auth/");
    let log_path = path == "/api/logs" || path.starts_with("/api/logs/");
    if (auth_path || log_path && panel.logs.is_some())
        && !matches!(method, Method::GET | Method::HEAD)
        && !same_origin(req.headers(), ingress)
    {
        return error(StatusCode::FORBIDDEN, "请求来源不允许");
    }
    if log_path && let Some(logs) = panel.logs {
        return log_route(logs, method, path, req, permit).await;
    }
    if let Some(relative) = path.strip_prefix("/api/panel")
        && (relative.is_empty() || relative.starts_with('/'))
    {
        return panel_operations::route(panel, req, relative, ingress).await;
    }
    if let Some(relative) = path.strip_prefix("/api/terminals")
        && (relative.is_empty() || relative.starts_with('/'))
    {
        let Some(session) = session else {
            return unauthorized();
        };
        return terminals::route(panel.terminals, req, relative, ingress, session, panel.logs)
            .await;
    }
    if let Some(relative) = path.strip_prefix("/api/agent")
        && (relative.is_empty() || relative.starts_with('/'))
    {
        let stream_session = session.map(|session| (panel.auth, session.id));
        return agent::route(panel.agent, req, relative, ingress, stream_session).await;
    }
    if let Some(relative) = path.strip_prefix("/api/databases")
        && (relative.is_empty() || relative.starts_with('/'))
    {
        return databases::route(
            panel.sqlite,
            panel.container_databases,
            req,
            relative,
            ingress,
            permit,
        )
        .await;
    }
    if method == Method::GET
        && let Some(id) = terminals::container_id(path)
        && let (Some(registry), Some(docker), Some(login)) = (
            panel.terminals.clone(),
            panel.docker.as_ref(),
            session.as_ref(),
        )
    {
        return terminals::container(
            registry,
            docker,
            id,
            req,
            ingress,
            login.clone(),
            panel.logs,
        )
        .await;
    }
    if let Some(docker) = panel.docker.as_ref()
        && let Some(relative) = path.strip_prefix("/api/docker")
        && (relative.is_empty() || relative.starts_with('/'))
    {
        return docker::route(docker.clone(), req, relative, ingress, permit, panel.logs).await;
    }
    if let Some(service) = &panel.container_apps
        && let Some(relative) = path.strip_prefix("/api/container-apps")
        && (relative.is_empty() || relative.starts_with('/'))
    {
        return container_apps::route(
            service.clone(),
            req,
            relative,
            ingress,
            permit,
            panel.docker.as_ref(),
        )
        .await;
    }
    if let Some(relative) = path.strip_prefix("/api/security/firewall")
        && (relative.is_empty() || relative.starts_with('/'))
    {
        return firewall::route(
            panel.docker.as_ref(),
            panel.firewall.as_ref(),
            req,
            relative,
            ingress,
            permit,
        )
        .await;
    }
    if let Some(relative) = path.strip_prefix("/api/security/users")
        && (relative.is_empty() || relative.starts_with('/'))
    {
        return users::route(panel.users.as_ref(), req, relative, ingress, permit).await;
    }
    if let Some(relative) = path.strip_prefix("/api/security/ssh")
        && (relative.is_empty() || relative.starts_with('/'))
    {
        return ssh::route(panel.ssh.as_ref(), req, relative, ingress, permit).await;
    }
    if let Some(endpoint) = websites::Endpoint::from_path(path) {
        return websites::route(panel.websites.as_deref(), endpoint, req, ingress, permit).await;
    }
    if let Some(relative) = path.strip_prefix("/api/files")
        && (relative.is_empty() || relative.starts_with('/'))
    {
        let Some(session) = session else {
            return unauthorized();
        };
        return files::route(
            panel.files.as_ref(),
            req,
            relative,
            ingress,
            permit,
            session.id,
        )
        .await;
    }
    match (method, path) {
        (Method::GET, "/api/health") if matches!(ingress.entry, Entry::Single) => {
            json_reply(StatusCode::OK, json!({ "ok": true }))
        }
        (Method::GET, "/api/health") => health(panel, req).await,
        (Method::GET, "/api/platform/memory") => {
            match tokio::task::spawn_blocking(memory::sample).await {
                Ok(sample) => no_store(json_reply(StatusCode::OK, sample)),
                Err(_) => internal(),
            }
        }
        (_, "/api/platform/memory") => {
            no_store(error(StatusCode::METHOD_NOT_ALLOWED, "只允许 GET"))
        }
        (method, "/api/platform/dependencies") if panel.dependencies.is_some() => {
            if method != Method::GET {
                return error(StatusCode::METHOD_NOT_ALLOWED, "只允许 GET");
            }
            let dependencies = panel.dependencies.as_ref().unwrap();
            if let Err(seconds) = dependencies.take() {
                let mut response = error(
                    StatusCode::TOO_MANY_REQUESTS,
                    "依赖检测请求过于频繁，请稍后再试",
                );
                response
                    .headers_mut()
                    .insert(header::RETRY_AFTER, HeaderValue::from(seconds));
                return response;
            }
            no_store(json_reply(StatusCode::OK, dependencies.probe().await))
        }
        (method, path @ ("/api/events" | "/api/resources/history")) if panel.metrics.is_some() => {
            if method != Method::GET {
                let mut response = Response::new(Body::empty());
                *response.status_mut() = StatusCode::METHOD_NOT_ALLOWED;
                response
                    .headers_mut()
                    .insert(header::ALLOW, HeaderValue::from_static("GET"));
                return response;
            }
            let metrics = panel.metrics.as_ref().unwrap();
            let query = req.uri().query().unwrap_or("");
            if path == "/api/resources/history" {
                let Some(range) = range_ms(query) else {
                    return error(StatusCode::BAD_REQUEST, "无效的时间范围");
                };
                return no_store(json_reply(StatusCode::OK, metrics.history(range).await));
            }
            let Some(stream) = metrics.stream(req.headers(), query) else {
                return error(StatusCode::SERVICE_UNAVAILABLE, "实时连接数已达上限");
            };
            Response::builder()
                .header(header::CONTENT_TYPE, "text/event-stream; charset=utf-8")
                .header(header::CACHE_CONTROL, "no-cache, no-transform")
                .header("X-Accel-Buffering", "no")
                .body(Body::from_stream(stream))
                .unwrap()
        }
        (Method::POST, "/api/auth/login") => login(panel.auth, req).await,
        (Method::POST, "/api/auth/password" | "/api/auth/username") => {
            let Some(session) = session else {
                return unauthorized();
            };
            change_credentials(
                panel.auth,
                session,
                path.ends_with("/password"),
                req,
                permit,
            )
            .await
        }
        (Method::GET, "/api/auth/session") => {
            probe(panel.auth, cookie, req.uri().query().unwrap_or("")).await
        }
        (Method::POST, "/api/auth/logout") => {
            let auth = panel.auth.clone();
            if let Some(id) = cookie
                && let Err(response) = blocking(move || auth.logout(&id)).await
            {
                return *response;
            }
            with_cookie(ok(), &panel.auth.cookie(""))
        }
        (Method::GET, "/api/auth/sessions") => {
            let auth = panel.auth;
            let rows = match blocking(move || Ok(auth.list())).await {
                Ok(mut rows) => {
                    rows.sort_by_key(|row| std::cmp::Reverse(row.last_used_at_iso()));
                    rows.into_iter().map(|row| json!({
                        "createdAt": row.created_at_iso(), "lastUsedAt": row.last_used_at_iso(),
                        "current": Some(row.id) == cookie
                    })).collect::<Vec<_>>()
                }
                Err(response) => return *response,
            };
            no_store(json_reply(StatusCode::OK, json!({ "sessions": rows })))
        }
        (Method::POST, "/api/auth/sessions/logout-others") => {
            if let Some(id) = cookie
                && let Err(response) = blocking(move || {
                    let _permit = permit;
                    panel.auth.logout_others(&id)
                })
                .await
            {
                return *response;
            }
            ok()
        }
        (method, path) if auth_path => {
            let relative = path
                .strip_prefix("/api/auth")
                .filter(|path| !path.is_empty())
                .unwrap_or("/");
            error(
                StatusCode::NOT_FOUND,
                &format!("未知鉴权端点：{method} {relative}"),
            )
        }
        _ => plain_not_found(),
    }
}

async fn health(panel: Panel, req: Request) -> Response {
    let mut ready = false;
    let mut allow_origin = None;
    if panel.maintenance_guard {
        let maintenance = panel.maintenance;
        let task = form_urlencoded::parse(req.uri().query().unwrap_or("").as_bytes())
            .find(|(key, _)| key == "maintenanceTask")
            .map(|(_, id)| id.into_owned());
        if let Some(task) = task {
            let ports = panel.ports;
            if let Ok(Some(state)) =
                tokio::task::spawn_blocking(move || maintenance.health(&task, ports)).await
            {
                ready = state.ready;
                allow_origin = state.origin.and_then(|recorded| {
                    req.headers()
                        .get(header::ORIGIN)
                        .filter(|origin| origin.as_bytes() == recorded.as_bytes())
                        .cloned()
                });
            }
        }
    }
    let mut response = no_store(json_reply(
        StatusCode::OK,
        json!({ "ok": true, "ready": ready, "commit": panel.commit, "ports": panel.ports }),
    ));
    if let Some(origin) = allow_origin {
        response
            .headers_mut()
            .insert(header::ACCESS_CONTROL_ALLOW_ORIGIN, origin);
        response
            .headers_mut()
            .insert(header::VARY, HeaderValue::from_static("Origin"));
    }
    response
}

async fn log_route(
    logs: Logs,
    method: Method,
    path: &str,
    req: Request,
    permit: Option<Permit>,
) -> Response {
    let relative = path
        .strip_prefix("/api/logs")
        .filter(|path| !path.is_empty())
        .unwrap_or("/");
    let result = match (&method, relative) {
        (&Method::GET, "/runtime" | "/operation" | "/login") => {
            let kind = match relative {
                "/runtime" => LogKind::Runtime,
                "/operation" => LogKind::Operation,
                _ => LogKind::Login,
            };
            let query = req.uri().query().unwrap_or_default().to_owned();
            return match tokio::task::spawn_blocking(move || logs.page(kind, &query)).await {
                Ok(Ok(body)) => no_store(json_reply(StatusCode::OK, body)),
                Ok(Err(error)) => log_error(error),
                Err(_) => internal(),
            };
        }
        (&Method::POST, "/runtime/clear" | "/operation/clear") => {
            let kind = if relative == "/runtime/clear" {
                LogKind::Runtime
            } else {
                LogKind::Operation
            };
            if let Err(response) = read_json(req).await {
                return *response;
            }
            tokio::task::spawn_blocking(move || {
                let _permit = permit;
                logs.clear(kind)
            })
            .await
        }
        _ => {
            return error(
                StatusCode::NOT_FOUND,
                &format!("未知日志端点：{method} {relative}"),
            );
        }
    };
    match result {
        Ok(Ok(body)) => json_reply(StatusCode::OK, body),
        Ok(Err(error)) => log_error(error),
        Err(_) => internal(),
    }
}

fn log_error(failure: LogError) -> Response {
    match failure {
        LogError::Invalid(message) => error(StatusCode::BAD_REQUEST, &message),
        LogError::Unavailable => error(StatusCode::INTERNAL_SERVER_ERROR, "日志数据库不可用"),
    }
}

fn host(headers: &HeaderMap) -> Option<&str> {
    headers.get(header::HOST)?.to_str().ok()
}

fn same_origin(headers: &HeaderMap, ingress: Ingress) -> bool {
    let Some(host) = host(headers) else {
        return false;
    };
    let Some(origin) = headers.get(header::ORIGIN).and_then(|v| v.to_str().ok()) else {
        return false;
    };
    let Some((scheme, remainder)) = origin.split_once("://") else {
        return false;
    };
    let origin_host = remainder.split(['/', '?', '#']).next().unwrap_or_default();
    if !origin_host.eq_ignore_ascii_case(host) {
        return false;
    }
    let Ok(authority) = host.parse::<Authority>() else {
        return false;
    };
    if host.contains('@') {
        return false;
    }
    matches!(
        authority.host().to_ascii_lowercase().as_str(),
        "127.0.0.1" | "localhost"
    ) || (scheme == "http"
        && matches!(ingress.entry, Entry::Public)
        && panel_ip_host(host, ingress.frontend_port))
}

fn session_cookie(headers: &HeaderMap) -> Option<String> {
    headers
        .get(header::COOKIE)?
        .to_str()
        .ok()?
        .rsplit(';')
        .find_map(|part| part.trim().strip_prefix("elysian_session="))
        .filter(|id| !id.is_empty())
        .map(str::to_owned)
}

async fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> io::Result<T> + Send + 'static,
) -> Result<T, Box<Response>> {
    match tokio::task::spawn_blocking(work).await {
        Ok(Ok(value)) => Ok(value),
        _ => Err(Box::new(internal())),
    }
}

async fn read_json(request: Request) -> Result<Value, Box<Response>> {
    read_json_value(request)
        .await
        .map_err(|(status, message)| Box::new(error(status, message)))
}

async fn read_json_value(request: Request) -> Result<Value, (StatusCode, &'static str)> {
    read_json_limit(request, 64 * 1024).await
}

async fn read_json_limit(
    request: Request,
    limit: usize,
) -> Result<Value, (StatusCode, &'static str)> {
    let headers = request.headers();
    if !headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.to_ascii_lowercase().starts_with("application/json"))
    {
        return Err((
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            "Content-Type 必须为 application/json",
        ));
    }
    if headers
        .get(header::CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.parse::<u64>().ok())
        .is_some_and(|size| size > limit as u64)
    {
        return Err((StatusCode::PAYLOAD_TOO_LARGE, "请求体过大"));
    }
    let bytes = to_bytes(request.into_body(), limit).await.map_err(|err| {
        if std::error::Error::source(&err)
            .is_some_and(|source| source.is::<http_body_util::LengthLimitError>())
        {
            (StatusCode::PAYLOAD_TOO_LARGE, "请求体过大")
        } else {
            (StatusCode::INTERNAL_SERVER_ERROR, "服务器内部错误")
        }
    })?;
    if String::from_utf8_lossy(&bytes).trim().is_empty() {
        return Err((StatusCode::BAD_REQUEST, "请求体不能为空"));
    }
    serde_json::from_slice(&bytes).map_err(|_| (StatusCode::BAD_REQUEST, "请求体不是有效 JSON"))
}

async fn change_credentials(
    auth: Auth,
    session: Session,
    password: bool,
    req: Request,
    permit: Option<Permit>,
) -> Response {
    let body = match read_json(req).await {
        Ok(body) => body,
        Err(response) => {
            if password {
                let reason = match response.status() {
                    StatusCode::PAYLOAD_TOO_LARGE => "请求体过大",
                    StatusCode::UNSUPPORTED_MEDIA_TYPE => "Content-Type 必须为 application/json",
                    _ => "请求体不合法",
                };
                let _ = tokio::task::spawn_blocking(move || {
                    let _permit = permit;
                    auth.record_password_change(&session.username, Some(reason))
                })
                .await;
            }
            return *response;
        }
    };
    let worker = auth.clone();
    let result = tokio::task::spawn_blocking(move || {
        let _permit = permit;
        let try_change = || {
            const INVALID: ChangeError = ChangeError::Rejected("请求体不合法");
            let current = login_field(&body, "currentPassword").ok_or(INVALID)?;
            let change = if password {
                Change::Password {
                    next: login_field(&body, "newPassword").ok_or(INVALID)?.into(),
                    confirm: login_field(&body, "confirmNewPassword")
                        .ok_or(INVALID)?
                        .into(),
                }
            } else {
                Change::Username(body["newUsername"].as_str().ok_or(INVALID)?.into())
            };
            worker.change(&session, current, change)
        };
        let outcome = try_change();
        if password {
            let reason = match outcome {
                Ok(()) => None,
                Err(ChangeError::Rejected(message)) => Some(message),
                Err(ChangeError::Storage) => Some("凭据更新失败"),
            };
            worker.record_password_change(&session.username, reason);
        }
        outcome
    })
    .await;
    match result {
        Ok(Ok(())) => with_cookie(ok(), &auth.cookie("")),
        Ok(Err(ChangeError::Rejected(message))) => error(StatusCode::BAD_REQUEST, message),
        _ => internal(),
    }
}

fn login_field<'a>(body: &'a Value, key: &str) -> Option<&'a str> {
    body.get(key)?
        .as_str()
        .filter(|value| (1..=256).contains(&value.encode_utf16().count()))
}

async fn login(auth: Auth, req: Request) -> Response {
    if let Err(retry) = auth.take_login() {
        let mut response = error(
            StatusCode::TOO_MANY_REQUESTS,
            "登录尝试过于频繁，请稍后再试",
        );
        response
            .headers_mut()
            .insert(header::RETRY_AFTER, HeaderValue::from(retry));
        return response;
    }
    let body = match read_json(req).await {
        Ok(body) => body,
        Err(response) => return *response,
    };
    let client = match body.get("client") {
        None => Some(""),
        Some(value) => match value.as_str() {
            Some("cli") => Some("cli"),
            Some("" | "web") => Some(""),
            _ => None,
        },
    };
    let (Some(user), Some(password), Some(client)) = (
        login_field(&body, "username"),
        login_field(&body, "password"),
        client,
    ) else {
        return error(StatusCode::BAD_REQUEST, "请求体不合法");
    };
    let (user, password, client) = (user.to_owned(), password.to_owned(), client.to_owned());
    let check = auth.clone();
    match blocking(move || check.login(user, password, client)).await {
        Ok(Some(session)) => with_cookie(ok(), &auth.cookie(&session.id)),
        Ok(None) => error(StatusCode::UNAUTHORIZED, "用户名或密码错误"),
        Err(response) => *response,
    }
}

async fn probe(auth: Auth, id: Option<String>, query: &str) -> Response {
    let mut requested = None;
    let mut passive = None;
    for (key, value) in form_urlencoded::parse(query.as_bytes()) {
        match key.as_ref() {
            "passive" if passive.is_none() => passive = Some(value == "1"),
            "returnTo" if requested.is_none() => requested = Some(value.into_owned()),
            _ => {}
        }
    }
    let dev = auth.dev();
    let outcome = blocking(move || {
        let session = match id {
            Some(id) => auth.session(&id, !passive.unwrap_or(false))?,
            None => None,
        };
        let mut body = json!({ "authenticated": session.is_some(), "devAccount": dev });
        if let Some(url) = requested {
            body["returnTo"] = json!(auth.return_to(&url));
        }
        if let Some(session) = session {
            body["username"] = json!(session.username);
        }
        Ok(body)
    })
    .await;
    no_store(match outcome {
        Ok(body) => json_reply(StatusCode::OK, body),
        Err(response) => *response,
    })
}

fn no_store(mut response: Response) -> Response {
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
}

fn with_cookie(mut response: Response, cookie: &str) -> Response {
    response.headers_mut().insert(
        header::SET_COOKIE,
        HeaderValue::from_str(cookie).expect("encoded session cookie"),
    );
    response
}

fn ok() -> Response {
    json_reply(StatusCode::OK, json!({ "ok": true }))
}
fn unauthorized() -> Response {
    error(StatusCode::UNAUTHORIZED, "未登录或会话已过期")
}
fn internal() -> Response {
    error(StatusCode::INTERNAL_SERVER_ERROR, "服务器内部错误")
}
fn error(status: StatusCode, message: &str) -> Response {
    json_reply(status, json!({ "error": message }))
}

fn json_reply(status: StatusCode, value: impl Serialize) -> Response {
    (
        status,
        [(header::CONTENT_TYPE, "application/json; charset=utf-8")],
        Json(value),
    )
        .into_response()
}

fn plain_not_found() -> Response {
    Response::builder()
        .status(StatusCode::NOT_FOUND)
        .header(header::CONTENT_TYPE, "text/plain; charset=utf-8")
        .header(header::X_CONTENT_TYPE_OPTIONS, "nosniff")
        .body(Body::from(Bytes::from_static(b"404 Not Found\n")))
        .unwrap()
}
