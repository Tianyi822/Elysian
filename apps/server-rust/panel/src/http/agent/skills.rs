use super::{Problem, json_reply, parse_query, read_json_value};
use crate::skills::{self, ARCHIVE_LIMIT, Archive, Input, Store};
use axum::{
    extract::{DefaultBodyLimit, FromRequest, Multipart, Request, multipart::MultipartError},
    http::{HeaderValue, Method, StatusCode, header},
    response::Response,
};
use serde::{Deserialize, de::DeserializeOwned};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{sync::Arc, time::Duration};
use tokio::io::AsyncWriteExt;
use tokio_util::sync::CancellationToken;

const META_LIMIT: usize = 64 << 10;
const PREVIEW_LIMIT: usize = 256 << 10;

#[cfg(test)]
mod tests;

pub(super) enum Endpoint<'a> {
    Skills,
    Skill(&'a str),
    File(&'a str),
    Imports,
    Import(&'a str),
    CancelImport(&'a str),
}

impl<'a> Endpoint<'a> {
    pub(super) fn parse(path: &'a str) -> Option<Self> {
        match path {
            "/skills" => return Some(Self::Skills),
            "/skills/imports" => return Some(Self::Imports),
            _ => {}
        }
        if let Some(rest) = path.strip_prefix("/skills/imports/") {
            let (id, tail) = rest.split_once('/').unwrap_or((rest, ""));
            if id.is_empty() {
                return None;
            }
            return match tail {
                "" => Some(Self::Import(id)),
                "cancel" => Some(Self::CancelImport(id)),
                _ => None,
            };
        }
        let rest = path.strip_prefix("/skills/")?;
        let (id, tail) = rest.split_once('/').unwrap_or((rest, ""));
        if id.is_empty() {
            return None;
        }
        match tail {
            "" => Some(Self::Skill(id)),
            "files" => Some(Self::File(id)),
            _ => None,
        }
    }
}

pub(super) async fn route(
    store: Option<Arc<Store>>,
    req: Request,
    endpoint: Endpoint<'_>,
) -> Result<Response, Problem> {
    let store = store
        .ok_or_else(|| Problem::new(503, "extensions-unavailable", "所需 Agent 扩展尚未装配"))?;
    let query = req.uri().query().unwrap_or_default();
    match (req.method(), endpoint) {
        (&Method::GET, Endpoint::Skills) => {
            parse_query(query, &[], 50)?;
            Ok(json_reply(
                StatusCode::OK,
                blocking(move || store.list()).await?,
            ))
        }
        (&Method::GET, Endpoint::Skill(id)) => {
            let id = decoded(id)?;
            let revision = revision(query, false)?;
            Ok(json_reply(
                StatusCode::OK,
                blocking(move || store.get(&id, revision)).await?,
            ))
        }
        (&Method::PUT, Endpoint::Skill(id)) => {
            #[derive(Deserialize)]
            #[serde(rename_all = "camelCase", deny_unknown_fields)]
            struct Enable {
                #[serde(default)]
                expected_revision: i64,
                enabled: Option<bool>,
            }
            let id = decoded(id)?;
            let input: Enable = body(req).await?;
            let enabled = input
                .enabled
                .filter(|_| input.expected_revision > 0)
                .ok_or_else(|| {
                    Problem::new(
                        400,
                        "invalid-enabled-input",
                        "启停操作必须指定 enabled 和当前修订",
                    )
                })?;
            Ok(json_reply(
                StatusCode::OK,
                blocking(move || store.change(&id, input.expected_revision, Some(enabled))).await?,
            ))
        }
        (&Method::DELETE, Endpoint::Skill(id)) => {
            let id = decoded(id)?;
            let revision = revision(query, true)?;
            Ok(json_reply(
                StatusCode::OK,
                blocking(move || store.change(&id, revision, None)).await?,
            ))
        }
        (&Method::GET, Endpoint::File(id)) => {
            let id = decoded(id)?;
            let mut fields = parse_query(query, &["revision", "path"], 50)?;
            let revision = positive(&fields.take("revision"))?;
            let path = fields.take("path");
            if path.is_empty() {
                return Err(Problem::new(
                    400,
                    "invalid-skill-path",
                    "必须指定技能文件路径",
                ));
            }
            let result = blocking({
                let (id, path) = (id.clone(), path.clone());
                move || store.read_file(&id, revision, &path, PREVIEW_LIMIT)
            })
            .await;
            let mut reply =
                json!({"skillId":id, "revision":revision, "path":path, "previewable":false});
            match result {
                Err(error) if error.code == "skill-size-limit" => {
                    reply["reason"] = "too-large".into()
                }
                Err(error) => return Err(error),
                Ok(raw) => match std::str::from_utf8(&raw) {
                    Ok(text) if !text.contains('\0') => {
                        reply["previewable"] = true.into();
                        reply["content"] = text.into();
                    }
                    _ => reply["reason"] = "binary".into(),
                },
            }
            Ok(json_reply(StatusCode::OK, reply))
        }
        (&Method::GET, Endpoint::Imports) => {
            let mut query = parse_query(query, &["cursor", "limit"], 50)?;
            let cursor = query.take("cursor");
            Ok(json_reply(
                StatusCode::OK,
                blocking(move || store.imports(&cursor, query.limit as usize)).await?,
            ))
        }
        (&Method::POST, Endpoint::Imports) => {
            tokio::time::timeout(Duration::from_secs(300), start(store, req))
                .await
                .map_err(|_| Problem::new(408, "request-cancelled", "技能导入请求已超时"))?
        }
        (&Method::GET | &Method::DELETE, Endpoint::Import(id)) => {
            let id = decoded(id)?;
            parse_query(query, &[], 50)?;
            let delete = req.method() == Method::DELETE;
            let task = blocking(move || {
                if delete {
                    store.delete_import(&id)
                } else {
                    store.get_import(&id)
                }
            })
            .await?;
            Ok(json_reply(StatusCode::OK, task))
        }
        (&Method::POST, Endpoint::CancelImport(id)) => {
            let id = decoded(id)?;
            let task = blocking(move || store.cancel_import(&id)).await?;
            Ok(json_reply(
                if task.pending() {
                    StatusCode::ACCEPTED
                } else {
                    StatusCode::OK
                },
                task,
            ))
        }
        _ => Err(Problem::new(
            405,
            "method-not-allowed",
            "任务运行端点不支持此请求方法",
        )),
    }
}

async fn start(store: Arc<Store>, req: Request) -> Result<Response, Problem> {
    let media = req
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.parse::<mime::Mime>().ok());
    let (input, archive) = match media.as_ref().map(mime::Mime::essence_str) {
        Some("application/json") => (body(req).await?, None),
        Some("multipart/form-data") => {
            let (input, archive, digest) = upload(store.clone(), req).await?;
            (input, Some((archive, digest)))
        }
        _ => {
            return Err(Problem::new(
                400,
                "invalid-content-type",
                "技能导入需要 JSON 或 multipart/form-data",
            ));
        }
    };
    let cancel = CancellationToken::new();
    let _guard = cancel.clone().drop_guard();
    let (task, duplicate) = blocking(move || store.start(input, archive, cancel)).await?;
    let location = HeaderValue::from_str(&format!("/api/agent/skills/imports/{}", task.id()))
        .map_err(|_| Problem::internal())?;
    let mut response = json_reply(
        if duplicate {
            StatusCode::OK
        } else {
            StatusCode::ACCEPTED
        },
        task,
    );
    response.headers_mut().insert(header::LOCATION, location);
    Ok(response)
}

async fn upload(store: Arc<Store>, mut req: Request) -> Result<(Input, Archive, String), Problem> {
    DefaultBodyLimit::max(ARCHIVE_LIMIT + META_LIMIT * 2).apply(&mut req);
    let mut parts = Multipart::from_request(req, &())
        .await
        .map_err(|_| invalid_upload("技能上传格式无效"))?;
    let mut metadata = parts
        .next_field()
        .await
        .map_err(multipart)?
        .filter(|part| part.name() == Some("metadata") && part.file_name().is_none())
        .ok_or_else(|| invalid_upload("技能上传第一部分必须是 metadata JSON"))?;
    let mut raw = Vec::new();
    while let Some(chunk) = metadata.chunk().await.map_err(multipart)? {
        if chunk.len() > META_LIMIT - raw.len() {
            return Err(invalid_upload("技能导入元数据超过限制"));
        }
        raw.extend_from_slice(&chunk);
    }
    drop(metadata);
    let input = serde_json::from_slice::<Input>(&raw).map_err(|_| invalid_body())?;
    if !input.is_zip() {
        return Err(invalid_upload("multipart 技能导入只接受 ZIP 来源"));
    }
    let mut part = parts
        .next_field()
        .await
        .map_err(multipart)?
        .filter(|part| part.name() == Some("archive"))
        .ok_or_else(|| invalid_upload("技能上传第二部分必须是 archive"))?;
    let archive = blocking(move || store.archive()).await?;
    let mut output =
        tokio::fs::File::from_std(archive.file.try_clone().map_err(|_| upload_failed())?);
    let mut hash = Sha256::new();
    let mut length = 0;
    while let Some(chunk) = part.chunk().await.map_err(multipart)? {
        length += chunk.len();
        if length > ARCHIVE_LIMIT {
            return Err(upload_large());
        }
        hash.update(&chunk);
        output
            .write_all(&chunk)
            .await
            .map_err(|_| upload_failed())?;
    }
    drop(part);
    if parts.next_field().await.map_err(multipart)?.is_some() {
        return Err(invalid_upload("技能上传包含多余部分或未完整结束"));
    }
    output.sync_all().await.map_err(|_| upload_failed())?;
    Ok((input, archive, format!("{:x}", hash.finalize())))
}

fn revision(query: &str, required: bool) -> Result<i64, Problem> {
    let raw = parse_query(query, &["revision"], 50)?.take("revision");
    if raw.is_empty() && !required {
        return Ok(0);
    }
    positive(&raw)
}

fn positive(raw: &str) -> Result<i64, Problem> {
    raw.parse::<i32>()
        .ok()
        .filter(|n| *n > 0 && n.to_string() == raw)
        .map(i64::from)
        .ok_or_else(|| Problem::new(400, "invalid-revision", "修订必须为正整数"))
}

fn decoded(id: &str) -> Result<String, Problem> {
    percent_encoding::percent_decode_str(id)
        .decode_utf8()
        .ok()
        .filter(|id| !id.contains(['/', '\0']))
        .map(std::borrow::Cow::into_owned)
        .ok_or_else(|| Problem::invalid("技能编号无效"))
}

async fn body<T: DeserializeOwned>(req: Request) -> Result<T, Problem> {
    let value: Value = read_json_value(req)
        .await
        .map_err(|(status, message)| Problem::new(status.as_u16(), "invalid-request", message))?;
    serde_json::from_value(value).map_err(|_| invalid_body())
}

async fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> Result<T, skills::Error> + Send + 'static,
) -> Result<T, Problem> {
    tokio::task::spawn_blocking(work)
        .await
        .map_err(|_| Problem::internal())?
        .map_err(|error| Problem::new(error.status, error.code, error.message))
}

fn invalid_body() -> Problem {
    Problem::invalid("任务请求字段无效或含未声明的字段")
}
fn invalid_upload(message: &'static str) -> Problem {
    Problem::new(400, "invalid-upload", message)
}
fn upload_failed() -> Problem {
    Problem::new(400, "zip-upload-failed", "技能 ZIP 上传未完成")
}
fn upload_large() -> Problem {
    Problem::new(413, "skill-size-limit", "技能 ZIP 上传超过容量限额")
}
fn multipart(error: MultipartError) -> Problem {
    if error.status() == StatusCode::PAYLOAD_TOO_LARGE {
        upload_large()
    } else {
        invalid_upload("技能上传格式无效")
    }
}
