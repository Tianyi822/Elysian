use super::{
    Ingress, Panel, error, internal, json_reply, plain_not_found, read_json_limit, same_origin,
};
use crate::{
    logs::AuditSummary,
    maintenance::operations::{Error, Input},
    startup::{BUILD_TIME, RELEASE_TAG},
};
use axum::{
    extract::Request,
    http::{Method, StatusCode, header},
    response::Response,
};
use percent_encoding::percent_decode_str;
use serde::Deserialize;
use serde_json::Value;

pub(super) async fn route(
    panel: Panel,
    request: Request,
    path: &str,
    ingress: Ingress,
) -> Response {
    let method = request.method();
    if !matches!(*method, Method::GET | Method::HEAD) && !same_origin(request.headers(), ingress) {
        return error(StatusCode::FORBIDDEN, "请求来源不允许");
    }
    let result = match (method, path.trim_end_matches('/')) {
        (&Method::GET, "") => {
            panel
                .maintenance
                .info(panel.ports, &panel.commit, BUILD_TIME, RELEASE_TAG)
                .await
        }
        (&Method::GET, path @ ("/update" | "/commits")) => {
            let mut channel = None;
            let mut source = None;
            for (key, value) in
                form_urlencoded::parse(request.uri().query().unwrap_or("").as_bytes())
            {
                if key == "channel" {
                    channel.get_or_insert(value);
                } else if key == "source" {
                    source.get_or_insert(value);
                }
            }
            let channel = channel.as_deref().unwrap_or_default();
            let source = source.as_deref().unwrap_or_default();
            if path == "/update" {
                panel
                    .maintenance
                    .check_update(channel, source, &panel.commit)
                    .await
            } else {
                panel
                    .maintenance
                    .update_history(channel, source, &panel.commit)
                    .await
            }
        }
        (&Method::POST, "/update/preflight") => {
            let body = match read_json_limit(request, 8192).await {
                Ok(body) => body,
                Err((status, message)) => return error(status, message),
            };
            let input = match Input::deserialize(body) {
                Ok(input) => input,
                Err(_) => return error(StatusCode::BAD_REQUEST, "资源预检参数无效"),
            };
            panel
                .maintenance
                .preflight_update(input, &panel.commit)
                .await
        }
        (&Method::PUT, "/ports") | (&Method::POST, "/restart" | "/update") => {
            let kind = match path.trim_end_matches('/') {
                "/ports" => "ports",
                "/restart" => "restart",
                _ => "update",
            };
            let origin = request
                .headers()
                .get(header::ORIGIN)
                .and_then(|value| value.to_str().ok())
                .unwrap_or_default()
                .to_owned();
            let body = match read_json_limit(request, 8192).await {
                Ok(body) => body,
                Err((status, message)) => return error(status, message),
            };
            let input = match Input::deserialize(body) {
                Ok(input) => input,
                Err(_) => {
                    return error(StatusCode::BAD_REQUEST, "维护请求字段无效，端口必须为整数");
                }
            };
            let summary = if kind == "ports" {
                let (front, back) = input.port_fields();
                Some(AuditSummary(format!("前端：{front}；后端回环：{back}")))
            } else {
                None
            };
            let submit = tokio::spawn(async move {
                panel
                    .maintenance
                    .submit(kind, input, panel.ports, &origin, &panel.commit)
                    .await
            })
            .await;
            let mut response = match submit {
                Ok(result) => reply(StatusCode::ACCEPTED, result),
                Err(_) => internal(),
            };
            if let Some(summary) = summary {
                response.extensions_mut().insert(summary);
            }
            return response;
        }
        (&Method::POST, path)
            if path.starts_with("/tasks/") && path.ends_with("/cli-registration/retry") =>
        {
            let Some(id) = path
                .strip_prefix("/tasks/")
                .and_then(|tail| tail.strip_suffix("/cli-registration/retry"))
                .filter(|id| !id.is_empty() && !id.contains('/'))
            else {
                return plain_not_found();
            };
            let id = percent_decode_str(id).decode_utf8_lossy().into_owned();
            let outcome = tokio::spawn(async move {
                panel
                    .maintenance
                    .retry_cli_registration(&id, &panel.commit)
                    .await
            })
            .await;
            return match outcome {
                Ok(result) => reply(StatusCode::OK, result),
                Err(_) => internal(),
            };
        }
        (&Method::GET, path) if path.starts_with("/tasks/by-request/") => {
            let id = &path["/tasks/by-request/".len()..];
            if id.contains('/') {
                return plain_not_found();
            }
            let id = percent_decode_str(id).decode_utf8_lossy();
            panel.maintenance.by_request(&id, &panel.commit).await
        }
        (&Method::GET, path) if path.starts_with("/tasks/") => {
            let id = &path["/tasks/".len()..];
            if id.contains('/') {
                return plain_not_found();
            }
            let id = percent_decode_str(id).decode_utf8_lossy();
            let offset = form_urlencoded::parse(request.uri().query().unwrap_or("").as_bytes())
                .find_map(|(key, value)| (key == "offset").then_some(value))
                .unwrap_or_default();
            panel.maintenance.report(&id, &offset, &panel.commit).await
        }
        _ => return plain_not_found(),
    };
    reply(StatusCode::OK, result)
}

fn reply(status: StatusCode, result: Result<Value, Error>) -> Response {
    match result {
        Ok(value) => json_reply(status, value),
        Err(Error::Invalid(message)) => error(StatusCode::BAD_REQUEST, message),
        Err(Error::Missing(message)) => error(StatusCode::NOT_FOUND, message),
        Err(Error::Unavailable(message)) => error(StatusCode::SERVICE_UNAVAILABLE, message),
        Err(Error::Upstream(failure)) => error(StatusCode::BAD_GATEWAY, &failure.to_string()),
        Err(Error::Conflict) => error(
            StatusCode::CONFLICT,
            "面板维护任务尚未完成，请等待或处理恢复错误",
        ),
        Err(Error::State(failure)) => {
            eprintln!("面板维护请求失败：{failure}");
            internal()
        }
    }
}
