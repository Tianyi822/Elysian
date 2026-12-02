use super::{error, json_reply};
use crate::{
    docker::{
        Docker, Error,
        recreate::{Patch, Submission},
    },
    http::session_cookie,
    maintenance::Permit,
};
use axum::{
    body::to_bytes,
    extract::Request,
    http::{HeaderValue, Method, StatusCode, header},
    response::Response,
};
use percent_encoding::percent_decode_str;
use serde::{Deserialize, Serialize, de::DeserializeOwned};

pub(super) enum Endpoint<'a> {
    Configuration(&'a str),
    Preview(&'a str),
    Submit(&'a str),
    Task(&'a str),
}

impl<'a> Endpoint<'a> {
    pub(super) fn match_path(method: &Method, path: &'a str) -> Option<Self> {
        if method == Method::GET
            && let Some(id) = path.strip_prefix("/recreate-tasks/")
            && is_segment(id)
        {
            return Some(Self::Task(id));
        }
        let (id, action) = path.strip_prefix("/containers/")?.split_once('/')?;
        if !is_segment(id) {
            return None;
        }
        match (method, action) {
            (&Method::GET, "recreate") => Some(Self::Configuration(id)),
            (&Method::POST, "recreate") => Some(Self::Submit(id)),
            (&Method::POST, "recreate/preview") => Some(Self::Preview(id)),
            _ => None,
        }
    }

    pub(super) async fn serve(
        self,
        docker: &Docker,
        request: Request,
        permit: Option<Permit>,
    ) -> Response {
        let service = docker.service().expect("Docker readiness is fixed");
        let raw_id = match self {
            Self::Configuration(id) | Self::Preview(id) | Self::Submit(id) | Self::Task(id) => id,
        };
        let id = percent_decode_str(raw_id).decode_utf8_lossy();
        match self {
            Self::Configuration(_) => {
                reply(StatusCode::OK, service.recreate_configuration(&id).await)
            }
            Self::Task(_) => reply(StatusCode::OK, service.observe_recreate(&id).await),
            Self::Preview(_) => {
                let session = session_cookie(request.headers()).unwrap_or_default();
                let patch = match read::<Patch>(request).await {
                    Ok(value) => value,
                    Err(message) => return error(StatusCode::BAD_REQUEST, message),
                };
                reply(
                    StatusCode::OK,
                    service.preview_recreate(&id, patch, &session).await,
                )
            }
            Self::Submit(_) => {
                let session = session_cookie(request.headers()).unwrap_or_default();
                let mut submission = match read::<Submission>(request).await {
                    Ok(value) => value,
                    Err(message) => return error(StatusCode::BAD_REQUEST, message),
                };
                if !submission.id.is_empty() && submission.id != id {
                    return error(StatusCode::BAD_REQUEST, "容器 ID 不一致");
                }
                submission.id = id.into_owned();
                reply(
                    StatusCode::ACCEPTED,
                    docker.submit_recreate(submission, &session, permit).await,
                )
            }
        }
    }
}

fn is_segment(value: &str) -> bool {
    !value.is_empty() && !value.contains('/')
}

async fn read<T: DeserializeOwned + Default>(request: Request) -> Result<T, &'static str> {
    const INVALID: &str = "重建请求格式无效或超出大小限制";
    let bytes = to_bytes(request.into_body(), 128 << 10)
        .await
        .map_err(|_| INVALID)?;
    let mut decoder = serde_json::Deserializer::from_slice(&bytes);
    let value = Option::<T>::deserialize(&mut decoder)
        .map_err(|_| INVALID)?
        .unwrap_or_default();
    decoder.end().map_err(|_| "重建请求必须是单个对象")?;
    Ok(value)
}

fn reply<T: Serialize>(status: StatusCode, result: Result<T, Error>) -> Response {
    match result {
        Ok(result) => {
            let mut reply = json_reply(status, result);
            reply
                .headers_mut()
                .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
            reply
        }
        Err(cause) => error(cause.status(), &cause.to_string()),
    }
}
