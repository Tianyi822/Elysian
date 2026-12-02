use super::{Ingress, error, json_reply, read_json, same_origin};
use crate::{
    auth::Session,
    docker::Docker,
    logs::Logs,
    terminals::{Close, Registry},
};
use axum::{
    extract::{FromRequestParts, Request, ws::WebSocketUpgrade},
    http::{HeaderValue, Method, StatusCode, header},
    response::Response,
};
use serde_json::json;
use std::time::Duration;

#[cfg(test)]
mod tests;

const UNAVAILABLE: &str = "真实终端仅在 Docker 容器内可用";
const ORIGIN: &str = "请求来源不允许";
const UPGRADE: &str = "终端协议已更新，请刷新面板";
const WS_LIMIT: usize = 64 * 1024;

pub(super) async fn route(
    registry: Option<Registry>,
    req: Request,
    path: &str,
    ingress: Ingress,
    session: Session,
    logs: Option<Logs>,
) -> Response {
    let Some(registry) = registry else {
        return error(StatusCode::SERVICE_UNAVAILABLE, UNAVAILABLE);
    };
    let method = req.method();
    if !matches!(*method, Method::GET | Method::HEAD) && !same_origin(req.headers(), ingress) {
        return error(StatusCode::FORBIDDEN, ORIGIN);
    }
    match (method, path) {
        (&Method::GET, "/status") => json_reply(StatusCode::OK, json!({ "ok": true })),
        (&Method::GET, "/sessions") => {
            let mut response = json_reply(StatusCode::OK, registry.list(&session));
            response
                .headers_mut()
                .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
            response
        }
        (&Method::POST, "/sessions/kill") => {
            let body = match read_json(req).await {
                Ok(body) => body,
                Err(response) => return *response,
            };
            let Some(id) = body
                .get("session")
                .and_then(|id| id.as_str())
                .filter(|id| !id.is_empty())
            else {
                return error(StatusCode::BAD_REQUEST, "终端会话请求无效");
            };
            match registry.kill(id).await {
                Ok(true) => json_reply(StatusCode::OK, json!({ "ok": true })),
                Ok(false) => error(StatusCode::NOT_FOUND, "终端会话不存在或已结束"),
                Err(failure) => error(StatusCode::SERVICE_UNAVAILABLE, &failure.to_string()),
            }
        }
        (&Method::GET, "/ws") => upgrade(registry, req, ingress, session, logs, None).await,
        _ => {
            let path = if path.is_empty() { "/" } else { path };
            error(
                StatusCode::NOT_FOUND,
                &format!("未知终端端点：{method} {path}"),
            )
        }
    }
}

pub(super) fn container_id(path: &str) -> Option<&str> {
    let id = path
        .strip_prefix("/api/docker/containers/")?
        .strip_suffix("/terminal")?;
    (!id.is_empty() && !id.contains('/')).then_some(id)
}

pub(super) async fn container(
    registry: Registry,
    docker: &Docker,
    id: &str,
    req: Request,
    ingress: Ingress,
    session: Session,
    logs: Option<Logs>,
) -> Response {
    if let Some(message) = docker.unavailable() {
        return error(StatusCode::SERVICE_UNAVAILABLE, &message);
    }
    upgrade(registry, req, ingress, session, logs, Some((docker, id))).await
}

async fn upgrade(
    registry: Registry,
    req: Request,
    ingress: Ingress,
    session: Session,
    logs: Option<Logs>,
    container: Option<(&Docker, &str)>,
) -> Response {
    if !same_origin(req.headers(), ingress) {
        return error(StatusCode::FORBIDDEN, ORIGIN);
    }
    let supported = req
        .uri()
        .query()
        .and_then(|query| {
            form_urlencoded::parse(query.as_bytes())
                .find(|(key, _)| key == "protocol")
                .map(|(_, value)| value == "3")
        })
        .unwrap_or(false);
    let terminal = if let Some((docker, id)) = container.filter(|_| supported) {
        let terminal = match docker.terminal(id).await {
            Ok(terminal) => terminal,
            Err(cause) => return error(cause.status(), &cause.to_string()),
        };
        if let Some(logs) = logs.clone() {
            let id = id.to_owned();
            let _ = tokio::task::spawn_blocking(move || {
                logs.terminal_operation(
                    "containers",
                    "打开容器终端",
                    &format!("/api/docker/containers/{id}/terminal"),
                    Some(format!("容器 {id}")),
                    true,
                    Some(200),
                )
            })
            .await;
        }
        Some(terminal)
    } else {
        None
    };
    let (mut parts, _) = req.into_parts();
    let upgrade = match WebSocketUpgrade::from_request_parts(&mut parts, &()).await {
        Ok(upgrade) => upgrade,
        Err(_) if !supported => return error(StatusCode::BAD_REQUEST, UPGRADE),
        Err(_) => return error(StatusCode::BAD_REQUEST, "终端请求必须使用 WebSocket"),
    };
    let upgrade = upgrade
        .max_message_size(WS_LIMIT)
        .max_frame_size(WS_LIMIT)
        .write_buffer_size(0)
        .max_write_buffer_size(2 * WS_LIMIT);
    if !supported {
        return upgrade.on_upgrade(async |mut socket| {
            let _ = tokio::time::timeout(
                Duration::from_secs(1),
                socket.send(Close(1008, UPGRADE).message()),
            )
            .await;
        });
    }
    let tracking = registry.track_socket();
    upgrade.on_upgrade(async move |socket| {
        let _tracking = tracking;
        registry.serve(socket, session, logs, terminal).await;
    })
}
