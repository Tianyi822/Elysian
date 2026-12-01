use super::{Ingress, error, json_reply, no_store, same_origin};
use crate::websites::{Error, Websites};
use axum::{
    http::{HeaderMap, HeaderValue, Method, StatusCode, header},
    response::{IntoResponse, Response},
};
use serde_json::json;

pub(super) enum Endpoint<'a> {
    List,
    Runtimes,
    Logs(&'a str),
}

impl<'a> Endpoint<'a> {
    pub(super) fn from_path(path: &'a str) -> Option<Self> {
        match path {
            "/api/websites" => Some(Self::List),
            "/api/websites/runtimes" => Some(Self::Runtimes),
            _ => {
                let id = path.strip_prefix("/api/websites/")?.strip_suffix("/logs")?;
                (!id.is_empty() && !id.contains('/')).then_some(Self::Logs(id))
            }
        }
    }
}

pub(super) async fn route(
    websites: Option<&Websites>,
    method: Method,
    endpoint: Endpoint<'_>,
    headers: &HeaderMap,
    ingress: Ingress,
) -> Response {
    let Some(websites) = websites.filter(|websites| websites.available()) else {
        return error(
            StatusCode::SERVICE_UNAVAILABLE,
            "真实网站管理仅在 Docker 环境可用",
        );
    };
    if method != Method::GET {
        if method != Method::HEAD && !same_origin(headers, ingress) {
            return error(StatusCode::FORBIDDEN, "请求来源不允许");
        }
        return (
            StatusCode::METHOD_NOT_ALLOWED,
            [(header::ALLOW, HeaderValue::from_static("GET"))],
        )
            .into_response();
    }
    match endpoint {
        Endpoint::Runtimes => match websites.runtimes.get().await {
            Ok(report) => no_store(json_reply(StatusCode::OK, &*report)),
            Err(detail) => error(StatusCode::SERVICE_UNAVAILABLE, &detail),
        },
        Endpoint::List => match websites.list().await {
            Ok(report) => json_reply(StatusCode::OK, report),
            Err(error) => project_error(error),
        },
        Endpoint::Logs(id) => match websites.logs(id).await {
            Ok(logs) => {
                let mut response = no_store(json_reply(StatusCode::OK, json!({"logs":logs})));
                response
                    .headers_mut()
                    .insert(header::PRAGMA, HeaderValue::from_static("no-cache"));
                response
            }
            Err(error) => project_error(error),
        },
    }
}

fn project_error(cause: Error) -> Response {
    match cause {
        Error::InvalidContainerId => error(StatusCode::BAD_REQUEST, "容器 ID 无效"),
        Error::NotFound(id) => error(StatusCode::NOT_FOUND, &format!("未找到项目 {id}")),
        Error::NoContainer => error(StatusCode::CONFLICT, "站点没有容器"),
        Error::Failed(detail) => error(StatusCode::INTERNAL_SERVER_ERROR, &detail),
    }
}
