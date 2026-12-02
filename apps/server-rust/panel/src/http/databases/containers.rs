use super::{Permit, error, json_reply, ok, plain_not_found, read_json};
use crate::{
    database::containers::{CreateRequest, Error, Service},
    logs::{AuditSummary, AuditTarget},
};
use axum::{
    extract::Request,
    http::{Method, StatusCode, header},
    response::Response,
};
use percent_encoding::percent_decode_str;
use std::sync::Arc;

pub(super) fn matches(method: &Method, path: &str) -> bool {
    if matches!(path, "" | "/") {
        return matches!(*method, Method::GET | Method::POST);
    }
    path.strip_prefix('/')
        .and_then(|path| path.split_once('/'))
        .is_some_and(|(id, action)| {
            !id.is_empty()
                && id != "sqlite"
                && matches!(
                    (method, action),
                    (&Method::POST, "reveal" | "adopt" | "reconcile")
                        | (&Method::DELETE, "adoption" | "container" | "registration")
                )
        })
}

pub(super) async fn route(
    service: Arc<Service>,
    req: Request,
    path: &str,
    permit: Option<Permit>,
) -> Response {
    if matches!(path, "" | "/") {
        return match *req.method() {
            Method::GET => match service.list().await {
                Ok(rows) => json_reply(StatusCode::OK, rows),
                Err(error) => failed(error),
            },
            _ => create(&service, req, permit).await,
        };
    }
    let (id, action) = path[1..].split_once('/').expect("database container route");
    let id = percent_decode_str(id).decode_utf8_lossy().into_owned();
    if action == "reveal" {
        return reveal(&service, &id, req.uri().query().unwrap_or_default()).await;
    }
    let action = action.to_owned();
    let worker = service.clone();
    match service
        .track_write(
            permit,
            async move { mutate(&worker, req, &id, &action).await },
        )
        .await
    {
        Ok(Ok(response)) => response,
        Ok(Err(error)) | Err(error) => failed(error),
    }
}

async fn create(service: &Arc<Service>, req: Request, permit: Option<Permit>) -> Response {
    let body = match read_json(req).await {
        Ok(body) => body,
        Err(response) => return *response,
    };
    let input = match CreateRequest::parse(&body) {
        Ok(input) => input,
        Err(error) => return failed(error),
    };
    let target = AuditTarget(input.container_name.clone());
    let summary = AuditSummary(format!("{}:{}", input.engine(), input.version_tag));
    let worker = service.clone();
    let mut response = match service
        .track_write(permit, async move { worker.create(input).await })
        .await
    {
        Ok(Ok(created)) => json_reply(StatusCode::CREATED, created),
        Ok(Err(error)) | Err(error) => failed(error),
    };
    response.extensions_mut().insert(target);
    response.extensions_mut().insert(summary);
    response
}

async fn reveal(service: &Service, id: &str, query: &str) -> Response {
    let mut database = None;
    let mut username = None;
    for (key, value) in form_urlencoded::parse(query.as_bytes()) {
        match key.as_ref() {
            "database" => {
                database.get_or_insert(value);
            }
            "username" => {
                username.get_or_insert(value);
            }
            _ => (),
        }
    }
    if database.is_some() != username.is_some() {
        return error(
            StatusCode::BAD_REQUEST,
            "按数据库用户读取凭据时必须同时提供 database 与 username",
        );
    }
    match service
        .reveal(
            id,
            database.as_deref().unwrap_or_default(),
            username.as_deref().unwrap_or_default(),
        )
        .await
    {
        Ok(secret) => {
            let mut response = json_reply(StatusCode::OK, secret);
            response.headers_mut().insert(
                header::CACHE_CONTROL,
                header::HeaderValue::from_static("no-store"),
            );
            response
                .headers_mut()
                .insert(header::PRAGMA, header::HeaderValue::from_static("no-cache"));
            response
        }
        Err(error) => failed(error),
    }
}

async fn mutate(
    service: &Service,
    req: Request,
    id: &str,
    action: &str,
) -> Result<Response, Error> {
    match action {
        "adopt" => {
            let body = match read_json(req).await {
                Ok(body) => body,
                Err(response) => return Ok(*response),
            };
            let row = service
                .adopt(
                    id,
                    body["username"].as_str().unwrap_or_default(),
                    body["password"].as_str().unwrap_or_default(),
                )
                .await?;
            let mut response = json_reply(StatusCode::OK, row);
            response.headers_mut().insert(
                header::CACHE_CONTROL,
                header::HeaderValue::from_static("no-store"),
            );
            Ok(response)
        }
        "reconcile" => Ok(json_reply(StatusCode::OK, service.reconcile(id).await?)),
        "registration" => {
            service.forget(id).await?;
            Ok(ok())
        }
        "adoption" => {
            service.release(id).await?;
            Ok(ok())
        }
        "container" => {
            let body = match read_json(req).await {
                Ok(body) => body,
                Err(response) => return Ok(*response),
            };
            if body["confirm"] != "DELETE_CONTAINER_AND_DATA" {
                return Ok(error(StatusCode::BAD_REQUEST, "必须确认删除容器及全部数据"));
            }
            service.remove(id).await?;
            Ok(ok())
        }
        _ => Ok(plain_not_found()),
    }
}

fn failed(Error(status, message): Error) -> Response {
    error(
        StatusCode::from_u16(status).expect("valid database status"),
        &message,
    )
}
