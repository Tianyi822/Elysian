use super::{Agent, Problem, json_reply, parse_query, read, read_json_value};
use crate::{
    harness::mcp_probe,
    mcp::{self, Input, update_input},
};
use axum::{
    extract::Request,
    http::{Method, StatusCode},
    response::Response,
};
use serde::{Deserialize, de::DeserializeOwned};
use serde_json::Value;

#[cfg(test)]
mod tests;

pub(super) enum Endpoint<'a> {
    Servers,
    Server(&'a str),
    Catalog(&'a str),
    Probe(&'a str),
    RequestProbe(&'a str),
    ProbeRequest(&'a str),
    DecideProbeRequest(&'a str),
    CancelProbeRequest(&'a str),
    Leases,
    ReconcileLease(&'a str),
}

impl<'a> Endpoint<'a> {
    pub(super) fn parse(path: &'a str) -> Option<Self> {
        if path == "/mcp-servers" {
            return Some(Self::Servers);
        }
        if matches!(path, "/resource-locks" | "/resource-leases") {
            return Some(Self::Leases);
        }
        if let Some(tail) = path.strip_prefix("/mcp-probe-requests/") {
            let (id, action) = tail.split_once('/').unwrap_or((tail, ""));
            if id.is_empty() {
                return None;
            }
            return match action {
                "" => Some(Self::ProbeRequest(id)),
                "decision" => Some(Self::DecideProbeRequest(id)),
                "cancel" => Some(Self::CancelProbeRequest(id)),
                _ => None,
            };
        }
        if let Some(id) = path
            .strip_prefix("/resource-leases/")
            .or_else(|| path.strip_prefix("/resource-locks/"))
            .and_then(|tail| tail.strip_suffix("/reconcile"))
            .filter(|id| !id.is_empty() && !id.contains('/'))
        {
            return Some(Self::ReconcileLease(id));
        }
        let (id, tail) = path
            .strip_prefix("/mcp-servers/")?
            .split_once('/')
            .unwrap_or_else(|| (path.trim_start_matches("/mcp-servers/"), ""));
        if id.is_empty() {
            return None;
        }
        match tail {
            "" => Some(Self::Server(id)),
            "catalog" => Some(Self::Catalog(id)),
            "probe" => Some(Self::Probe(id)),
            "probe-request" => Some(Self::RequestProbe(id)),
            _ => None,
        }
    }
}

pub(super) async fn route(
    agent: Agent,
    req: Request,
    endpoint: Endpoint<'_>,
) -> Result<Response, Problem> {
    if matches!(endpoint, Endpoint::Leases | Endpoint::ReconcileLease(_)) {
        return leases(agent, req, endpoint).await;
    }
    let store = agent.mcp;
    let query = req.uri().query().unwrap_or_default();
    match (req.method(), endpoint) {
        (&Method::GET, Endpoint::Servers) => {
            parse_query(query, &[], 50)?;
            let store = store.ok_or_else(unavailable)?;
            Ok(json_reply(
                StatusCode::OK,
                blocking(move || store.list()).await?,
            ))
        }
        (&Method::GET, Endpoint::Server(id)) => {
            let store = store.ok_or_else(unavailable)?;
            let id = decoded(id)?;
            let mut query = parse_query(query, &["revision"], 50)?;
            let revision = positive(&query.take("revision"))?;
            let server = blocking(move || store.get(&id, revision)).await?;
            Ok(json_reply(StatusCode::OK, server))
        }
        (&Method::POST, Endpoint::Servers) => {
            let store = store.ok_or_else(unavailable)?;
            let input: Input = body(req).await?;
            let server = blocking(move || store.create(input)).await?;
            Ok(json_reply(StatusCode::CREATED, server))
        }
        (&Method::PUT, Endpoint::Server(id)) => {
            let store = store.ok_or_else(unavailable)?;
            let id = decoded(id)?;
            let (expected, input) =
                update_input(body::<Value>(req).await?).ok_or_else(invalid_body)?;
            let server = blocking(move || store.update(&id, expected, input)).await?;
            Ok(json_reply(StatusCode::OK, server))
        }
        (&Method::GET, Endpoint::Catalog(id)) => {
            let store = store.ok_or_else(unavailable)?;
            let id = decoded(id)?;
            let mut query = parse_query(query, &["revision", "digest"], 50)?;
            let revision = positive(&query.take("revision"))?;
            let digest = query.take("digest");
            let catalog = blocking({
                let id = id.clone();
                move || store.catalog(&id, revision, &digest)
            })
            .await?;
            Ok(json_reply(StatusCode::OK, catalog.public(&id)))
        }
        (&Method::POST, Endpoint::Probe(id)) => {
            let store = store.ok_or_else(unavailable)?;
            #[derive(Deserialize)]
            #[serde(deny_unknown_fields)]
            struct Probe {
                #[serde(default)]
                revision: i32,
            }
            let id = decoded(id)?;
            let input: Probe = body(req).await?;
            if input.revision < 1 {
                return Err(Problem::new(
                    400,
                    "invalid-revision",
                    "探测必须固定服务修订",
                ));
            }
            let service = agent.batch.ok_or_else(unavailable)?;
            let catalog = mcp_probe::probe(service, store, id.clone(), input.revision)
                .await
                .map_err(Problem::update)?;
            Ok(json_reply(StatusCode::OK, catalog.public(&id)))
        }
        (&Method::GET, Endpoint::ProbeRequest(id)) => {
            let service = agent.batch.ok_or_else(unavailable)?;
            let id = decoded(id)?;
            let document =
                tokio::task::spawn_blocking(move || service.store().mcp_probe_request(&id))
                    .await
                    .map_err(|_| Problem::internal())?
                    .map_err(|error| {
                        Problem::update(crate::harness::sessionstore::UpdateError::NotCommitted(
                            error,
                        ))
                    })?;
            Ok(json_reply(StatusCode::OK, document))
        }
        (&Method::POST, Endpoint::RequestProbe(id)) => {
            #[derive(Deserialize)]
            #[serde(rename_all = "camelCase", deny_unknown_fields)]
            struct RequestProbe {
                #[serde(default)]
                revision: i32,
                #[serde(default)]
                request_id: String,
            }
            let id = decoded(id)?;
            let input: RequestProbe = body(req).await?;
            if input.revision < 1 {
                return Err(Problem::new(
                    400,
                    "invalid-revision",
                    "探测必须固定服务修订",
                ));
            }
            let store = store.ok_or_else(unavailable)?;
            let service = agent.batch.ok_or_else(unavailable)?;
            let engine = agent.mcp_engine.ok_or_else(probe_unavailable)?;
            let document = mcp_probe::request(
                service,
                store,
                engine,
                agent.execution,
                id,
                input.revision,
                input.request_id,
            )
            .await
            .map_err(Problem::update)?;
            Ok(json_reply(StatusCode::OK, document))
        }
        (&Method::POST, Endpoint::DecideProbeRequest(id)) => {
            let id = decoded(id)?;
            let input: mcp_probe::Decision = body(req).await?;
            let store = store.ok_or_else(unavailable)?;
            let service = agent.batch.ok_or_else(unavailable)?;
            let engine = agent.mcp_engine.ok_or_else(probe_unavailable)?;
            let (document, active) =
                mcp_probe::decide(service, store, engine, agent.execution, id, input)
                    .await
                    .map_err(Problem::update)?;
            let status = if active {
                StatusCode::ACCEPTED
            } else {
                StatusCode::OK
            };
            Ok(json_reply(status, document))
        }
        (&Method::POST, Endpoint::CancelProbeRequest(id)) => {
            #[derive(Deserialize)]
            #[serde(rename_all = "camelCase", deny_unknown_fields)]
            struct Cancel {
                #[serde(default)]
                request_id: String,
            }
            let service = agent.batch.ok_or_else(unavailable)?;
            let id = decoded(id)?;
            let input: Cancel = body(req).await?;
            let document = mcp_probe::cancel_request(service, id, input.request_id)
                .await
                .map_err(Problem::update)?;
            Ok(json_reply(StatusCode::OK, document))
        }
        _ => Err(Problem::new(
            405,
            "method-not-allowed",
            "任务运行端点不支持此请求方法",
        )),
    }
}

async fn leases(agent: Agent, req: Request, endpoint: Endpoint<'_>) -> Result<Response, Problem> {
    let service = agent.batch.ok_or_else(unavailable)?;
    match (req.method(), endpoint) {
        (&Method::GET, Endpoint::Leases) => {
            parse_query(req.uri().query().unwrap_or_default(), &[], 50)?;
            let documents = read(move || service.store().resource_leases()).await?;
            Ok(json_reply(StatusCode::OK, documents))
        }
        (&Method::POST, Endpoint::ReconcileLease(id)) => {
            #[derive(Deserialize)]
            #[serde(deny_unknown_fields)]
            struct Decision {
                #[serde(default)]
                evidence: String,
                #[serde(default)]
                decision: String,
            }
            let id = decoded(id)?;
            let input: Decision = body(req).await?;
            let document = mcp_probe::reconcile(service, id, input.evidence, input.decision)
                .await
                .map_err(Problem::update)?;
            Ok(json_reply(StatusCode::OK, document))
        }
        _ => Err(Problem::new(
            405,
            "method-not-allowed",
            "任务运行端点不支持此请求方法",
        )),
    }
}

fn decoded(id: &str) -> Result<String, Problem> {
    percent_encoding::percent_decode_str(id)
        .decode_utf8()
        .ok()
        .filter(|value| !value.contains('/') && !value.contains('\0'))
        .map(std::borrow::Cow::into_owned)
        .ok_or_else(|| Problem::invalid("MCP 服务编号无效"))
}

fn positive(raw: &str) -> Result<i32, Problem> {
    raw.parse::<i32>()
        .ok()
        .filter(|revision| *revision > 0 && revision.to_string() == raw)
        .ok_or_else(|| Problem::new(400, "invalid-revision", "修订必须为正整数"))
}

async fn body<T: DeserializeOwned>(req: Request) -> Result<T, Problem> {
    let value = read_json_value(req)
        .await
        .map_err(|(status, message)| Problem::new(status.as_u16(), "invalid-request", message))?;
    serde_json::from_value(value).map_err(|_| invalid_body())
}

async fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> Result<T, mcp::Error> + Send + 'static,
) -> Result<T, Problem> {
    tokio::task::spawn_blocking(work)
        .await
        .map_err(|_| Problem::internal())?
        .map_err(problem)
}

fn invalid_body() -> Problem {
    Problem::invalid("任务请求字段无效或含未声明的字段")
}

fn unavailable() -> Problem {
    Problem::new(503, "extensions-unavailable", "所需 Agent 扩展尚未装配")
}

fn probe_unavailable() -> Problem {
    Problem::new(
        400,
        "probe-runtime-unavailable",
        "容器探测或受管执行器不可用",
    )
}

fn problem(cause: mcp::Error) -> Problem {
    Problem::new(cause.status, cause.code, cause.message)
}
