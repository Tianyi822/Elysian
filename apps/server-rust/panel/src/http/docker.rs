use super::{Ingress, error, json_reply, ok, same_origin};
use crate::docker::Docker;
use axum::{
    http::{HeaderMap, Method, StatusCode},
    response::Response,
};
use serde::Serialize;

pub(super) async fn route(
    docker: &Docker,
    method: Method,
    path: &str,
    headers: &HeaderMap,
    ingress: Ingress,
) -> Response {
    let Some(service) = docker.service() else {
        return error(
            StatusCode::SERVICE_UNAVAILABLE,
            &docker.unavailable().expect("unavailable Docker state"),
        );
    };
    if !matches!(method, Method::GET | Method::HEAD) && !same_origin(headers, ingress) {
        return error(StatusCode::FORBIDDEN, "请求来源不允许");
    }
    #[derive(Serialize)]
    struct Containers {
        containers: Vec<crate::docker::Container>,
    }
    #[derive(Serialize)]
    struct Images {
        images: Vec<crate::docker::Image>,
    }
    match (&method, path) {
        (&Method::GET, "/status") => ok(),
        (&Method::GET, "/containers") => match service.containers().await {
            Ok(containers) => json_reply(StatusCode::OK, Containers { containers }),
            Err(cause) => error(StatusCode::INTERNAL_SERVER_ERROR, &cause.to_string()),
        },
        (&Method::GET, "/images") => match service.images().await {
            Ok(images) => json_reply(StatusCode::OK, Images { images }),
            Err(cause) => error(StatusCode::INTERNAL_SERVER_ERROR, &cause.to_string()),
        },
        (&Method::GET, "/policy") => json_reply(StatusCode::OK, service.policy()),
        _ => {
            let path = if path.is_empty() { "/" } else { path };
            error(
                StatusCode::NOT_FOUND,
                &format!("未知容器管理端点：{method} {path}"),
            )
        }
    }
}
