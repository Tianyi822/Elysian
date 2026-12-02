mod containers;

use super::{
    Ingress, Permit, error, internal, json_reply, ok, plain_not_found, read_json, same_origin,
};
use crate::{
    database::{
        containers::Service as ContainerDatabases,
        sqlite::{Error, Snapshot, Sqlite},
    },
    logs::AuditTarget,
};
use axum::{
    body::Body,
    extract::Request,
    http::{Method, StatusCode, header},
    response::Response,
};
use percent_encoding::percent_decode_str;
use std::sync::Arc;

pub(super) async fn route(
    sqlite: Option<Arc<Sqlite>>,
    databases: Option<Arc<ContainerDatabases>>,
    req: Request,
    path: &str,
    ingress: Ingress,
    permit: Option<Permit>,
) -> Response {
    if sqlite.is_none() && databases.is_none() {
        return error(
            StatusCode::SERVICE_UNAVAILABLE,
            "真实数据库仅在 Docker 环境可用",
        );
    }
    if !matches!(*req.method(), Method::GET | Method::HEAD) && !same_origin(req.headers(), ingress)
    {
        return error(StatusCode::FORBIDDEN, "请求来源不允许");
    }
    if containers::matches(req.method(), path) {
        let Some(databases) = databases else {
            return error(StatusCode::SERVICE_UNAVAILABLE, "容器数据库服务不可用");
        };
        return containers::route(databases, req, path, permit).await;
    }
    let Some(sqlite) = sqlite else {
        return match (req.method(), path) {
            (&Method::GET | &Method::POST, "/sqlite") | (&Method::POST, "/sqlite/import") => {
                error(StatusCode::SERVICE_UNAVAILABLE, "SQLite 服务不可用")
            }
            (method, path)
                if path
                    .strip_prefix("/sqlite/")
                    .is_some_and(|path| sqlite_route(method, path)) =>
            {
                error(StatusCode::SERVICE_UNAVAILABLE, "SQLite 服务不可用")
            }
            _ => plain_not_found(),
        };
    };
    match (req.method(), path) {
        (&Method::GET, "/sqlite") => {
            return match sqlite.list().await {
                Ok(rows) => json_reply(StatusCode::OK, rows),
                Err(cause) => failed(cause),
            };
        }
        (&Method::POST, "/sqlite" | "/sqlite/import") => {}
        (method, path)
            if path
                .strip_prefix("/sqlite/")
                .is_some_and(|path| sqlite_route(method, path)) => {}
        _ => return plain_not_found(),
    }

    let path = path.to_owned();
    // A disconnected client must not release the maintenance permit before the worker
    // finishes or an interrupted upload has discarded its staging file.
    tokio::spawn(async move {
        let _permit = permit;
        match serve(&sqlite, req, &path).await {
            Ok(response) => response,
            Err(cause) => failed(cause),
        }
    })
    .await
    .unwrap_or_else(|_| internal())
}

async fn serve(sqlite: &Sqlite, req: Request, path: &str) -> Result<Response, Error> {
    if path == "/sqlite" {
        let body = match read_json(req).await {
            Ok(body) => body,
            Err(response) => return Ok(*response),
        };
        let name = body
            .get("name")
            .and_then(serde_json::Value::as_str)
            .unwrap_or_default();
        let mut response = match sqlite.create(name).await {
            Ok(row) => json_reply(StatusCode::CREATED, row),
            Err(cause) => failed(cause),
        };
        if !name.trim().is_empty() {
            response
                .extensions_mut()
                .insert(AuditTarget(name.trim().into()));
        }
        return Ok(response);
    }
    if path == "/sqlite/import" && req.method() == Method::POST {
        let name = form_urlencoded::parse(req.uri().query().unwrap_or_default().as_bytes())
            .find_map(|(key, value)| (key == "name").then_some(value.into_owned()))
            .unwrap_or_default();
        let content_type = req
            .headers()
            .get(header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .unwrap_or_default()
            .to_owned();
        let declared = req
            .headers()
            .get(header::CONTENT_LENGTH)
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.parse().ok())
            .unwrap_or(0);
        let row = sqlite
            .import(
                &name,
                req.into_body().into_data_stream(),
                declared,
                &content_type,
            )
            .await?;
        return Ok(json_reply(StatusCode::CREATED, row));
    }

    let relative = path.strip_prefix("/sqlite/").expect("SQLite route");
    let (raw_id, action) = relative.split_once('/').unwrap_or((relative, ""));
    let decoded = percent_decode_str(raw_id).decode_utf8_lossy();
    let id = decoded.strip_prefix("sqlite-").unwrap_or(&decoded);
    match (req.method(), action) {
        (&Method::GET, "download") => Ok(snapshot_response(sqlite.download(id).await?)),
        (&Method::POST, "reconcile") => Ok(match sqlite.reconcile(id).await? {
            Some(row) => json_reply(StatusCode::OK, row),
            None => Response::builder()
                .header(header::CONTENT_TYPE, "application/json; charset=utf-8")
                .body(Body::empty())
                .expect("valid SQLite response"),
        }),
        (&Method::DELETE, "registration") => {
            sqlite.forget(id).await?;
            Ok(ok())
        }
        (&Method::DELETE, "") => {
            let body = match read_json(req).await {
                Ok(body) => body,
                Err(response) => return Ok(*response),
            };
            if body.get("confirm").and_then(serde_json::Value::as_str) != Some("DELETE_SQLITE_FILE")
            {
                return Ok(error(StatusCode::BAD_REQUEST, "必须确认删除 SQLite 文件"));
            }
            sqlite.remove(id).await?;
            Ok(ok())
        }
        _ => Ok(plain_not_found()),
    }
}

fn sqlite_route(method: &Method, relative: &str) -> bool {
    let (id, action) = relative.split_once('/').unwrap_or((relative, ""));
    !id.is_empty()
        && matches!(
            (method, action),
            (&Method::GET, "download")
                | (&Method::POST, "reconcile")
                | (&Method::DELETE, "registration" | "")
        )
}

fn snapshot_response(snapshot: Snapshot) -> Response {
    Response::builder()
        .header(header::CONTENT_TYPE, "application/vnd.sqlite3")
        .header(header::CONTENT_LENGTH, snapshot.bytes)
        .header(
            header::CONTENT_DISPOSITION,
            format!("attachment; filename=\"{}\"", snapshot.name),
        )
        .header(header::CACHE_CONTROL, "no-store")
        .header(header::X_CONTENT_TYPE_OPTIONS, "nosniff")
        .body(Body::from_stream(snapshot.stream()))
        .expect("valid SQLite snapshot headers")
}

fn failed(cause: Error) -> Response {
    error(
        StatusCode::from_u16(cause.status).expect("valid database status"),
        &cause.message,
    )
}
