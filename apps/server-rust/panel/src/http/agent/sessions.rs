use super::{Agent, failure, json_reply, models::read_input, page, parse_query, run_location};
use crate::harness::{
    chat::Admission,
    chat_sessions as chat,
    model::Problem,
    state::chat::{Input, Target},
};
use axum::{
    extract::Request,
    http::{HeaderValue, Method, StatusCode, header},
    response::{IntoResponse, Response},
};
use percent_encoding::percent_decode_str;
use serde::Deserialize;
use tokio_util::sync::CancellationToken;

const CHAT_FIELDS: &[&str] = &[
    "continueFromRunId",
    "authorizationMode",
    "extensionMode",
    "permissionMode",
    "replaceMessageId",
    "reasoningLevel",
    "skills",
    "resources",
    "prompts",
    "attachments",
    "requestId",
    "content",
];

pub(super) enum Endpoint<'a> {
    Collection,
    Session(&'a str),
    Title(&'a str),
    Model(&'a str),
    Messages(&'a str),
    Environment(&'a str),
    Tasks(&'a str),
    Task(&'a str),
    TaskRuns(&'a str),
    Memory(&'a str),
}

impl<'a> Endpoint<'a> {
    pub(super) fn parse(path: &'a str) -> Option<Self> {
        if path == "/sessions" {
            return Some(Self::Collection);
        }
        if let Some(path) = path.strip_prefix("/tasks/") {
            let (id, suffix) = path.split_once('/').unwrap_or((path, ""));
            return match (id, suffix) {
                ("", _) => None,
                (_, "") => Some(Self::Task(id)),
                (_, "runs") => Some(Self::TaskRuns(id)),
                (_, "memory") => Some(Self::Memory(id)),
                _ => None,
            };
        }
        let path = path.strip_prefix("/sessions/")?;
        let (id, suffix) = path.split_once('/').unwrap_or((path, ""));
        if id.is_empty() {
            return None;
        }
        match suffix {
            "" => Some(Self::Session(id)),
            "title" => Some(Self::Title(id)),
            "model" => Some(Self::Model(id)),
            "messages" => Some(Self::Messages(id)),
            "environment" => Some(Self::Environment(id)),
            "tasks" => Some(Self::Tasks(id)),
            _ => None,
        }
    }
}

pub(super) async fn route(agent: Agent, req: Request, endpoint: Endpoint<'_>) -> Response {
    let Some(batch) = agent.batch else {
        return failure(503, "unavailable", "Agent 会话服务不可用");
    };
    let id = |raw| percent_decode_str(raw).decode_utf8_lossy().into_owned();
    let method = req.method().clone();
    match (endpoint, method) {
        (Endpoint::Collection, Method::GET) => {
            let mut query = match parse_query(
                req.uri().query().unwrap_or_default(),
                &["cursor", "limit", "sort"],
                50,
            ) {
                Ok(query) => query,
                Err(error) => return error.response(),
            };
            let sort = query.take("sort");
            let cursor = query.take("cursor");
            blocking(move |_| {
                Ok(page(chat::list(
                    batch.store(),
                    &sort,
                    &cursor,
                    query.limit,
                )?))
            })
            .await
        }
        (endpoint @ Endpoint::Collection, Method::POST)
        | (endpoint @ Endpoint::Model(_), Method::PUT) => {
            let fields: &[&str] = if req.method() == Method::POST {
                &["title", "modelProfileId", "modelRevision"]
            } else {
                &["modelProfileId", "modelRevision"]
            };
            let input = match read_input(req, fields, false).await {
                Ok((_, input)) => input,
                Err(error) => return failure(error.status, error.code, &error.message),
            };
            let Some(models) = agent.models else {
                return failure(503, "models-unavailable", "模型配置服务不可用");
            };
            if let Endpoint::Model(raw) = endpoint {
                let id = id(raw);
                blocking(move |cancel| {
                    Ok(json_reply(
                        StatusCode::OK,
                        chat::switch_model(batch.store(), &models.store, &id, input, cancel)?,
                    ))
                })
                .await
            } else {
                blocking(move |cancel| {
                    let session = chat::create(batch.store(), &models.store, input, cancel)?;
                    let location =
                        HeaderValue::from_str(&format!("/api/agent/sessions/{}", session.id))
                            .expect("generated session id uses hexadecimal");
                    let mut response = json_reply(StatusCode::CREATED, session);
                    response.headers_mut().insert(header::LOCATION, location);
                    Ok(response)
                })
                .await
            }
        }
        (Endpoint::Session(raw), Method::GET) => {
            let id = id(raw);
            blocking(move |_| Ok(json_reply(StatusCode::OK, chat::get(batch.store(), &id)?))).await
        }
        (Endpoint::Session(raw), Method::DELETE) => {
            let id = id(raw);
            match tokio::task::spawn_blocking(move || batch.delete_session(&id)).await {
                Ok(Ok(())) => StatusCode::NO_CONTENT.into_response(),
                Ok(Err(error)) => super::Problem::update(error).response(),
                Err(_) => super::Problem::internal().response(),
            }
        }
        (Endpoint::Environment(raw), method @ (Method::GET | Method::PUT)) => {
            let id = id(raw);
            let Some(resolve) = agent.chat_environment else {
                return failure(503, "unavailable", "Agent 会话环境服务不可用");
            };
            let input = if method == Method::PUT {
                match read_input(req, &["expectedRevision", "environment"], false).await {
                    Ok((_, input)) => Some(input),
                    Err(error) => return failure(error.status, error.code, &error.message),
                }
            } else {
                None
            };
            blocking(move |cancel| {
                Ok(json_reply(
                    StatusCode::OK,
                    crate::harness::chat::environment(batch.store(), &resolve, &id, input, cancel)
                        .map_err(chat::Error::from)?,
                ))
            })
            .await
        }
        (Endpoint::Messages(raw), Method::GET) => {
            let id = id(raw);
            let mut query = match parse_query(
                req.uri().query().unwrap_or_default(),
                &["after", "limit"],
                100,
            ) {
                Ok(query) => query,
                Err(error) => return error.response(),
            };
            let after = query.take("after");
            blocking(move |_| {
                Ok(page(chat::messages(
                    batch.store(),
                    &id,
                    &after,
                    query.limit,
                )?))
            })
            .await
        }
        (Endpoint::Tasks(raw), Method::GET) => {
            let id = id(raw);
            let mut query = match parse_query(
                req.uri().query().unwrap_or_default(),
                &["cursor", "limit"],
                50,
            ) {
                Ok(query) => query,
                Err(error) => return error.response(),
            };
            let cursor = query.take("cursor");
            blocking(move |_| Ok(page(chat::tasks(batch.store(), &id, &cursor, query.limit)?)))
                .await
        }
        (endpoint @ (Endpoint::Tasks(raw) | Endpoint::TaskRuns(raw)), Method::POST) => {
            let id = id(raw);
            let create = matches!(endpoint, Endpoint::Tasks(_));
            let input: Input = match read_input(req, CHAT_FIELDS, false).await {
                Ok((_, input)) => input,
                Err(error) => return failure(error.status, error.code, &error.message),
            };
            let Some(models) = agent.models else {
                return failure(503, "models-unavailable", "模型配置服务不可用");
            };
            blocking(move |cancel| {
                let target = if create {
                    Target::Session(&id)
                } else {
                    Target::Task(&id)
                };
                let (accepted, duplicate) = Admission {
                    store: batch.store(),
                    profiles: &models.store,
                    limits: batch.limits(),
                }
                .submit(
                    target,
                    input,
                    cancel,
                    |session, profile, input, environment| {
                        let resolve = agent.chat_snapshot.as_ref().ok_or_else(|| {
                            Problem::new(503, "tools-unavailable", "聊天能力目录尚未就绪")
                        })?;
                        batch.chat_ready()?;
                        resolve(session, profile, input, environment)
                    },
                )?;
                if !duplicate {
                    batch.wake();
                }
                Ok(run_submission(accepted.run, duplicate))
            })
            .await
        }
        (Endpoint::Task(raw), Method::GET) => {
            let id = id(raw);
            blocking(move |_| Ok(json_reply(StatusCode::OK, chat::task(batch.store(), &id)?))).await
        }
        (Endpoint::Memory(raw), Method::GET) => {
            let id = id(raw);
            let mut query =
                match parse_query(req.uri().query().unwrap_or_default(), &["revision"], 50) {
                    Ok(query) => query,
                    Err(error) => return error.response(),
                };
            let revision = query.take("revision");
            blocking(move |_| {
                Ok(json_reply(
                    StatusCode::OK,
                    chat::memory(batch.store(), &id, &revision)?,
                ))
            })
            .await
        }
        (Endpoint::Title(raw), Method::PUT) => {
            let id = id(raw);
            let input: chat::Input = match read_input(req, &["title"], false).await {
                Ok((_, input)) => input,
                Err(error) => return failure(error.status, error.code, &error.message),
            };
            blocking(move |cancel| {
                Ok(json_reply(
                    StatusCode::OK,
                    chat::rename(batch.store(), &id, &input.title, cancel)?,
                ))
            })
            .await
        }
        _ => failure(405, "method-not-allowed", "任务运行端点不支持此请求方法"),
    }
}

fn run_submission(run: Box<serde_json::value::RawValue>, duplicate: bool) -> Response {
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct AcceptedRun<'a> {
        id: &'a str,
        run_number: i64,
    }
    let Ok(fields) = serde_json::from_str::<AcceptedRun<'_>>(run.get()) else {
        return failure(500, "internal", "读取已受理的运行标识失败");
    };
    let location = match run_location(fields.id) {
        Ok(location) => location,
        Err(error) => return error.response(),
    };
    let run_number = HeaderValue::from(fields.run_number);
    let status = if duplicate {
        StatusCode::OK
    } else {
        StatusCode::ACCEPTED
    };
    let mut response = json_reply(status, run);
    response.headers_mut().insert(header::LOCATION, location);
    response
        .headers_mut()
        .insert("x-agent-run-number", run_number);
    response
}

async fn blocking(
    work: impl FnOnce(&CancellationToken) -> Result<Response, chat::Error> + Send + 'static,
) -> Response {
    let cancel = CancellationToken::new();
    let _guard = cancel.clone().drop_guard();
    match tokio::task::spawn_blocking(move || work(&cancel)).await {
        Ok(Ok(response)) => response,
        Ok(Err(error)) => failure(error.status, error.code, &error.message),
        Err(_) => failure(500, "internal", "任务运行服务发生错误"),
    }
}
