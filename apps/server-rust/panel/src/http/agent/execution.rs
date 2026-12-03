use super::{Problem, json_reply, parse_query};
use crate::execution_config::{self as config, Grant, Profile, Record, Store};
use axum::{
    body::to_bytes,
    extract::Request,
    http::{Method, StatusCode, header},
    response::Response,
};
use percent_encoding::percent_decode_str;
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::Value;
use std::sync::Arc;

#[cfg(test)]
mod tests;

pub(super) enum Endpoint<'a> {
    Profile(Target<'a>),
    Grant(Target<'a>),
}

pub(super) enum Target<'a> {
    List,
    Item(&'a str),
    Enabled(&'a str),
}

impl<'a> Endpoint<'a> {
    pub(super) fn parse(path: &'a str) -> Option<Self> {
        let path = path.strip_prefix('/')?;
        let (segment, suffix) = path.split_once('/').unwrap_or((path, ""));
        let target = if suffix.is_empty() && !path.ends_with('/') {
            Target::List
        } else if let Some(id) = suffix.strip_suffix("/enabled") {
            if id.is_empty() || id.contains('/') {
                return None;
            }
            Target::Enabled(id)
        } else {
            if suffix.is_empty() || suffix.contains('/') {
                return None;
            }
            Target::Item(suffix)
        };
        match segment {
            "execution-profiles" => Some(Self::Profile(target)),
            "grants" => Some(Self::Grant(target)),
            _ => None,
        }
    }
}

pub(super) async fn route(
    store: Option<Arc<Store>>,
    req: Request,
    endpoint: Endpoint<'_>,
) -> Result<Response, Problem> {
    match endpoint {
        Endpoint::Profile(target) => manage::<Profile>(store, req, target).await,
        Endpoint::Grant(target) => manage::<Grant>(store, req, target).await,
    }
}

async fn manage<R: Record>(
    store: Option<Arc<Store>>,
    req: Request,
    target: Target<'_>,
) -> Result<Response, Problem> {
    let store = store
        .ok_or_else(|| Problem::new(503, "extensions-unavailable", "所需 Agent 扩展尚未装配"))?;
    let query = req.uri().query().unwrap_or_default();
    match (req.method(), target) {
        (&Method::GET, Target::List) => {
            parse_query(query, &[], 50)?;
            response(StatusCode::OK, move || store.list::<R>()).await
        }
        (&Method::GET, Target::Item(id)) => {
            let id = decoded(id)?;
            let raw = parse_query(query, &["revision"], 50)?.take("revision");
            let revision = if raw.is_empty() {
                0
            } else {
                raw.parse::<i32>()
                    .ok()
                    .filter(|revision| *revision > 0 && revision.to_string() == raw)
                    .map(i64::from)
                    .ok_or_else(|| Problem::new(400, "invalid-revision", "修订必须为正整数"))?
            };
            response(StatusCode::OK, move || store.get::<R>(&id, revision)).await
        }
        (&Method::POST, Target::List) => {
            let (id, expected, input) = configured_input::<R>(req).await?;
            if !id.is_empty() {
                return Err(Problem::new(400, "invalid-id", R::CREATE_ID));
            }
            response(StatusCode::CREATED, move || {
                store.put::<R>("", expected, input)
            })
            .await
        }
        (&Method::PUT, Target::Item(id)) => {
            let id = decoded(id)?;
            let (body_id, expected, input) = configured_input::<R>(req).await?;
            if !body_id.is_empty() && body_id != id {
                return Err(Problem::new(400, "invalid-id", R::UPDATE_ID));
            }
            response(StatusCode::OK, move || store.put::<R>(&id, expected, input)).await
        }
        (&Method::PUT, Target::Enabled(id)) => {
            #[derive(Default, Deserialize)]
            #[serde(default, deny_unknown_fields, rename_all = "camelCase")]
            struct Enabled {
                expected_revision: i64,
                enabled: Option<bool>,
            }
            let id = decoded(id)?;
            let mut fields = body(req).await?;
            if fields.get("expectedRevision").is_some_and(Value::is_null) {
                fields.remove("expectedRevision");
            }
            let input: Enabled = decode(Value::Object(fields))?;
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
            response(StatusCode::OK, move || {
                store.set_enabled::<R>(&id, input.expected_revision, enabled)
            })
            .await
        }
        _ => Err(Problem::new(
            405,
            "method-not-allowed",
            "任务运行端点不支持此请求方法",
        )),
    }
}

async fn configured_input<R: Record>(req: Request) -> Result<(String, i64, R::Input), Problem> {
    let mut value = body(req).await?;
    let id = decode::<Option<_>>(value.remove("id").unwrap_or(Value::Null))?.unwrap_or_default();
    let expected = decode::<Option<_>>(value.remove("expectedRevision").unwrap_or(Value::Null))?
        .unwrap_or_default();
    if value
        .keys()
        .any(|name| !R::INPUT_FIELDS.contains(&name.as_str()))
    {
        return Err(invalid_fields());
    }
    // Go decodes null into the zero value of non-pointer input fields.
    value.retain(|_, value| !value.is_null());
    Ok((id, expected, decode(Value::Object(value))?))
}

fn decoded(id: &str) -> Result<String, Problem> {
    percent_decode_str(id)
        .decode_utf8()
        .ok()
        .filter(|id| !id.contains(['/', '\0']))
        .map(|id| id.into_owned())
        .ok_or_else(|| Problem::invalid("能力编号无效"))
}

async fn body(req: Request) -> Result<serde_json::Map<String, Value>, Problem> {
    if !req
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| value == "application/json" || value.starts_with("application/json;"))
    {
        return Err(Problem::invalid("请求必须使用 application/json"));
    }
    let bytes = to_bytes(req.into_body(), 65536)
        .await
        .map_err(|_| Problem::new(413, "input-too-large", "请求体超过容量限制"))?;
    let parsed = elysian_go_compat::json::parse(&bytes)
        .map_err(|_| Problem::invalid("请求必须为 JSON 对象"))?;
    let Value::Object(fields) = serde_json::from_str(&parsed.encode())
        .map_err(|_| Problem::invalid("请求必须为 JSON 对象"))?
    else {
        return Err(Problem::invalid("请求必须为 JSON 对象"));
    };
    Ok(fields)
}

fn decode<T: DeserializeOwned>(value: Value) -> Result<T, Problem> {
    serde_json::from_value(value).map_err(|_| invalid_fields())
}

fn invalid_fields() -> Problem {
    Problem::invalid("请求字段无效或含未声明的字段")
}

async fn response<T: Serialize + Send + 'static>(
    status: StatusCode,
    call: impl FnOnce() -> config::Result<T> + Send + 'static,
) -> Result<Response, Problem> {
    let data = tokio::task::spawn_blocking(call)
        .await
        .map_err(|_| Problem::internal())?
        .map_err(|error| Problem::new(error.status, error.code, error.message))?;
    Ok(json_reply(status, data))
}
