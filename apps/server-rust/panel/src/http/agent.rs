use super::{Ingress, json_reply, no_store, read_json_value, same_origin};
use crate::harness::{
    batch::pool::BatchService,
    sessionstore::{FactPage, RunQuery, UpdateError},
    state::{
        batch::{BatchInput, BatchLimits, BatchRejection, BatchStep},
        chat_input::AnswerInput,
        number_cursor, stamp,
    },
};
use axum::{
    extract::Request,
    http::{Method, StatusCode, header},
    response::{IntoResponse, Response},
};
use percent_encoding::percent_decode_str;
use serde::Deserialize;
use serde_json::{Value, json, value::RawValue};
use std::{collections::BTreeMap, io};

mod approvals;
mod attachments;
mod execution;
mod mcp;
mod models;
mod recovery;
mod resource_rules;
mod revocations;
mod sessions;
mod skills;
mod stream;
mod workspace;

const DEMO: &str = "本地演示模式不启用 Agent 任务运行";
const NOT_FOUND: &str = "未知的任务运行端点";

#[derive(Clone, Default)]
pub(super) struct Agent {
    pub(super) batch: Option<BatchService>,
    pub(super) docker: Option<crate::docker::Docker>,
    pub(super) models: Option<models::Models>,
    pub(super) chat_snapshot: Option<crate::harness::chat::SnapshotResolver>,
    pub(super) chat_environment: Option<crate::harness::chat::EnvironmentResolver>,
    pub(super) tool_catalog: Option<crate::harness::chat::ToolCatalogResolver>,
    pub(super) drafts: crate::harness::model_runtime::Drafts,
    pub(super) recovery: Option<std::sync::Arc<dyn crate::harness::reconciliation::DomainTasks>>,
    pub(super) mcp: Option<std::sync::Arc<crate::mcp::Store>>,
    pub(super) mcp_engine: Option<elysian_execution::engine::Engine>,
    pub(super) skills: Option<std::sync::Arc<crate::skills::Store>>,
    pub(super) execution: Option<std::sync::Arc<crate::execution_config::Store>>,
}

pub(super) use models::Models;

pub(super) fn is_output(path: &str) -> bool {
    path.strip_prefix("/api/agent/runs/")
        .and_then(|path| path.strip_suffix("/output"))
        .and_then(|id| percent_decode_str(id).decode_utf8().ok())
        .is_some_and(|id| !id.is_empty() && !id.contains('/'))
}
pub(super) async fn route(
    agent: Agent,
    req: Request,
    path: &str,
    ingress: Ingress,
    stream_session: Option<(crate::auth::Auth, String)>,
) -> Response {
    if !matches!(*req.method(), Method::GET | Method::HEAD) && !same_origin(req.headers(), ingress)
    {
        return failure(403, "forbidden-origin", "请求来源不允许");
    }
    no_store(
        dispatch(agent, req, path, stream_session)
            .await
            .unwrap_or_else(Problem::response),
    )
}

async fn dispatch(
    agent: Agent,
    req: Request,
    path: &str,
    stream_session: Option<(crate::auth::Auth, String)>,
) -> Result<Response, Problem> {
    let method = req.method().clone();
    if let Some(endpoint) = revocations::Endpoint::parse(path) {
        return revocations::route(agent.batch, req, endpoint).await;
    }
    if let Some(endpoint) = models::Endpoint::parse(path) {
        return Ok(models::route(agent.models, req, endpoint).await);
    }
    if let Some(task) = path
        .strip_prefix("/tasks/")
        .and_then(|path| path.strip_suffix("/workspace"))
        .filter(|id| !id.is_empty() && !id.contains('/'))
    {
        return workspace::route(agent.batch, req, task).await;
    }
    if let Some((session, suffix)) = path
        .strip_prefix("/sessions/")
        .and_then(|path| path.split_once('/'))
        && !session.is_empty()
        && (method == Method::GET && suffix == "authorizations"
            || method == Method::DELETE
                && suffix
                    .strip_prefix("authorizations/")
                    .is_some_and(|id| !id.is_empty() && !id.contains('/')))
    {
        return Ok((
            StatusCode::NOT_FOUND,
            [(header::X_CONTENT_TYPE_OPTIONS, "nosniff")],
            "404 page not found\n",
        )
            .into_response());
    }
    if let Some(endpoint) = sessions::Endpoint::parse(path) {
        return Ok(sessions::route(agent, req, endpoint).await);
    }
    if let Some(endpoint) = approvals::Endpoint::parse(path) {
        return approvals::route(agent.batch, agent.docker, req, endpoint).await;
    }
    if let Some(endpoint) = mcp::Endpoint::parse(path) {
        return mcp::route(agent, req, endpoint).await;
    }
    if let Some(endpoint) = skills::Endpoint::parse(path) {
        return skills::route(agent.skills, req, endpoint).await;
    }
    if let Some(endpoint) = execution::Endpoint::parse(path) {
        return execution::route(agent.execution, req, endpoint).await;
    }
    if let Some(id) = resource_rules::endpoint(path) {
        return resource_rules::route(agent.batch, req, id).await;
    }
    if path == "/attachments" {
        return attachments::upload(agent.batch, req).await;
    }
    if let Some(id) = path.strip_prefix("/attachments/")
        && !id.is_empty()
        && !id.contains('/')
    {
        return attachments::route(agent.batch, method, id).await;
    }
    if path == "/runtime" {
        if method == Method::GET {
            return Ok(json_reply(StatusCode::OK, info(&agent).await));
        }
        return Err(Problem::new(
            405,
            "method-not-allowed",
            "任务运行端点不支持此请求方法",
        ));
    }
    if path == "/tools" {
        if method != Method::GET {
            return Err(Problem::new(
                405,
                "method-not-allowed",
                "任务运行端点不支持此请求方法",
            ));
        }
        return tool_catalog(agent, req.uri().query().unwrap_or_default()).await;
    }
    if path == "/execution-runtimes" {
        if method != Method::GET {
            return Err(Problem::new(
                405,
                "method-not-allowed",
                "任务运行端点不支持此请求方法",
            ));
        }
        let service = agent
            .batch
            .ok_or_else(|| Problem::new(503, "execution-unavailable", "容器执行服务未就绪"))?;
        if service.shutdown().is_cancelled() {
            return Err(Problem::new(503, "runtime-stopped", "任务运行内核已停止"));
        }
        let runtimes = agent
            .mcp_engine
            .map_or_else(Vec::new, |engine| engine.runtimes());
        return Ok(json_reply(StatusCode::OK, runtimes));
    }
    if path == "/execution-barriers" {
        if method != Method::GET {
            return Err(Problem::new(
                405,
                "method-not-allowed",
                "任务运行端点不支持此请求方法",
            ));
        }
        let Some(service) = agent.batch else {
            return Err(Problem::new(503, "unavailable", DEMO));
        };
        let workflow_id = form_urlencoded::parse(req.uri().query().unwrap_or_default().as_bytes())
            .find_map(|(key, value)| (key == "workflowId").then(|| value.into_owned()))
            .unwrap_or_default();
        let result = read(move || service.store().execution_barriers(&workflow_id)).await?;
        return Ok(json_reply(StatusCode::OK, result));
    }
    if let Some(id) = path
        .strip_prefix("/execution-barriers/")
        .and_then(|suffix| suffix.strip_suffix("/reconcile"))
        .filter(|id| !id.is_empty() && !id.contains('/'))
    {
        if method != Method::POST {
            return Err(Problem::new(
                405,
                "method-not-allowed",
                "任务运行端点不支持此请求方法",
            ));
        }
        return recovery::reconcile(agent, req, id).await;
    }
    if let Some((run, question)) = path
        .strip_prefix("/runs/")
        .and_then(|path| path.split_once("/user-inputs/"))
        .and_then(|(run, tail)| tail.strip_suffix("/answer").map(|question| (run, question)))
        .filter(|(run, question)| {
            [run, question]
                .iter()
                .all(|id| !id.is_empty() && !id.contains('/'))
        })
    {
        if method != Method::POST {
            return Err(Problem::new(
                405,
                "method-not-allowed",
                "任务运行端点不支持此请求方法",
            ));
        }
        let service = agent
            .batch
            .ok_or_else(|| Problem::new(503, "unavailable", DEMO))?;
        return Ok(answer_input(service, req, run, question).await);
    }
    let route = match path {
        "/runs" => Some((None, "")),
        path => path.strip_prefix("/runs/").and_then(|path| {
            let (id, endpoint) = path.split_once('/').unwrap_or((path, ""));
            (!id.is_empty()
                && matches!(
                    endpoint,
                    "" | "calls"
                        | "events"
                        | "cancel"
                        | "verify"
                        | "model-requests"
                        | "timeline"
                        | "output"
                        | "operations"
                        | "context-items"
                ))
            .then_some((Some(id), endpoint))
        }),
    }
    .ok_or_else(|| Problem::new(404, "not-found", NOT_FOUND))?;
    let (id, endpoint) = route;
    let supported = match (id, endpoint) {
        (None, _) => matches!(method, Method::GET | Method::POST),
        (Some(_), "cancel" | "verify") => method == Method::POST,
        _ => method == Method::GET,
    };
    if !supported {
        return Err(Problem::new(
            405,
            "method-not-allowed",
            "任务运行端点不支持此请求方法",
        ));
    }
    let Some(service) = agent.batch else {
        return Err(Problem::new(503, "unavailable", DEMO));
    };
    if id.is_none() && method == Method::POST {
        return submit(service, req).await;
    }
    let query = req.uri().query().unwrap_or_default();
    let Some(id) = id else {
        let mut query = parse_query(
            query,
            &[
                "status",
                "requestId",
                "sessionId",
                "taskId",
                "workflowId",
                "cursor",
                "limit",
            ],
            50,
        )?;
        let status = query.take("status");
        if !status.is_empty()
            && !matches!(
                status.as_str(),
                "queued"
                    | "running"
                    | "succeeded"
                    | "failed"
                    | "cancelled"
                    | "interrupted"
                    | "waiting-input"
                    | "waiting-approval"
                    | "waiting-resource"
                    | "waiting-task"
                    | "waiting-recovery"
                    | "waiting-model"
                    | "waiting-storage"
                    | "recovery-required"
            )
        {
            return Err(Problem::invalid("运行状态无效"));
        }
        let query = RunQuery {
            status,
            request_id: query.take("requestId"),
            session_id: query.take("sessionId"),
            task_id: query.take("taskId"),
            workflow_id: query.take("workflowId"),
            cursor: cursor(query.take("cursor"))?,
            limit: query.limit,
        };
        let result = read(move || service.store().list_runs(&query)).await?;
        return Ok(page(result));
    };
    let id = percent_decode_str(id)
        .decode_utf8()
        .map_err(|_| Problem::new(404, "not-found", "运行记录不存在"))?
        .into_owned();
    match endpoint {
        "operations" => {
            let result = read(move || service.store().run_operations(&id)).await?;
            Ok(json_reply(StatusCode::OK, result))
        }
        "context-items" => {
            let result = read(move || service.store().run_context_items(&id)).await?;
            Ok(json_reply(StatusCode::OK, result))
        }
        "timeline" => {
            let output = stream::snapshot(service, agent.drafts, id).await?;
            Ok(json_reply(StatusCode::OK, output.timeline))
        }
        "output" => {
            let session = stream_session
                .ok_or_else(|| Problem::new(401, "unauthorized", "登录状态已失效"))?;
            stream::output(service, agent.drafts, id, session).await
        }
        "calls" => {
            let mut query = parse_query(query, &["cursor", "limit"], 50)?;
            let cursor = cursor(query.take("cursor"))?;
            let result = read(move || service.store().run_calls(&id, &cursor, query.limit)).await?;
            Ok(page(result))
        }
        "model-requests" => {
            let mut query = parse_query(query, &["cursor", "limit"], 50)?;
            let cursor = cursor(query.take("cursor"))?;
            let result =
                read(move || service.store().model_requests(&id, &cursor, query.limit)).await?;
            Ok(page(result))
        }
        "events" => {
            let mut query = parse_query(query, &["after", "limit"], 100)?;
            let after = query.take("after");
            if !after.is_empty()
                && (!after.bytes().all(|byte| byte.is_ascii_digit())
                    || after.parse::<i64>().is_err())
            {
                return Err(Problem::invalid("事件序号必须为非负十进制字符串"));
            }
            let after = cursor(after)?;
            let result = read(move || service.store().run_events(&id, &after, query.limit)).await?;
            Ok(page(result))
        }
        "cancel" => {
            let result = crate::harness::reconciliation::cancel(service, agent.recovery, id)
                .await
                .map_err(Problem::update)?;
            let status = serde_json::from_str::<RunStatus>(result.get())
                .map_err(|_| Problem::internal())?
                .status;
            let status = if matches!(status.as_str(), "queued" | "running") {
                StatusCode::ACCEPTED
            } else {
                StatusCode::OK
            };
            Ok(json_reply(status, result))
        }
        "verify" => recovery::verify(service, agent.recovery, id).await,
        "" => {
            let result = tokio::task::spawn_blocking(move || get_run(&service, &id))
                .await
                .map_err(|_| Problem::internal())??;
            Ok(json_reply(StatusCode::OK, result))
        }
        _ => unreachable!("endpoint already checked"),
    }
}

async fn answer_input(service: BatchService, req: Request, run: &str, question: &str) -> Response {
    let input: AnswerInput = match models::read_input(req, &["requestId", "answers"], false).await {
        Ok((_, input)) => input,
        Err(error) => return failure(error.status, error.code, &error.message),
    };
    let decode = |id| percent_decode_str(id).decode_utf8_lossy().into_owned();
    let run = decode(run);
    let question = decode(question);
    let permit = match service.admit_chat_write().await {
        Ok(permit) => permit,
        Err(error) => return failure(error.status, error.code, error.message),
    };
    let cancel = service.shutdown().child_token();
    let _cancel_on_disconnect = cancel.clone().drop_guard();
    let result = tokio::task::spawn_blocking(move || {
        let _permit = permit;
        let store = service.store();
        let mut receipt = None;
        store
            .update(&cancel, &mut |tx| {
                if store.write_faulted() || store.replica_error().is_some() {
                    return Err(crate::harness::state::batch::reject(
                        503,
                        "record-storage-unavailable",
                        "运行记录副本不可用，请稍后重试",
                    ));
                }
                receipt = Some(tx.answer_chat(&run, &question, &input, &stamp()?)?);
                Ok(())
            })
            .map_err(Problem::update)?;
        service.wake();
        receipt.ok_or_else(Problem::internal)
    })
    .await;
    match result {
        Ok(Ok(receipt)) => json_reply(StatusCode::OK, receipt),
        Ok(Err(error)) => error.response(),
        Err(_) => Problem::internal().response(),
    }
}

fn get_run(service: &BatchService, id: &str) -> Result<Box<RawValue>, Problem> {
    service
        .store()
        .run_with_task(id)
        .map_err(Problem::read)?
        .ok_or_else(|| Problem::new(404, "not-found", "运行记录不存在"))
}

#[derive(Deserialize)]
struct RunStatus {
    status: String,
}

async fn submit(service: BatchService, req: Request) -> Result<Response, Problem> {
    let raw = read_json_value(req).await.map_err(|(status, message)| {
        if status.is_server_error() {
            Problem::internal()
        } else {
            Problem::new(status.as_u16(), "invalid-request", message)
        }
    })?;
    if !raw.is_object() {
        return Err(Problem::invalid("任务请求必须为 JSON 对象"));
    }
    let input = serde_json::from_value::<WireInput>(normalize_keys(raw))
        .map_err(|_| Problem::invalid("任务请求字段无效或含未声明的字段"))?
        .into_input();
    let (accepted, document) = tokio::task::spawn_blocking(move || {
        let accepted = service.submit(input).map_err(Problem::update)?;
        // The response is the accepted snapshot even after a slot claims the run.
        let mut fields: BTreeMap<String, Box<RawValue>> =
            serde_json::from_str(accepted.accepted.run.get()).map_err(|_| Problem::internal())?;
        fields.insert("task".into(), accepted.accepted.task);
        Ok::<_, Problem>((accepted.duplicate, fields))
    })
    .await
    .map_err(|_| Problem::internal())??;
    let id =
        serde_json::from_str::<String>(document.get("id").ok_or_else(Problem::internal)?.get())
            .map_err(|_| Problem::internal())?;
    let location = run_location(&id)?;
    let mut response = json_reply(
        if accepted {
            StatusCode::OK
        } else {
            StatusCode::ACCEPTED
        },
        document,
    );
    response.headers_mut().insert(header::LOCATION, location);
    Ok(response)
}

fn run_location(id: &str) -> Result<axum::http::HeaderValue, Problem> {
    let location = format!(
        "/api/agent/runs/{}",
        percent_encoding::utf8_percent_encode(id, percent_encoding::NON_ALPHANUMERIC)
    );
    // Run identifiers use ASCII letters, numbers and the hyphen from the frozen Go generator.
    location
        .replace("%2D", "-")
        .replace("%5F", "_")
        .parse()
        .map_err(|_| Problem::internal())
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct WireInput {
    request_id: Option<String>,
    kind: Option<String>,
    steps: Option<Vec<Option<WireStep>>>,
}
#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields)]
struct WireStep {
    tool: Option<String>,
    args: Option<BTreeMap<String, Value>>,
}
impl WireInput {
    fn into_input(self) -> BatchInput {
        BatchInput {
            request_id: self.request_id.unwrap_or_default(),
            kind: self.kind.unwrap_or_default(),
            steps: self
                .steps
                .unwrap_or_default()
                .into_iter()
                .map(|step| {
                    let step = step.unwrap_or_default();
                    BatchStep {
                        tool: step.tool.unwrap_or_default(),
                        args: step.args,
                    }
                })
                .collect(),
        }
    }
}

// Go decodes typed object fields case-insensitively. The tool argument map is opaque.
fn normalize_keys(mut value: Value) -> Value {
    fn canonical(value: &mut Value, allowed: &[&str]) {
        if let Some(obj) = value.as_object_mut() {
            let mut normalized = serde_json::Map::new();
            for (key, value) in std::mem::take(obj) {
                let key = allowed
                    .iter()
                    .copied()
                    .find(|candidate| candidate.eq_ignore_ascii_case(&key))
                    .unwrap_or(&key);
                normalized.insert(key.into(), value);
            }
            *obj = normalized;
        }
    }
    canonical(&mut value, &["requestId", "kind", "steps"]);
    if let Some(steps) = value.get_mut("steps").and_then(Value::as_array_mut) {
        for step in steps {
            canonical(step, &["tool", "args"]);
        }
    }
    value
}

async fn info(agent: &Agent) -> Value {
    let Some(service) = &agent.batch else {
        return runtime_info(
            "unavailable",
            "unavailable",
            0,
            BatchLimits::default(),
            Some(DEMO),
            json!([]),
        );
    };
    let worker = service.worker();
    let guard_error = service.admit_chat_write().await.err();
    let store = service.store();
    let replica = store.replica_error();
    let write_ready = !store.write_faulted();
    let closed = service.shutdown().is_cancelled();
    let clone = service.clone();
    let profiles = agent.models.as_ref().map(|models| models.store.clone());
    let (queue, model_error) = tokio::task::spawn_blocking(move || {
        let queue = (!closed)
            .then(|| clone.store().queued_count().ok())
            .flatten();
        let model_error = match profiles.map(|profiles| profiles.available()) {
            Some(Ok(true)) => None,
            Some(Ok(false)) => Some("请先配置支持文本与函数调用的模型".into()),
            Some(Err(error)) => Some(error.message),
            None => Some("模型配置服务不可用".into()),
        };
        (queue, model_error)
    })
    .await
    .unwrap_or_else(|_| (None, Some("模型配置服务不可用".into())));
    let read_ready = queue.is_some();
    let storage = if closed {
        "closed"
    } else if read_ready && write_ready && replica.is_none() {
        "ready"
    } else {
        "unavailable"
    };
    let mut health = json!({
        "read":if read_ready {"ready"}else{"unavailable"},
        "write":if write_ready {"ready"}else{"unavailable"},
        "records":if replica.is_none() {"ready"}else{"unavailable"},
    });
    if !write_ready
        || matches!(
            replica,
            Some(crate::harness::sessionstore::ReplicaError::Integrity(_))
        )
    {
        health["recovery"] = "verification-required".into();
    } else if replica.is_some() {
        health["recovery"] = "retrying".into();
    }
    let batch_error = guard_error.or_else(|| service.readiness().err());
    let read_error = (!read_ready).then_some("任务存储不可用，无法确认运行状态");
    let reason = batch_error.map(|error| error.message).or(read_error);
    let mut body = runtime_info(
        worker,
        storage,
        queue.unwrap_or(0),
        service.limits(),
        reason,
        if service.tools_ready() {
            schemas()
        } else {
            json!([])
        },
    );
    body["storageHealth"] = health;
    let governance_error = guard_error.map(|error| error.message);
    body["approvals"] = capability(governance_error);
    body["resourceLocks"] = capability(governance_error);
    let chat_error = service.chat_ready().err();
    body["agent"] = capability(
        governance_error
            .or(read_error)
            .or(chat_error.as_ref().map(|error| error.message.as_ref()))
            .or(model_error.as_deref())
            .or(agent
                .chat_snapshot
                .is_none()
                .then_some("聊天能力目录尚未就绪")),
    );
    body["mcp"] = capability((closed || agent.mcp.is_none()).then_some("MCP 服务尚未就绪"));
    body["skills"] = capability((closed || agent.skills.is_none()).then_some("技能存储未就绪"));
    let execution_unavailable = closed || agent.execution.is_none() || agent.mcp_engine.is_none();
    let execution_error = guard_error
        .filter(|error| error.code == "execution-recovery")
        .map(|error| error.message);
    body["containerExecution"] =
        capability(execution_error.or(execution_unavailable.then_some("容器执行能力尚未就绪")));
    body["executionRuntimes"] = body["containerExecution"].clone();
    body
}

fn capability(reason: Option<&str>) -> Value {
    match reason {
        Some(reason) => json!({"available":false,"reason":reason}),
        None => json!({"available":true}),
    }
}

fn runtime_info(
    worker: &str,
    storage: &str,
    depth: usize,
    limits: BatchLimits,
    reason: Option<&str>,
    tools: Value,
) -> Value {
    let available = reason.is_none();
    let inactive = capability(Some(DEMO));
    let mut body = json!({
        "available":available,"worker":worker,"storage":storage,"queueDepth":depth,"limits":limits,"tools":tools,
        "agent":inactive,"approvals":inactive,"resourceLocks":inactive,"skills":inactive,"mcp":inactive,
        "containerExecution":inactive,"executionRuntimes":inactive,
        "workflow":{"available":false,"reason":"工作流功能已退役"},
        "workflowV2":{"available":false,"reason":"工作流功能已退役"},
        "batch":{"available":available}
    });
    if let Some(reason) = reason {
        body["reason"] = reason.into();
        body["batch"]["reason"] = reason.into();
    }
    body
}

fn schemas() -> Value {
    let items = [
        ("docker_containers_list", "列出容器视图，最多 200 条"),
        ("docker_images_list", "列出镜像视图，最多 200 条"),
        ("docker_policy_view", "返回挂载根与保留端口这两条策略事实"),
        (
            "docker_self_container",
            "返回面板自身所在容器的 ID，未识别时 identified 为 false",
        ),
    ];
    Value::Array(items.into_iter().map(|(name,description)|json!({
        "name":name,"description":description,"parameters":{"type":"object","additionalProperties":false},
        "metadata":{"domain":"docker","action":name,"effect":"read","exposure":"agent","version":"1","readOnly":true,"default":true}
    })).collect())
}

struct Query {
    fields: BTreeMap<String, String>,
    limit: i64,
}

async fn tool_catalog(agent: Agent, raw_query: &str) -> Result<Response, Problem> {
    let (Some(service), Some(resolve)) = (agent.batch, agent.tool_catalog) else {
        return Err(Problem::new(503, "unavailable", "扩展运行服务不可用"));
    };
    if service.shutdown().is_cancelled() {
        return Err(Problem::new(503, "runtime-stopped", "任务运行内核已停止"));
    }
    let mut query = parse_query(raw_query, &["sessionId", "domain", "available"], 50)?;
    let session = query.take("sessionId");
    let domain = query.take("domain");
    let available = match query.take("available").as_str() {
        "" => None,
        "1" | "t" | "T" | "true" | "TRUE" | "True" => Some(true),
        "0" | "f" | "F" | "false" | "FALSE" | "False" => Some(false),
        _ => {
            return Err(Problem::new(
                400,
                "invalid-filter",
                "available 必须为 true 或 false",
            ));
        }
    };
    let result =
        tokio::task::spawn_blocking(move || resolve(service.store(), &session, &domain, available))
            .await
            .map_err(|_| Problem::internal())?;
    Ok(match result {
        Ok(catalog) => json_reply(StatusCode::OK, catalog),
        Err(error) => failure(error.status, error.code, &error.message),
    })
}

impl Query {
    fn take(&mut self, key: &str) -> String {
        self.fields.remove(key).unwrap_or_default()
    }
}
fn parse_query(raw: &str, allowed: &[&str], default: i64) -> Result<Query, Problem> {
    let bytes = raw.as_bytes();
    let mut offset = 0;
    while offset < bytes.len() {
        match bytes[offset] {
            b';' => return Err(Problem::invalid("查询参数编码无效")),
            b'%' => {
                if !bytes
                    .get(offset + 1..offset + 3)
                    .is_some_and(|digits| digits.iter().all(u8::is_ascii_hexdigit))
                {
                    return Err(Problem::invalid("查询参数编码无效"));
                }
                offset += 3;
            }
            _ => offset += 1,
        }
    }
    if percent_decode_str(raw).decode_utf8().is_err() {
        return Err(Problem::invalid("查询参数编码无效"));
    }
    let mut fields = BTreeMap::new();
    for (key, value) in form_urlencoded::parse(raw.as_bytes()) {
        if !allowed.contains(&key.as_ref())
            || value.is_empty()
            || value.len() > 256
            || fields
                .insert(key.into_owned(), value.into_owned())
                .is_some()
        {
            return Err(Problem::invalid("查询参数无效或重复"));
        }
    }
    let limit = if let Some(value) = fields.remove("limit") {
        value
            .parse::<i64>()
            .ok()
            .filter(|n| !value.starts_with('+') && (1..=200).contains(n))
            .ok_or_else(|| Problem::invalid("每页条数必须为 1 到 200 的整数"))?
    } else {
        default
    };
    Ok(Query { fields, limit })
}
fn cursor(raw: String) -> Result<String, Problem> {
    number_cursor(&raw).map_err(|_| Problem::new(400, "invalid-cursor", "分页游标无效"))?;
    Ok(raw)
}
fn page(result: FactPage) -> Response {
    #[derive(serde::Serialize)]
    #[serde(rename_all = "camelCase")]
    struct List {
        items: Vec<Box<RawValue>>,
        next_cursor: String,
        has_more: bool,
    }
    json_reply(
        StatusCode::OK,
        List {
            items: result.items,
            next_cursor: result.next_cursor.unwrap_or_default(),
            has_more: result.has_more,
        },
    )
}
async fn read<T: Send + 'static>(
    work: impl FnOnce() -> io::Result<T> + Send + 'static,
) -> Result<T, Problem> {
    tokio::task::spawn_blocking(work)
        .await
        .map_err(|_| Problem::internal())?
        .map_err(Problem::read)
}

struct Problem {
    status: u16,
    code: &'static str,
    message: &'static str,
}
impl Problem {
    fn new(status: u16, code: &'static str, message: &'static str) -> Self {
        Self {
            status,
            code,
            message,
        }
    }
    fn invalid(message: &'static str) -> Self {
        Self::new(400, "invalid-request", message)
    }
    fn internal() -> Self {
        Self::new(500, "internal", "任务运行服务发生错误")
    }
    fn read(error: io::Error) -> Self {
        match error.kind() {
            io::ErrorKind::NotFound => Self::new(404, "not-found", "运行记录不存在"),
            io::ErrorKind::InvalidInput => {
                Self::new(400, "future-cursor", "事件游标超过当前运行进度")
            }
            _ => Self::new(
                503,
                "storage-unavailable",
                "任务存储不可用，无法确认运行状态",
            ),
        }
    }
    fn update(error: UpdateError) -> Self {
        match error {
            UpdateError::CommitUnknown(_) => Self::new(
                503,
                "storage-commit-unconfirmed",
                "保存结果尚未确认，已暂停执行；请使用原请求标识核实，不能重复提交操作",
            ),
            UpdateError::NotCommitted(cause) => {
                if let Some(rejected) = cause
                    .get_ref()
                    .and_then(|cause| cause.downcast_ref::<BatchRejection>())
                {
                    return Self::new(rejected.status, rejected.code, rejected.message);
                }
                if cause.kind() == io::ErrorKind::Interrupted {
                    return Self::new(
                        408,
                        "request-cancelled",
                        "请求已取消或超时，可使用原请求标识查询结果",
                    );
                }
                Self::read(cause)
            }
        }
    }
    fn response(self) -> Response {
        failure(self.status, self.code, self.message)
    }
}
fn failure(status: u16, code: &str, message: &str) -> Response {
    json_reply(
        StatusCode::from_u16(status).expect("static HTTP status"),
        json!({"error":message,"code":code}),
    )
}
