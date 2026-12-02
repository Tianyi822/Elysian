mod recreate;

use super::{Ingress, error, json_reply, ok, read_json, same_origin};
use crate::{
    docker::{
        ContainerMutation, Docker, Image, MutationReply, PullProgress, registry_presets,
        valid_web_id,
    },
    logs::{AuditSummary, AuditTarget, Logs},
    maintenance::Permit,
};
use axum::{
    body::{Body, Bytes},
    extract::Request,
    http::{Method, StatusCode, Uri, header},
    response::{IntoResponse, Response},
};
use futures_util::stream;
use percent_encoding::percent_decode_str;
use serde::Serialize;
use serde_json::Value;
use std::{borrow::Cow, convert::Infallible};
use tokio::sync::mpsc;
use tokio_util::task::AbortOnDropHandle;

pub(super) async fn route(
    docker: Docker,
    request: Request,
    path: &str,
    ingress: Ingress,
    permit: Option<Permit>,
    logs: Option<Logs>,
) -> Response {
    let Some(service) = docker.service() else {
        return error(
            StatusCode::SERVICE_UNAVAILABLE,
            &docker.unavailable().expect("unavailable Docker state"),
        );
    };
    let method = request.method();
    if !matches!(*method, Method::GET | Method::HEAD) && !same_origin(request.headers(), ingress) {
        return error(StatusCode::FORBIDDEN, "请求来源不允许");
    }
    if let Some(endpoint) = recreate::Endpoint::match_path(method, path) {
        return endpoint.serve(&docker, request, permit).await;
    }
    if let Some((id, action)) = container_mutation(method, path) {
        return match docker.mutate_container(id.to_owned(), action, permit).await {
            Ok(MutationReply::Updated(container)) => json_reply(StatusCode::OK, container),
            Ok(MutationReply::Removed) => StatusCode::NO_CONTENT.into_response(),
            Err(cause) => error(cause.status(), &cause.to_string()),
        };
    }
    if method == Method::DELETE
        && let Some(id) = path
            .strip_prefix("/images/")
            .filter(|id| !id.is_empty() && !id.contains('/'))
    {
        let _permit = permit;
        let id = percent_decode_str(id).decode_utf8_lossy();
        if !valid_web_id(&id) {
            return error(StatusCode::BAD_REQUEST, "镜像 ID 格式无效");
        }
        return match service.remove_image(&id).await {
            Ok(()) => StatusCode::NO_CONTENT.into_response(),
            Err(cause) => error(cause.status(), &cause.to_string()),
        };
    }
    #[derive(Serialize)]
    struct Containers {
        containers: Vec<crate::docker::Container>,
    }
    #[derive(Serialize)]
    struct Images {
        images: Vec<crate::docker::Image>,
    }
    match (method, path) {
        (&Method::GET, "/status") => ok(),
        (&Method::GET, "/events") => {
            let cursor = request
                .headers()
                .get("last-event-id")
                .map(|value| String::from_utf8_lossy(value.as_bytes()))
                .unwrap_or_default();
            match service.event_stream(&cursor) {
                Some(stream) => (
                    [
                        (header::CONTENT_TYPE, "text/event-stream; charset=utf-8"),
                        (header::CACHE_CONTROL, "no-cache, no-transform"),
                    ],
                    Body::from_stream(stream),
                )
                    .into_response(),
                None => error(StatusCode::SERVICE_UNAVAILABLE, "实时连接数已达上限"),
            }
        }
        (&Method::GET, "/containers") => match service.containers().await {
            Ok(containers) => json_reply(StatusCode::OK, Containers { containers }),
            Err(cause) => error(StatusCode::INTERNAL_SERVER_ERROR, &cause.to_string()),
        },
        (&Method::POST, "/containers") => {
            let body = match read_json(request).await {
                Ok(body) => body,
                Err(response) => return *response,
            };
            let target = body["name"]
                .as_str()
                .map(str::trim)
                .filter(|name| !name.is_empty())
                .map(|name| AuditTarget(name.to_owned()));
            let summary = body["imageId"]
                .as_str()
                .map(str::trim)
                .filter(|id| !id.is_empty())
                .map(|id| AuditSummary(format!("镜像 {id}")));
            let mut response = match docker.create_container(body, permit).await {
                Ok(container) => json_reply(StatusCode::CREATED, container),
                Err(cause) => error(cause.status(), &cause.to_string()),
            };
            if let Some(target) = target {
                response.extensions_mut().insert(target);
            }
            if let Some(summary) = summary {
                response.extensions_mut().insert(summary);
            }
            response
        }
        (&Method::GET, "/images") => match service.images().await {
            Ok(images) => json_reply(StatusCode::OK, Images { images }),
            Err(cause) => error(StatusCode::INTERNAL_SERVER_ERROR, &cause.to_string()),
        },
        (&Method::GET, "/images/search" | "/images/tags") => {
            let uri = request.uri();
            let registry = query_parameter(uri, "registry");
            if path == "/images/search" {
                match service
                    .search_images(&query_parameter(uri, "term"), &registry)
                    .await
                {
                    Ok(result) => json_reply(StatusCode::OK, result),
                    Err(cause) => error(cause.status(), &cause.to_string()),
                }
            } else {
                match service
                    .image_tags(&query_parameter(uri, "name"), &registry)
                    .await
                {
                    Ok(result) => json_reply(StatusCode::OK, result),
                    Err(cause) => error(cause.status(), &cause.to_string()),
                }
            }
        }
        (&Method::GET, "/policy") => json_reply(StatusCode::OK, service.policy()),
        (&Method::GET, "/registry-presets") => json_reply(StatusCode::OK, registry_presets()),
        (&Method::GET, "/registry-probe") => {
            let registry = query_parameter(request.uri(), "registry");
            match service.probe_registry(&registry).await {
                Ok(result) => json_reply(StatusCode::OK, result),
                Err(cause) => error(cause.status(), &cause.to_string()),
            }
        }
        (&Method::POST, "/images/pull" | "/images/pull/stream") => {
            let body = match read_json(request).await {
                Ok(body) => body,
                Err(response) => return *response,
            };
            let summary = body["name"]
                .as_str()
                .zip(body["tag"].as_str())
                .filter(|(name, tag)| !name.trim().is_empty() && !tag.trim().is_empty())
                .map(|(name, tag)| AuditSummary(format!("{}:{}", name.trim(), tag.trim())));
            let mut response = if path == "/images/pull/stream" {
                stream_pull(docker, body, permit, logs)
            } else {
                let _permit = permit;
                match service.pull_image(&body, None).await {
                    Ok(image) => json_reply(StatusCode::OK, image),
                    Err(cause) => error(cause.status(), &cause.to_string()),
                }
            };
            if let Some(summary) = summary {
                response.extensions_mut().insert(summary);
            }
            response
        }
        _ => {
            let path = if path.is_empty() { "/" } else { path };
            error(
                StatusCode::NOT_FOUND,
                &format!("未知容器管理端点：{method} {path}"),
            )
        }
    }
}

fn container_mutation<'a>(method: &Method, path: &'a str) -> Option<(&'a str, ContainerMutation)> {
    let target = path.strip_prefix("/containers/")?;
    let (id, action) = match (method, target.split_once('/')) {
        (&Method::DELETE, None) => (target, ContainerMutation::Delete),
        (&Method::POST, Some((id, "start"))) => (id, ContainerMutation::Start),
        (&Method::POST, Some((id, "stop"))) => (id, ContainerMutation::Stop),
        (&Method::POST, Some((id, "restart"))) => (id, ContainerMutation::Restart),
        _ => return None,
    };
    (!id.is_empty()).then_some((id, action))
}

fn query_parameter<'a>(uri: &'a Uri, name: &str) -> Cow<'a, str> {
    form_urlencoded::parse(uri.query().unwrap_or_default().as_bytes())
        .find(|(key, _)| key == name)
        .map(|(_, value)| value)
        .unwrap_or_default()
}

#[derive(Serialize)]
#[serde(tag = "type", rename_all = "lowercase")]
enum PullFrame {
    Progress { progress: PullProgress },
    Result { image: Image },
    Error { error: String },
}

fn stream_pull(
    docker: Docker,
    body: Value,
    permit: Option<Permit>,
    logs: Option<Logs>,
) -> Response {
    let (output, input) = mpsc::channel(1);
    let task = AbortOnDropHandle::new(tokio::spawn(async move {
        let _permit = permit;
        let service = docker
            .service()
            .expect("Docker readiness is fixed for the process");
        service.pull_image(&body, Some(&output)).await
    }));
    let stream = stream::unfold(
        (Some(task), input, logs),
        |(mut task, mut input, logs)| async move {
            let frame = if let Some(progress) = input.recv().await {
                PullFrame::Progress { progress }
            } else {
                let error = match task.take()?.await {
                    Ok(Ok(image)) => {
                        return Some((
                            Ok::<_, Infallible>(encode_frame(PullFrame::Result { image })),
                            (task, input, logs),
                        ));
                    }
                    Ok(Err(error)) => error.to_string(),
                    Err(_) => "服务器内部错误".into(),
                };
                if let Some(logs) = &logs {
                    let logs = logs.clone();
                    let message = format!("镜像拉取失败：{error}");
                    let _ = tokio::task::spawn_blocking(move || {
                        logs.runtime("error", "server.docker", &message)
                    })
                    .await;
                }
                PullFrame::Error { error }
            };
            Some((Ok(encode_frame(frame)), (task, input, logs)))
        },
    );
    (
        [
            (header::CONTENT_TYPE, "application/x-ndjson; charset=utf-8"),
            (header::CACHE_CONTROL, "no-cache, no-transform"),
            (header::HeaderName::from_static("x-accel-buffering"), "no"),
        ],
        Body::from_stream(stream),
    )
        .into_response()
}

fn encode_frame(frame: PullFrame) -> Bytes {
    let mut body =
        serde_json::to_vec(&frame).expect("Docker pull frames contain JSON-compatible values");
    body.push(b'\n');
    Bytes::from(body)
}
