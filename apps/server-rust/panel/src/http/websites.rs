use super::{
    Ingress, Permit, error, json_reply, no_store, plain_not_found, read_json, read_json_limit,
    same_origin,
};
use crate::{
    logs::AuditSummary,
    websites::{DeploymentMutation, Error, Mutation, SourceMode, Websites},
};
use axum::{
    extract::Request,
    http::{HeaderValue, Method, StatusCode, header},
    response::Response,
};
use percent_encoding::percent_decode_str;
use serde_json::json;

pub(super) enum Endpoint<'a> {
    List,
    Runtimes,
    Logs(&'a str),
    Running(&'a str),
    ReconcileProxy,
    Project(&'a str),
    Access(&'a str),
    SourceArchive,
    SourceGit,
    Source(&'a str),
    SourceAnalysis(&'a str),
    Deployments,
    Deployment(&'a str),
    DeploymentLogs(&'a str),
    DeploymentCancel(&'a str),
    DeploymentResume(&'a str),
    DeploymentRollback(&'a str),
}

impl<'a> Endpoint<'a> {
    pub(super) fn from_path(path: &'a str) -> Option<Self> {
        match path {
            "/api/websites" => Some(Self::List),
            "/api/websites/deployments" => Some(Self::Deployments),
            "/api/websites/sources/archive" => Some(Self::SourceArchive),
            "/api/websites/sources/git" => Some(Self::SourceGit),
            "/api/websites/runtimes" => Some(Self::Runtimes),
            "/api/websites/proxy/reconcile" => Some(Self::ReconcileProxy),
            _ => {
                let tail = path.strip_prefix("/api/websites/")?;
                if let Some(source) = tail.strip_prefix("sources/") {
                    return match source.split_once('/') {
                        Some((id, "analysis")) if !id.is_empty() => Some(Self::SourceAnalysis(id)),
                        None if !source.is_empty() => Some(Self::Source(source)),
                        _ => None,
                    };
                }
                if let Some(deployment) = tail.strip_prefix("deployments/") {
                    return match deployment.split_once('/') {
                        Some((id, "logs")) if !id.is_empty() => Some(Self::DeploymentLogs(id)),
                        Some((id, "cancel")) if !id.is_empty() => Some(Self::DeploymentCancel(id)),
                        Some((id, "resume")) if !id.is_empty() => Some(Self::DeploymentResume(id)),
                        Some(("rollback", id)) if !id.is_empty() && !id.contains('/') => {
                            Some(Self::DeploymentRollback(id))
                        }
                        None if !deployment.is_empty() => Some(Self::Deployment(deployment)),
                        _ => None,
                    };
                }
                match tail.split_once('/') {
                    Some((id, "logs")) if !id.is_empty() => Some(Self::Logs(id)),
                    Some((id, "running")) if !id.is_empty() => Some(Self::Running(id)),
                    Some((id, "access")) if !id.is_empty() => Some(Self::Access(id)),
                    None if !tail.is_empty() => Some(Self::Project(tail)),
                    _ => None,
                }
            }
        }
    }
}

pub(super) async fn route(
    websites: Option<&Websites>,
    endpoint: Endpoint<'_>,
    req: Request,
    ingress: Ingress,
    permit: Option<Permit>,
) -> Response {
    let Some(websites) = websites.filter(|websites| websites.available()) else {
        return error(
            StatusCode::SERVICE_UNAVAILABLE,
            "真实网站管理仅在 Docker 环境可用",
        );
    };
    if !matches!(*req.method(), Method::GET | Method::HEAD) && !same_origin(req.headers(), ingress)
    {
        return error(StatusCode::FORBIDDEN, "请求来源不允许");
    }
    match (req.method(), endpoint) {
        (&Method::GET, Endpoint::Deployments) => deployment_records(websites, None).await,
        (&Method::POST, Endpoint::Deployments) => deploy(websites, req, permit, None).await,
        (&Method::POST, Endpoint::DeploymentResume(id)) => {
            deploy(websites, req, permit, Some(decode_id(id))).await
        }
        (&Method::POST, Endpoint::DeploymentRollback(id)) => deployment_reply(
            websites
                .start_deployment(DeploymentMutation::Rollback(decode_id(id)), permit)
                .await,
        ),
        (&Method::GET, Endpoint::Deployment(id)) => {
            deployment_records(websites, Some(decode_id(id))).await
        }
        (&Method::GET, Endpoint::DeploymentLogs(id)) => {
            let offset: i64 =
                form_urlencoded::parse(req.uri().query().unwrap_or_default().as_bytes())
                    .find_map(|(key, value)| {
                        (key == "offset").then(|| value.parse().unwrap_or_default())
                    })
                    .unwrap_or_default();
            if offset < 0 {
                return error(StatusCode::BAD_REQUEST, "日志偏移无效");
            }
            match websites.deployment_logs(decode_id(id), offset as u64).await {
                Ok(page) => json_reply(StatusCode::OK, page),
                Err(cause) => project_error(cause),
            }
        }
        (&Method::POST, Endpoint::DeploymentCancel(id)) => {
            let service = websites.clone();
            let id = decode_id(id);
            match websites
                .track_write(permit, async move { service.cancel_deployment(id).await })
                .await
            {
                Ok(()) => json_reply(StatusCode::ACCEPTED, json!({"ok":true})),
                Err(cause) => project_error(cause),
            }
        }
        (&Method::POST, Endpoint::SourceArchive) => upload(websites, req, permit).await,
        (&Method::POST, Endpoint::SourceGit) => git(websites, req, permit).await,
        (&Method::GET, Endpoint::Source(id)) => match websites.sources.get(decode_id(id)).await {
            Ok(source) => no_store(json_reply(StatusCode::OK, source)),
            Err(cause) => project_error(cause),
        },
        (&Method::GET, Endpoint::SourceAnalysis(id)) => {
            match websites.sources.get(decode_id(id)).await {
                Ok(source) => match source.report {
                    Some(report) => json_reply(StatusCode::OK, report),
                    None => error(StatusCode::CONFLICT, "来源尚未识别完成"),
                },
                Err(cause) => project_error(cause),
            }
        }
        (&Method::DELETE, Endpoint::Source(id)) => {
            let id = decode_id(id);
            let service = websites.sources.clone();
            match websites
                .track_write(permit, async move { service.delete(id).await })
                .await
            {
                Ok(()) => json_reply(StatusCode::OK, json!({"ok":true})),
                Err(cause) => project_error(cause),
            }
        }
        (&Method::GET, Endpoint::Runtimes) => match websites.runtimes.get().await {
            Ok(report) => no_store(json_reply(StatusCode::OK, &*report)),
            Err(detail) => error(StatusCode::SERVICE_UNAVAILABLE, &detail),
        },
        (&Method::GET, Endpoint::List) => match websites.list().await {
            Ok(report) => json_reply(StatusCode::OK, report),
            Err(error) => project_error(error),
        },
        (&Method::GET, Endpoint::Logs(id)) => match websites
            .logs(&percent_decode_str(id).decode_utf8_lossy())
            .await
        {
            Ok(logs) => {
                let mut response = no_store(json_reply(StatusCode::OK, json!({"logs":logs})));
                response
                    .headers_mut()
                    .insert(header::PRAGMA, HeaderValue::from_static("no-cache"));
                response
            }
            Err(error) => project_error(error),
        },
        (&Method::POST, Endpoint::Running(id)) => {
            let body = match read_json(req).await {
                Ok(body) => body,
                Err(response) => return *response,
            };
            let Some(running) = body["running"].as_bool() else {
                return error(StatusCode::BAD_REQUEST, "启停状态须为布尔值");
            };
            let id = percent_decode_str(id).decode_utf8_lossy().into_owned();
            let service = websites.clone();
            match websites
                .track_write(
                    permit,
                    async move { service.set_running(&id, running).await },
                )
                .await
            {
                Ok(project) => {
                    let mut response = json_reply(StatusCode::OK, project);
                    let summary = if running { "已启动" } else { "已停止" };
                    response
                        .extensions_mut()
                        .insert(AuditSummary(summary.into()));
                    response
                }
                Err(cause) => project_error(cause),
            }
        }
        (&Method::POST, Endpoint::ReconcileProxy) => {
            let service = websites.clone();
            match websites
                .track_write(permit, async move { service.reconcile_proxy().await })
                .await
            {
                Ok(state) => json_reply(StatusCode::OK, state),
                Err(cause) => project_error(cause),
            }
        }
        (&Method::POST, Endpoint::List) => mutate(websites, req, permit, Mutation::Create).await,
        (&Method::PUT, Endpoint::Project(id)) => {
            mutate(websites, req, permit, Mutation::Update(decode_id(id))).await
        }
        (&Method::PUT, Endpoint::Access(id)) => {
            mutate(websites, req, permit, Mutation::Access(decode_id(id))).await
        }
        (&Method::DELETE, Endpoint::Project(id)) => {
            mutate(websites, req, permit, Mutation::Delete(decode_id(id))).await
        }
        _ => plain_not_found(),
    }
}

async fn deploy(
    websites: &Websites,
    req: Request,
    permit: Option<Permit>,
    resume: Option<String>,
) -> Response {
    let body = match read_json_limit(req, 256 << 10).await {
        Ok(body) => body,
        Err((status, detail)) => return error(status, detail),
    };
    let mutation = match resume {
        Some(id) => DeploymentMutation::Resume(id, body),
        None => DeploymentMutation::Submit(body),
    };
    deployment_reply(websites.start_deployment(mutation, permit).await)
}

fn deployment_reply(result: Result<serde_json::Value, Error>) -> Response {
    match result {
        Ok(task) => json_reply(StatusCode::ACCEPTED, task),
        Err(cause) => project_error(cause),
    }
}

async fn deployment_records(websites: &Websites, id: Option<String>) -> Response {
    match websites.deployments(id).await {
        Ok(result) => no_store(json_reply(StatusCode::OK, result)),
        Err(cause) => project_error(cause),
    }
}

fn decode_id(id: &str) -> String {
    percent_decode_str(id).decode_utf8_lossy().into_owned()
}

async fn mutate(
    websites: &Websites,
    req: Request,
    permit: Option<Permit>,
    mutation: Mutation,
) -> Response {
    let body = if matches!(&mutation, Mutation::Create | Mutation::Access(_)) {
        read_json_limit(req, 256 * 1024).await
    } else {
        super::read_json_value(req).await
    };
    let body = match body {
        Ok(body) => body,
        Err((status, detail)) => return error(status, detail),
    };
    let status = if matches!(&mutation, Mutation::Create) {
        StatusCode::CREATED
    } else {
        StatusCode::OK
    };
    let service = websites.clone();
    match websites
        .track_write(permit, async move { service.mutate(mutation, body).await })
        .await
    {
        Ok(reply) => json_reply(status, reply),
        Err(cause) => project_error(cause),
    }
}

async fn upload(websites: &Websites, req: Request, permit: Option<Permit>) -> Response {
    let query = req.uri().query().unwrap_or_default();
    let mode = form_urlencoded::parse(query.as_bytes()).find(|(name, _)| name == "mode");
    let mode = match SourceMode::parse(mode.as_ref().map_or("", |(_, value)| value.as_ref())) {
        Ok(mode) => mode,
        Err(cause) => return project_error(cause),
    };
    let name = req
        .headers()
        .get("x-file-name")
        .map_or("", |value| value.to_str().unwrap_or_default());
    let name = percent_decode_str(&name.replace('+', " "))
        .decode_utf8_lossy()
        .into_owned();
    let stream = req.into_body().into_data_stream();
    let sources = websites.sources.clone();
    let cancelled = sources.cancellation();
    let _cancel = cancelled.clone().drop_guard();
    match websites
        .track_write(permit, async move {
            sources.archive(name, mode, stream, cancelled).await
        })
        .await
    {
        Ok(source) => json_reply(StatusCode::CREATED, source),
        Err(cause) => project_error(cause),
    }
}

async fn git(websites: &Websites, req: Request, permit: Option<Permit>) -> Response {
    let input = match read_json_limit(req, 256 << 10).await {
        Ok(input) => match serde_json::from_value(input) {
            Ok(input) => input,
            Err(_) => return error(StatusCode::BAD_REQUEST, "部署请求格式无效"),
        },
        Err((status, detail)) => return error(status, detail),
    };
    match websites.submit_git(input, permit).await {
        Ok(source) => json_reply(StatusCode::ACCEPTED, source),
        Err(cause) => project_error(cause),
    }
}

fn project_error(cause: Error) -> Response {
    let status = match &cause {
        Error::InvalidContainerId | Error::InvalidCertificateReference | Error::Invalid(_) => {
            StatusCode::BAD_REQUEST
        }
        Error::TooLarge(_) => StatusCode::PAYLOAD_TOO_LARGE,
        Error::NotFound(_)
        | Error::MissingContainer
        | Error::SourceNotFound
        | Error::DeploymentNotFound => StatusCode::NOT_FOUND,
        Error::NoContainer | Error::Conflict(_) => StatusCode::CONFLICT,
        Error::Closed | Error::Unavailable(_) => StatusCode::SERVICE_UNAVAILABLE,
        Error::Engine(cause) => cause.status(),
        Error::Failed(_) => StatusCode::INTERNAL_SERVER_ERROR,
    };
    error(status, &cause.to_string())
}
