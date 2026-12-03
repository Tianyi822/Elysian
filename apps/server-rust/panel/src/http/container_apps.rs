use super::{Ingress, error, internal, json_reply, no_store, read_json_limit, same_origin};
use crate::{
    container_apps::{BuildInput, Error, MAX_FILE_BYTES, MAX_TEXT_BYTES, Result, Service},
    docker,
    maintenance::Permit,
};
use axum::{
    body::to_bytes,
    extract::Request,
    http::{HeaderMap, Method, StatusCode, header},
    response::{IntoResponse, Response},
};
use futures_util::TryStreamExt;
use serde::Serialize;
use serde_json::{Value, json};
use std::{io, sync::Arc, time::SystemTime};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio_util::io::StreamReader;

pub(super) async fn route(
    service: Arc<Service>,
    request: Request,
    path: &str,
    ingress: Ingress,
    permit: Option<Permit>,
    docker: Option<&docker::Docker>,
) -> Response {
    let method = request.method();
    if !matches!(*method, Method::GET | Method::HEAD) && !same_origin(request.headers(), ingress) {
        return error(StatusCode::FORBIDDEN, "请求来源不允许");
    }
    if matches!(path, "" | "/") {
        return match *method {
            Method::GET => {
                run(StatusCode::OK, move || {
                    Ok(json!({ "apps": service.list()? }))
                })
                .await
            }
            Method::POST => create(service, request, permit).await,
            _ => method_not_allowed("GET, POST"),
        };
    }
    let parts: Vec<_> = path.strip_prefix('/').unwrap_or(path).split('/').collect();
    let Some((raw_slug, endpoint)) = parts.split_first().filter(|(slug, _)| !slug.is_empty())
    else {
        return unknown();
    };
    let slug = decode(raw_slug);
    let query = request.uri().query().unwrap_or("").as_bytes();
    let parameter = |name| {
        form_urlencoded::parse(query)
            .find(|(key, _)| key == name)
            .map(|(_, value)| value.into_owned())
            .unwrap_or_default()
    };
    let relative = parameter("path");
    let engine = docker.and_then(docker::Docker::service);
    match (method, endpoint) {
        (&Method::DELETE, [] | [""]) => {
            let guard = match service.lock_editable(&slug).await {
                Ok(guard) => guard,
                Err(cause) => return failure(cause),
            };
            empty(move || {
                let (_permit, _guard) = (permit, guard);
                service.remove(&slug)
            })
            .await
        }
        (&Method::GET, ["files"]) => {
            run(StatusCode::OK, move || {
                Ok(json!({ "files": service.list_files(&slug)? }))
            })
            .await
        }
        (&Method::PUT, ["files"]) => upload(service, slug, relative, request, permit).await,
        (&Method::DELETE, ["files"]) => {
            let guard = match service.lock_editable(&slug).await {
                Ok(guard) => guard,
                Err(cause) => return failure(cause),
            };
            empty(move || {
                let (_permit, _guard) = (permit, guard);
                service.delete_file(&slug, &relative)
            })
            .await
        }
        (&Method::GET, ["content"]) => {
            run(StatusCode::OK, move || service.content(&slug, &relative)).await
        }
        (&Method::PUT, ["content"]) => edit(service, slug, relative, request, permit).await,
        (&Method::GET, ["compose-check"]) => {
            run(StatusCode::OK, move || {
                service.check_compose(&slug, &relative)
            })
            .await
        }
        (&Method::POST, ["builds", "preview"]) => {
            let Some(engine) = engine else {
                return error(StatusCode::SERVICE_UNAVAILABLE, "Docker 服务未就绪");
            };
            preview(service, slug, request, engine).await
        }
        (&Method::GET | &Method::POST, ["builds"])
        | (&Method::GET, ["builds", _] | ["builds", _, "logs"])
        | (&Method::POST, ["builds", _, "cancel"])
            if engine.is_none() =>
        {
            error(StatusCode::SERVICE_UNAVAILABLE, "Docker 服务未就绪")
        }
        (&Method::POST, ["builds"]) => {
            let docker = docker.expect("engine readiness checked").clone();
            submit(service, slug, request, docker, permit).await
        }
        (&Method::POST, ["builds", id, "cancel"]) => {
            let id = decode(id);
            run(StatusCode::ACCEPTED, move || {
                let _permit = permit;
                service.cancel_build(&slug, &id)?;
                Ok(json!({"ok":true}))
            })
            .await
        }
        (&Method::GET, ["builds"]) => {
            let response = run(StatusCode::OK, move || {
                Ok(json!({ "builds": service.list_builds(&slug)? }))
            })
            .await;
            cache_build_response(response)
        }
        (&Method::GET, ["builds", id]) => {
            let id = decode(id);
            let response = run(StatusCode::OK, move || service.get_build(&slug, &id)).await;
            cache_build_response(response)
        }
        (&Method::GET, ["builds", id, "logs"]) => {
            let id = decode(id);
            let offset = parameter("offset");
            run(StatusCode::OK, move || {
                service.build_logs(&slug, &id, &offset)
            })
            .await
        }
        (_, [] | [""]) => method_not_allowed("DELETE"),
        (_, ["files"]) => method_not_allowed("DELETE, GET, PUT"),
        (_, ["content"]) => method_not_allowed("GET, PUT"),
        (_, ["compose-check"]) => method_not_allowed("GET"),
        _ => unknown(),
    }
}

fn decode(value: &str) -> String {
    percent_encoding::percent_decode_str(value)
        .decode_utf8_lossy()
        .into_owned()
}

fn cache_build_response(response: Response) -> Response {
    if response.status() == StatusCode::OK {
        no_store(response)
    } else {
        response
    }
}

async fn preview(
    service: Arc<Service>,
    slug: String,
    request: Request,
    docker: &docker::Service,
) -> Response {
    let workspace = match tokio::task::spawn_blocking({
        let slug = slug.clone();
        move || service.directory(&slug)
    })
    .await
    {
        Ok(Ok(workspace)) => workspace,
        Ok(Err(cause)) => return failure(cause),
        Err(_) => return internal(),
    };
    let input = match build_input(request, false).await {
        Ok(input) => input,
        Err(response) => return *response,
    };
    match input.inspect(slug, workspace, docker).await {
        Ok(preview) => json_reply(StatusCode::OK, preview),
        Err(cause) => failure(cause),
    }
}

async fn submit(
    service: Arc<Service>,
    slug: String,
    request: Request,
    docker: docker::Docker,
    permit: Option<Permit>,
) -> Response {
    let input = match build_input(request, true).await {
        Ok(input) => input,
        Err(response) => return *response,
    };
    match service
        .submit_build(slug, input, docker, permit, None)
        .await
    {
        Ok(task) => json_reply(StatusCode::ACCEPTED, task),
        Err(cause) => failure(cause),
    }
}

async fn build_input(
    request: Request,
    submit: bool,
) -> std::result::Result<BuildInput, Box<Response>> {
    match read_json_limit(request, 8 * 1024).await {
        Ok(value) => match BuildInput::decode(value, submit) {
            Ok(input) => Ok(input),
            Err(cause) => Err(Box::new(failure(cause))),
        },
        Err((status, message)) => Err(Box::new(error(status, message))),
    }
}

async fn create(service: Arc<Service>, request: Request, permit: Option<Permit>) -> Response {
    let value = match read_json_limit(request, 8 * 1024).await {
        Ok(value) => value,
        Err((status, message)) => return error(status, message),
    };
    // Go matches JSON field names without regard to ASCII case and treats null strings as absent.
    let mut slug = String::new();
    let mut display_name = String::new();
    if let Some(fields) = value.as_object() {
        for (key, value) in fields {
            let target = match key.to_ascii_lowercase().as_str() {
                "slug" => &mut slug,
                "displayname" => &mut display_name,
                _ => return invalid_create(),
            };
            match value {
                Value::String(value) => target.clone_from(value),
                Value::Null => {}
                _ => return invalid_create(),
            }
        }
    } else if !value.is_null() {
        return invalid_create();
    }
    let guard = match service.lock(&slug).await {
        Ok(guard) => guard,
        Err(cause) => return failure(cause),
    };
    run(StatusCode::CREATED, move || {
        let (_permit, _guard) = (permit, guard);
        service.create(&slug, &display_name, SystemTime::now())
    })
    .await
}

fn invalid_create() -> Response {
    error(StatusCode::BAD_REQUEST, "工作区请求字段无效")
}

async fn edit(
    service: Arc<Service>,
    slug: String,
    path: String,
    request: Request,
    permit: Option<Permit>,
) -> Response {
    let guard = match service.lock_editable(&slug).await {
        Ok(guard) => guard,
        Err(cause) => return failure(cause),
    };
    match validate_path(service.clone(), slug.clone(), path.clone()).await {
        Ok(()) => {}
        Err(response) => return *response,
    }
    if !content_type(request.headers()).eq_ignore_ascii_case("text/plain") {
        return error(
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            "编辑内容必须以 text/plain 提交",
        );
    }
    let bytes = match to_bytes(request.into_body(), MAX_TEXT_BYTES as usize).await {
        Ok(bytes) => bytes,
        Err(cause)
            if std::error::Error::source(&cause)
                .is_some_and(|source| source.is::<http_body_util::LengthLimitError>()) =>
        {
            return failure(Error::TooLarge(MAX_TEXT_BYTES));
        }
        Err(_) => return internal(),
    };
    run(StatusCode::OK, move || {
        let (_permit, _guard) = (permit, guard);
        service.write_content(&slug, &path, &bytes)
    })
    .await
}

async fn upload(
    service: Arc<Service>,
    slug: String,
    path: String,
    request: Request,
    permit: Option<Permit>,
) -> Response {
    let guard = match service.lock_editable(&slug).await {
        Ok(guard) => guard,
        Err(cause) => return failure(cause),
    };
    match validate_path(service.clone(), slug.clone(), path.clone()).await {
        Ok(()) => {}
        Err(response) => return *response,
    }
    if !content_type(request.headers()).eq_ignore_ascii_case("application/octet-stream") {
        return error(
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            "上传内容类型必须为 application/octet-stream",
        );
    }
    let declared = request
        .headers()
        .get(header::CONTENT_LENGTH)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.parse::<u64>().ok());
    if declared.is_some_and(|size| size > MAX_FILE_BYTES) {
        return failure(Error::TooLarge(MAX_FILE_BYTES));
    }
    let (upload, file, guard, permit) = match tokio::task::spawn_blocking(move || {
        let (upload, file) = service.prepare_upload(&slug, &path)?;
        Ok::<_, Error>((upload, file, guard, permit))
    })
    .await
    {
        Ok(Ok(prepared)) => prepared,
        Ok(Err(cause)) => return failure(cause),
        Err(_) => return internal(),
    };
    let mut file = tokio::fs::File::from_std(file);
    let stream = request
        .into_body()
        .into_data_stream()
        .map_err(io::Error::other);
    let mut body = StreamReader::new(stream).take(MAX_FILE_BYTES + 1);
    let length = match tokio::io::copy(&mut body, &mut file).await {
        Ok(length) => length,
        Err(cause) => return failure(cause.into()),
    };
    if length > MAX_FILE_BYTES {
        return failure(Error::TooLarge(MAX_FILE_BYTES));
    }
    if declared.is_some_and(|size| size != length) {
        return error(
            StatusCode::BAD_REQUEST,
            "上传字节数与申报长度不符，请重新上传",
        );
    }
    if let Err(cause) = file.flush().await {
        return failure(cause.into());
    }
    let file = file.into_std().await;
    run(StatusCode::OK, move || {
        let (_permit, _guard) = (permit, guard);
        file.sync_all()?;
        upload.commit()
    })
    .await
}

async fn validate_path(
    service: Arc<Service>,
    slug: String,
    path: String,
) -> std::result::Result<(), Box<Response>> {
    match tokio::task::spawn_blocking(move || service.resolve_path(&slug, &path).map(|_| ())).await
    {
        Ok(result) => result.map_err(|cause| Box::new(failure(cause))),
        Err(_) => Err(Box::new(internal())),
    }
}

fn content_type(headers: &HeaderMap) -> &str {
    headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default()
        .split(';')
        .next()
        .unwrap_or_default()
        .trim()
}

async fn run<T: Serialize + Send + 'static>(
    status: StatusCode,
    work: impl FnOnce() -> Result<T> + Send + 'static,
) -> Response {
    match tokio::task::spawn_blocking(work).await {
        Ok(Ok(value)) => json_reply(status, value),
        Ok(Err(cause)) => failure(cause),
        Err(_) => internal(),
    }
}

async fn empty(work: impl FnOnce() -> Result<()> + Send + 'static) -> Response {
    match tokio::task::spawn_blocking(work).await {
        Ok(Ok(())) => StatusCode::NO_CONTENT.into_response(),
        Ok(Err(cause)) => failure(cause),
        Err(_) => internal(),
    }
}

fn failure(cause: Error) -> Response {
    let status = match cause {
        Error::Invalid(_) => StatusCode::BAD_REQUEST,
        Error::Missing(_) => StatusCode::NOT_FOUND,
        Error::Conflict(_) => StatusCode::CONFLICT,
        Error::TooLarge(_) => StatusCode::PAYLOAD_TOO_LARGE,
        Error::Storage(_) => StatusCode::INTERNAL_SERVER_ERROR,
    };
    error(status, &cause.to_string())
}

fn unknown() -> Response {
    (StatusCode::NOT_FOUND, "404 page not found\n").into_response()
}

fn method_not_allowed(allow: &'static str) -> Response {
    (StatusCode::METHOD_NOT_ALLOWED, [(header::ALLOW, allow)]).into_response()
}

#[cfg(test)]
mod tests;
