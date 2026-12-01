use super::{Problem, failure, json_reply, read};
use crate::harness::{
    attachments::{self, Upload},
    batch::pool::BatchService,
};
use axum::{
    body::Body,
    extract::{DefaultBodyLimit, FromRequest, Multipart, Request, multipart::MultipartError},
    http::{HeaderValue, Method, StatusCode, header},
    response::{IntoResponse, Response},
};
use percent_encoding::percent_decode_str;
use serde_json::json;
use tokio_util::sync::CancellationToken;

const PART_LIMIT: usize = 8 * 1024 * 1024;
const REQUEST_LIMIT: usize = PART_LIMIT + 65_536;

pub(super) async fn upload(
    service: Option<BatchService>,
    mut req: Request,
) -> Result<Response, Problem> {
    if req.method() != Method::POST {
        return Err(Problem::new(
            405,
            "method-not-allowed",
            "任务运行端点不支持此请求方法",
        ));
    }
    let service =
        service.ok_or_else(|| Problem::new(503, "unavailable", "Agent 会话服务不可用"))?;
    let content_type = req
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.parse::<mime::Mime>().ok());
    if content_type.is_none_or(|value| value.essence_str() != "multipart/form-data") {
        return Err(Problem::new(
            400,
            "invalid-content-type",
            "附件上传需要 multipart/form-data",
        ));
    }
    DefaultBodyLimit::max(REQUEST_LIMIT).apply(&mut req);
    let mut multipart = Multipart::from_request(req, &())
        .await
        .map_err(|_| invalid_upload())?;
    let mut files = Vec::new();
    while let Some(mut field) = multipart.next_field().await.map_err(multipart_problem)? {
        if field.name() != Some("file") {
            return Err(Problem::new(
                400,
                "invalid-upload",
                "附件上传的每个部分必须名为 file",
            ));
        }
        let name = field.file_name().unwrap_or_default().to_owned();
        let mut content = Vec::new();
        while let Some(chunk) = field.chunk().await.map_err(multipart_problem)? {
            if chunk.len() > PART_LIMIT - content.len() {
                return Err(Problem::new(
                    400,
                    "attachment-too-large",
                    "单张图片不能超过 8 MiB",
                ));
            }
            content.extend_from_slice(&chunk);
        }
        files.push(Upload { name, content });
    }
    let cancel = CancellationToken::new();
    let _guard = cancel.clone().drop_guard();
    let result =
        tokio::task::spawn_blocking(move || attachments::upload(service.store(), files, &cancel))
            .await
            .map_err(|_| Problem::internal())?;
    Ok(match result {
        Ok(items) => json_reply(StatusCode::CREATED, json!({"items":items})),
        Err(error) => failure(error.status, error.code, &error.message),
    })
}

fn invalid_upload() -> Problem {
    Problem::new(400, "invalid-upload", "附件上传格式无效")
}

fn multipart_problem(error: MultipartError) -> Problem {
    if error.status() == StatusCode::PAYLOAD_TOO_LARGE {
        Problem::new(413, "input-too-large", "请求体超过容量限制")
    } else {
        invalid_upload()
    }
}

pub(super) async fn route(
    service: Option<BatchService>,
    method: Method,
    id: &str,
) -> Result<Response, Problem> {
    if !matches!(method, Method::GET | Method::DELETE) {
        return Err(Problem::new(
            405,
            "method-not-allowed",
            "任务运行端点不支持此请求方法",
        ));
    }
    let service =
        service.ok_or_else(|| Problem::new(503, "unavailable", "Agent 会话服务不可用"))?;
    let missing = || Problem::new(400, "attachment-not-found", "附件不存在");
    let id = percent_decode_str(id)
        .decode_utf8()
        .map_err(|_| missing())?
        .into_owned();
    if method == Method::GET {
        let image = read(move || service.store().attachment(&id))
            .await?
            .ok_or_else(missing)?;
        let mime_type = match image.mime_type.as_str() {
            "image/jpeg" => "image/jpeg",
            "image/png" => "image/png",
            _ => return Err(Problem::new(503, "storage-unavailable", "附件存储格式无效")),
        };
        let length = HeaderValue::from(image.content.len());
        let mut response = Response::new(Body::from(image.content));
        response
            .headers_mut()
            .insert(header::CONTENT_TYPE, HeaderValue::from_static(mime_type));
        response
            .headers_mut()
            .insert(header::CONTENT_LENGTH, length);
        response.headers_mut().insert(
            header::X_CONTENT_TYPE_OPTIONS,
            HeaderValue::from_static("nosniff"),
        );
        return Ok(response);
    }
    let cancel = CancellationToken::new();
    let _guard = cancel.clone().drop_guard();
    tokio::task::spawn_blocking(move || {
        let store = service.store();
        store.update(&cancel, &mut |tx| {
            if store.write_faulted() {
                return Err(std::io::Error::other("运行存储已暂停写入"));
            }
            tx.delete_unbound_attachment(&id)
        })
    })
    .await
    .map_err(|_| Problem::internal())?
    .map_err(Problem::update)?;
    Ok(StatusCode::NO_CONTENT.into_response())
}
