use super::{Problem as QueryProblem, failure, json_reply, parse_query};
use crate::harness::model::{CatalogClient, Problem, Store};
use axum::{
    body::to_bytes,
    extract::Request,
    http::{Method, StatusCode, header},
    response::Response,
};
use elysian_go_compat::json::{self, Json};
use percent_encoding::percent_decode_str;
use serde::de::DeserializeOwned;
use std::collections::BTreeMap;

#[derive(Clone)]
pub(in crate::http) struct Models {
    pub(super) store: Store,
    catalog: CatalogClient,
}

impl Models {
    pub(in crate::http) fn new(store: Store) -> Self {
        Self {
            store,
            catalog: CatalogClient::default(),
        }
    }
}

pub(super) enum Endpoint<'a> {
    Profiles,
    Services,
    Profile(&'a str),
    Service(&'a str),
    Discover,
}

impl<'a> Endpoint<'a> {
    pub(super) fn parse(path: &'a str) -> Option<Self> {
        match path {
            "/model-profiles" => Some(Self::Profiles),
            "/model-services" => Some(Self::Services),
            "/model-services/discover" => Some(Self::Discover),
            path => {
                let (kind, id) = path.strip_prefix('/')?.split_once('/')?;
                if id.is_empty() || id.contains('/') {
                    return None;
                }
                match kind {
                    "model-profiles" => Some(Self::Profile(id)),
                    "model-services" => Some(Self::Service(id)),
                    _ => None,
                }
            }
        }
    }
}

pub(super) async fn route(
    models: Option<Models>,
    request: Request,
    endpoint: Endpoint<'_>,
) -> Response {
    dispatch(models, request, endpoint)
        .await
        .unwrap_or_else(|error| failure(error.status, error.code, &error.message))
}

async fn dispatch(
    models: Option<Models>,
    request: Request,
    endpoint: Endpoint<'_>,
) -> Result<Response, Problem> {
    let method = request.method().clone();
    let supported = match &endpoint {
        Endpoint::Profiles | Endpoint::Services => matches!(method, Method::GET | Method::POST),
        Endpoint::Profile(_) | Endpoint::Service(_) => method == Method::PUT,
        Endpoint::Discover => method == Method::POST,
    };
    if !supported {
        return Err(problem(
            405,
            "method-not-allowed",
            "任务运行端点不支持此请求方法",
        ));
    }
    let Models { store, catalog } =
        models.ok_or_else(|| problem(503, "models-unavailable", "模型配置服务不可用"))?;
    match (endpoint, method) {
        (Endpoint::Discover, _) => {
            let (_, input) = read_input(request, DISCOVERY_FIELDS, false).await?;
            let models = catalog.discover(store, input).await?;
            Ok(json_reply(StatusCode::OK, models))
        }
        (endpoint @ (Endpoint::Profiles | Endpoint::Services), Method::GET) => {
            parse_query(request.uri().query().unwrap_or_default(), &[], 50).map_err(
                |QueryProblem {
                     status,
                     code,
                     message,
                 }| problem(status, code, message),
            )?;
            let profiles = matches!(endpoint, Endpoint::Profiles);
            read_write(move || {
                if profiles {
                    Ok(json_reply(StatusCode::OK, store.profiles()?))
                } else {
                    Ok(json_reply(StatusCode::OK, store.services()?))
                }
            })
            .await
        }
        (Endpoint::Profiles, _) => {
            let (_, input) = read_input(request, PROFILE_FIELDS, false).await?;
            read_write(move || {
                Ok(json_reply(
                    StatusCode::CREATED,
                    store.create_profile(input)?,
                ))
            })
            .await
        }
        (Endpoint::Services, _) => {
            let (_, input) = read_input(request, SERVICE_FIELDS, false).await?;
            read_write(move || {
                Ok(json_reply(
                    StatusCode::CREATED,
                    store.create_service(input)?,
                ))
            })
            .await
        }
        (Endpoint::Profile(id), _) => {
            let id = decode_id(id);
            let (revision, input) = read_input(request, PROFILE_FIELDS, true).await?;
            read_write(move || {
                Ok(json_reply(
                    StatusCode::OK,
                    store.update_profile(&id, revision, input)?,
                ))
            })
            .await
        }
        (Endpoint::Service(id), _) => {
            let id = decode_id(id);
            let (revision, input) = read_input(request, SERVICE_FIELDS, true).await?;
            read_write(move || {
                Ok(json_reply(
                    StatusCode::OK,
                    store.update_service(&id, revision, input)?,
                ))
            })
            .await
        }
    }
}

fn decode_id(id: &str) -> String {
    percent_decode_str(id).decode_utf8_lossy().into_owned()
}

async fn read_write(
    work: impl FnOnce() -> Result<Response, Problem> + Send + 'static,
) -> Result<Response, Problem> {
    tokio::task::spawn_blocking(work)
        .await
        .map_err(|_| problem(503, "profile-storage", "模型配置读取或持久化失败"))?
}

const PROFILE_FIELDS: &[&str] = &[
    "provider",
    "apiFormat",
    "baseUrl",
    "model",
    "contextTokens",
    "outputTokens",
    "capabilities",
    "active",
    "credential",
];
const SERVICE_FIELDS: &[&str] = &[
    "name",
    "provider",
    "apiFormat",
    "baseUrl",
    "active",
    "credential",
    "models",
];
const DISCOVERY_FIELDS: &[&str] = &[
    "provider",
    "apiFormat",
    "baseUrl",
    "serviceId",
    "expectedRevision",
    "credential",
];
const MODEL_FIELDS: &[&str] = &[
    "id",
    "model",
    "contextTokens",
    "outputTokens",
    "capabilities",
    "enabled",
];
const CAPABILITY_FIELDS: &[&str] = &[
    "text",
    "tools",
    "image",
    "video",
    "pdf",
    "structuredOutput",
    "webSearch",
    "systemMessages",
    "reasoningLevels",
    "defaultReasoningLevel",
    "source",
];

pub(super) async fn read_input<T: DeserializeOwned>(
    request: Request,
    schema: &[&str],
    revision: bool,
) -> Result<(i64, T), Problem> {
    if !request
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| value == "application/json" || value.starts_with("application/json;"))
    {
        return Err(problem(
            400,
            "invalid-request",
            "请求必须使用 application/json",
        ));
    }
    let bytes = to_bytes(request.into_body(), 65536)
        .await
        .map_err(|_| problem(413, "input-too-large", "请求体超过容量限制"))?;
    let Ok(Json::Object(entries)) = json::parse(&bytes) else {
        return Err(problem(400, "invalid-request", "请求必须为 JSON 对象"));
    };
    let mut fields = canonicalize(entries, schema, revision)?;
    let revision = if revision {
        fields.remove("expectedRevision").map_or(Ok(0), |raw| {
            serde_json::from_str(&raw.encode()).map_err(|_| invalid_fields())
        })?
    } else {
        0
    };
    let input = serde_json::from_str(&Json::Object(fields.into_iter().collect()).encode())
        .map_err(|_| invalid_fields())?;
    Ok((revision, input))
}

fn canonicalize(
    entries: Vec<(String, Json)>,
    schema: &[&str],
    revision: bool,
) -> Result<BTreeMap<String, Json>, Problem> {
    let mut fields = BTreeMap::new();
    for (key, value) in entries {
        let name = schema
            .iter()
            .copied()
            .chain(revision.then_some("expectedRevision"))
            .find(|name| name.eq_ignore_ascii_case(&key))
            .ok_or_else(invalid_fields)?;
        if value.is_null() {
            if matches!(
                name,
                "models"
                    | "reasoningLevels"
                    | "credential"
                    | "skills"
                    | "resources"
                    | "prompts"
                    | "attachments"
                    | "answers"
            ) {
                fields.remove(name);
            }
            continue;
        }
        let value = match (name, value) {
            ("capabilities", Json::Object(fields)) => Json::Object(
                canonicalize(fields, CAPABILITY_FIELDS, false)?
                    .into_iter()
                    .collect(),
            ),
            ("models", Json::Array(rows)) => objects(rows, MODEL_FIELDS)?,
            ("skills", Json::Array(rows)) => objects(rows, &["id", "revision", "digest"])?,
            ("resources", Json::Array(rows)) => objects(rows, &["serverId", "uri"])?,
            ("prompts", Json::Array(rows)) => objects(rows, &["serverId", "name", "arguments"])?,
            ("attachments", Json::Array(rows)) => objects(rows, &["id"])?,
            ("answers", Json::Object(answers)) => Json::Object(
                answers
                    .into_iter()
                    .map(|(id, answer)| {
                        let fields = match answer {
                            Json::Object(fields) => {
                                canonicalize(fields, &["optionId", "text"], false)?
                            }
                            Json::Null => BTreeMap::new(),
                            _ => return Err(invalid_fields()),
                        };
                        Ok((id, Json::Object(fields.into_iter().collect())))
                    })
                    .collect::<Result<_, _>>()?,
            ),
            ("reasoningLevels", Json::Array(values)) => Json::Array(
                values
                    .into_iter()
                    .map(|value| {
                        if value.is_null() {
                            Json::String(String::new())
                        } else {
                            value
                        }
                    })
                    .collect(),
            ),
            (_, value) => value,
        };
        fields.insert(name.into(), value);
    }
    Ok(fields)
}

fn objects(rows: Vec<Json>, schema: &[&str]) -> Result<Json, Problem> {
    rows.into_iter()
        .map(|row| match row {
            Json::Object(fields) => Ok(Json::Object(
                canonicalize(fields, schema, false)?.into_iter().collect(),
            )),
            Json::Null => Ok(Json::Object(Vec::new())),
            _ => Err(invalid_fields()),
        })
        .collect::<Result<_, _>>()
        .map(Json::Array)
}

fn invalid_fields() -> Problem {
    problem(400, "invalid-request", "请求字段无效或含未声明的字段")
}

fn problem(status: u16, code: &'static str, message: &'static str) -> Problem {
    Problem::new(status, code, message)
}
