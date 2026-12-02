use super::{Ingress, error, json_reply, read_json, same_origin};
use crate::{
    maintenance::Permit,
    security::users::{Change, Error, Input, Users, create_name},
};
use axum::{
    extract::Request,
    http::{Method, StatusCode},
    response::Response,
};
use percent_encoding::percent_decode_str;
use serde_json::{Value, json};

pub(super) async fn route(
    users: Option<&Users>,
    request: Request,
    path: &str,
    ingress: Ingress,
    permit: Option<Permit>,
) -> Response {
    let Some(users) = users else {
        return error(
            StatusCode::SERVICE_UNAVAILABLE,
            "真实用户管理仅在 Docker 容器内可用",
        );
    };
    let method = request.method().clone();
    if !matches!(method, Method::GET | Method::HEAD) && !same_origin(request.headers(), ingress) {
        return error(StatusCode::FORBIDDEN, "请求来源不允许");
    }

    let id = path
        .strip_prefix('/')
        .filter(|id| !id.is_empty() && !id.contains('/'));
    match (&method, path, id) {
        (&Method::GET, "" | "/", _) => reply(users.list().await.map(|rows| json!({"users": rows}))),
        (&Method::POST, "/sync", _) => {
            reply(users.list().await.map(|rows| json!({"total": rows.len()})))
        }
        (&Method::POST, "" | "/", _) => {
            let body = match read_json(request).await {
                Ok(body) => body,
                Err(response) => return *response,
            };
            let change =
                create_name(&body).and_then(|name| Ok(Change::Create(name, Input::read(&body)?)));
            mutate(users, change, permit).await
        }
        (&Method::PUT, _, Some(id)) => {
            let body = match read_json(request).await {
                Ok(body) => body,
                Err(response) => return *response,
            };
            let change = Input::read(&body).map(|input| Change::Update(decode(id), input));
            mutate(users, change, permit).await
        }
        (&Method::DELETE, _, Some(id)) => {
            mutate(users, Ok(Change::Remove(decode(id))), permit).await
        }
        _ => {
            let path = if path.is_empty() {
                "/".into()
            } else {
                decode(path)
            };
            error(
                StatusCode::NOT_FOUND,
                &format!("未知用户管理端点：{method} {path}"),
            )
        }
    }
}

async fn mutate(users: &Users, change: Result<Change, Error>, permit: Option<Permit>) -> Response {
    match change {
        Ok(change) => reply(users.change(change, permit).await),
        Err(error) => reply(Err(error)),
    }
}

fn decode(raw: &str) -> String {
    percent_decode_str(raw).decode_utf8_lossy().into_owned()
}

fn reply(result: Result<Value, Error>) -> Response {
    match result {
        Ok(value) => json_reply(StatusCode::OK, value),
        Err(Error::Invalid(message)) => error(StatusCode::BAD_REQUEST, &message),
        Err(Error::Failed(message)) => error(StatusCode::INTERNAL_SERVER_ERROR, &message),
    }
}
