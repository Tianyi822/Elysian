use super::{Error, Mutation, Websites, caddy, changes::AgentDeployment, inputs, registry};
use crate::{
    harness::{
        reconciliation::{TaskObservation, TaskOutcome, TaskProgress},
        state::batch_execution::Failure,
    },
    task_records::Reference,
    tools::{Ticket, events::ToolError},
    websites::{
        deployments::{Task, request, timestamp},
        sources::valid_id,
    },
};
use serde::Deserialize;
use serde_json::{Value, json, value::RawValue};
use std::{collections::BTreeMap, io};
use tokio_util::sync::CancellationToken;

#[derive(Clone, Copy)]
pub(crate) enum AgentWrite {
    Deploy,
    Rollback,
    Cancel,
    Access,
    Start,
    Stop,
    Remove,
}

impl AgentWrite {
    pub(crate) fn named(name: &str) -> Option<Self> {
        Some(match name {
            "website_deployment_submit" => Self::Deploy,
            "website_rollback" => Self::Rollback,
            "website_deployment_cancel" => Self::Cancel,
            "website_access_set" => Self::Access,
            "website_start" => Self::Start,
            "website_stop" => Self::Stop,
            "website_remove" => Self::Remove,
            _ => return None,
        })
    }

    pub(crate) fn asynchronous(self) -> bool {
        matches!(self, Self::Deploy | Self::Rollback | Self::Cancel)
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct WriteArgs {
    id: String,
    task_id: Option<String>,
    request_id: Option<String>,
    release_id: Option<String>,
    mode: Option<String>,
    domain: Option<String>,
    deployment: Option<Box<request::Input>>,
}

pub(crate) struct WriteInput {
    args: WriteArgs,
    pub(crate) reference: Option<Reference>,
}

impl WriteInput {
    pub(crate) fn parse(write: AgentWrite, raw: &str) -> Result<Self, &'static str> {
        let args: WriteArgs = serde_json::from_str(raw).map_err(|_| "网站工具参数无效")?;
        if args.id.is_empty()
            || args.id == "*"
            || args.id.trim() != args.id
            || args.id.len() > 4000
            || args.id.contains(['\0', '\r', '\n', '\t'])
        {
            return Err("网站操作必须绑定明确的资源对象");
        }
        let reference = match write {
            AgentWrite::Deploy => {
                let input = args.deployment.as_deref().ok_or("缺少部署配置")?;
                if input.access.certificate_pem.is_some() || input.access.private_key_pem.is_some()
                {
                    return Err("Agent 部署不得接收证书或私钥原文，请复用已有项目");
                }
                let target = if input.project_id.is_empty() {
                    if input.access.mode != "direct" {
                        return Err("新网站仅允许直接访问；域名证书请先由管理员在网站页配置");
                    }
                    inputs::validate_name(&input.name).map_err(|_| "网站名称无效")?;
                    &input.name
                } else {
                    &input.project_id
                };
                if args.id != *target {
                    return Err("网站目标与部署项目不一致");
                }
                if !valid_id(&input.request_id) {
                    return Err("请求标识无效");
                }
                Some(website_reference(
                    "",
                    &input.request_id,
                    target,
                    &request::digest(input).map_err(|_| "部署请求格式无效")?,
                ))
            }
            AgentWrite::Rollback => {
                let invalid = "回滚需要固定请求标识和上一版本标识";
                let request = args
                    .request_id
                    .as_deref()
                    .filter(|id| valid_id(id))
                    .ok_or(invalid)?;
                let release = args
                    .release_id
                    .as_deref()
                    .filter(|id| valid_id(id))
                    .ok_or(invalid)?;
                let digest = request::digest(&["rollback", &args.id, request, release])
                    .map_err(|_| invalid)?;
                Some(website_reference("", request, &args.id, &digest))
            }
            AgentWrite::Cancel => {
                let task = args
                    .task_id
                    .as_deref()
                    .filter(|id| valid_id(id))
                    .ok_or("任务标识无效")?;
                Some(website_reference(task, "", &args.id, ""))
            }
            AgentWrite::Access => {
                inputs::access(&json!({"mode":args.mode, "domain":args.domain}))
                    .map_err(|_| "网站访问设置无效")?;
                None
            }
            _ => None,
        };
        Ok(Self { args, reference })
    }
}

fn website_reference(id: &str, request: &str, target: &str, digest: &str) -> Reference {
    Reference {
        domain: "website".into(),
        id: id.into(),
        request_id: request.into(),
        target: target.into(),
        digest: digest.into(),
    }
}

pub(crate) fn website_task_matches(expected: &Reference, observed: &Reference) -> bool {
    expected.domain == "website"
        && observed.domain == expected.domain
        && valid_id(&observed.id)
        && !expected.target.is_empty()
        && observed.target == expected.target
        && (!expected.id.is_empty() || !expected.request_id.is_empty())
        && (expected.id.is_empty() || observed.id == expected.id)
        && (expected.request_id.is_empty() || observed.request_id == expected.request_id)
        && (expected.digest.is_empty() || observed.digest == expected.digest)
}

pub(crate) fn website_task_binding(intent: Reference, saved: &Reference) -> Option<Reference> {
    if intent.domain != saved.domain
        || (!saved.id.is_empty() && !valid_id(&saved.id))
        || (!intent.id.is_empty() && saved.id != intent.id)
        || (!saved.target.is_empty() && saved.target != intent.target)
        || (!intent.request_id.is_empty() && saved.request_id != intent.request_id)
        || (!saved.digest.is_empty() && !intent.digest.is_empty() && saved.digest != intent.digest)
    {
        return None;
    }
    Some(Reference {
        id: saved.id.clone(),
        request_id: saved.request_id.clone(),
        digest: if saved.digest.is_empty() {
            intent.digest
        } else {
            saved.digest.clone()
        },
        ..intent
    })
}

fn task_reference(task: &Task) -> Reference {
    website_reference(
        task.id(),
        task.request_id(),
        task.agent_target(),
        task.digest(),
    )
}

pub(crate) fn not_dispatched(message: impl Into<String>) -> ToolError {
    ToolError::Business {
        code: "website-not-dispatched",
        message: message.into(),
        not_dispatched: true,
    }
}

#[derive(Clone, Copy)]
pub(crate) enum AgentRead {
    List,
    Caddy,
    Runtimes,
    Source,
    Tasks,
    Task,
    TaskLogs,
    Logs,
}

#[derive(Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub(crate) struct ReadInput {
    id: String,
    source_id: String,
    task_id: String,
    cursor: String,
    limit: Option<Box<RawValue>>,
}

impl Websites {
    pub(crate) async fn agent_write(
        &self,
        write: AgentWrite,
        input: WriteInput,
        ticket: Ticket,
        cancel: CancellationToken,
    ) -> Result<Value, ToolError> {
        if !self.available() {
            return Err(not_dispatched("网站 Agent 能力不可用"));
        }
        if cancel.is_cancelled() {
            return Err(not_dispatched("调用已取消"));
        }
        let WriteInput { args, reference } = input;
        if let Some(reference) = reference {
            if matches!(write, AgentWrite::Cancel) {
                let ledger = self.deployments.clone();
                let id = reference.id.clone();
                let task = super::blocking(move || ledger.get(&id))
                    .await
                    .map_err(|_| not_dispatched("无法读取指定部署任务"))?;
                let observed = task_reference(&task);
                if !website_task_matches(&reference, &observed) {
                    return Err(not_dispatched("任务不属于该网站项目"));
                }
                if cancel.is_cancelled() {
                    return Err(not_dispatched("调用已取消"));
                }
                self.cancel_deployment(observed.id.clone())
                    .await
                    .map_err(|error| ToolError::Internal(error.to_string()))?;
                return Ok(
                    json!({"value":{"id":observed.id,"requestId":observed.request_id,
                    "cancelRequested":true},"task":observed}),
                );
            }
            let request = match write {
                AgentWrite::Deploy => {
                    AgentDeployment::Submit(args.deployment.expect("validated deployment"))
                }
                AgentWrite::Rollback => AgentDeployment::Rollback {
                    project_id: args.id,
                    request_id: args.request_id.expect("validated request"),
                    release_id: args.release_id.expect("validated release"),
                },
                _ => unreachable!("only deployment writes have task references"),
            };
            let body = self
                .start_agent_deployment(request, ticket, cancel)
                .await
                .map_err(|error| match error {
                    Error::Invalid(_)
                    | Error::Conflict(_)
                    | Error::NotFound(_)
                    | Error::SourceNotFound
                    | Error::Closed => not_dispatched(error.to_string()),
                    _ => ToolError::Internal(error.to_string()),
                })?;
            let task = Task::new(body);
            let observed = task_reference(&task);
            if !website_task_matches(&reference, &observed) {
                return Err("网站部署受理身份未确认".into());
            }
            return Ok(json!({"value":task_receipt(&task),"task":observed}));
        }
        let result = match write {
            AgentWrite::Access => self
                .mutate(
                    Mutation::Access(args.id.clone()),
                    json!({"mode":args.mode,"domain":args.domain}),
                )
                .await
                .map(|value| {
                    json!({
                        "id":args.id, "accessMode":value["project"]["accessMode"],
                        "domain":value["project"]["domain"].as_str().unwrap_or_default(),
                        "firewallPort":value["firewallPort"],
                    })
                }),
            AgentWrite::Start | AgentWrite::Stop => self
                .set_running(&args.id, matches!(write, AgentWrite::Start))
                .await
                .map(|value| json!({"id":value["id"],"runState":value["runState"]})),
            AgentWrite::Remove => self
                .mutate(
                    Mutation::Delete(args.id),
                    json!({"confirm":"DELETE_WEBSITE_AND_DATA"}),
                )
                .await
                .map(|_| json!({"removed":true})),
            _ => unreachable!("deployment writes have task references"),
        };
        drop(ticket);
        result.map_err(|error| ToolError::Internal(error.to_string()))
    }

    pub(crate) fn observe_agent_task(
        &self,
        expected: &Reference,
    ) -> io::Result<Option<TaskObservation>> {
        let Some(task) = self.bound_agent_task(expected)? else {
            return Ok(None);
        };
        let outcome = match task.state() {
            "queued" | "building" | "publishing" | "awaiting-config" => TaskOutcome::Running,
            "succeeded" if !task.unsettled() => TaskOutcome::Succeeded,
            "failed" | "cancelled" | "interrupted" if !task.unsettled() => TaskOutcome::Failed(
                Failure::new("domain-task-failed", "网站部署未成功，请检查网站任务状态"),
            ),
            _ => TaskOutcome::Unknown(Failure::new(
                "domain-task-unknown",
                "网站部署结果未确认，须核实实际状态，禁止自动重投",
            )),
        };
        let progress = matches!(outcome, TaskOutcome::Running).then(|| TaskProgress {
            state: "running",
            message: task.text("stage").into(),
            updated_at: task.text("updatedAt").into(),
            ..Default::default()
        });
        Ok(Some(TaskObservation {
            reference: task_reference(&task),
            outcome,
            receipt: Some(serde_json::value::to_raw_value(&task_receipt(&task))?),
            progress,
        }))
    }

    pub(crate) async fn cancel_agent_task(&self, expected: &Reference) -> io::Result<()> {
        let (service, expected) = (self.clone(), expected.clone());
        let id = tokio::task::spawn_blocking(move || {
            service.bound_agent_task(&expected).and_then(|task| {
                task.map(|t| t.id().to_owned())
                    .ok_or_else(|| io::Error::other("已受理的网站任务记录缺失"))
            })
        })
        .await
        .map_err(io::Error::other)??;
        self.cancel_deployment(id)
            .await
            .map_err(|error| io::Error::other(error.to_string()))
    }

    fn bound_agent_task(&self, expected: &Reference) -> io::Result<Option<Task>> {
        let read_failed = |error: Error| io::Error::other(error.to_string());
        if !expected.id.is_empty() {
            let task = match self.deployments.get(&expected.id) {
                Ok(task) => task,
                Err(Error::DeploymentNotFound) => return Ok(None),
                Err(error) => return Err(read_failed(error)),
            };
            return if website_task_matches(expected, &task_reference(&task)) {
                Ok(Some(task))
            } else {
                Err(io::Error::other("网站部署任务身份不匹配"))
            };
        }
        let mut tasks = self
            .deployments
            .list()
            .map_err(read_failed)?
            .into_iter()
            .filter(|task| {
                !expected.request_id.is_empty() && task.request_id() == expected.request_id
            });
        let Some(task) = tasks.next() else {
            return Ok(None);
        };
        if tasks.next().is_some() || !website_task_matches(expected, &task_reference(&task)) {
            return Err(io::Error::other("网站部署任务身份不唯一或不匹配"));
        }
        Ok(Some(task))
    }

    pub(crate) async fn agent_read(
        &self,
        read: AgentRead,
        input: ReadInput,
    ) -> Result<Value, Error> {
        if !self.available() {
            return Err(Error::Unavailable("网站 Agent 能力不可用".into()));
        }
        match read {
            AgentRead::List => Ok(Value::Array(
                self.read_registry()
                    .await?
                    .iter()
                    .take(200)
                    .map(project_receipt)
                    .collect(),
            )),
            AgentRead::Caddy => {
                let config = caddy::current_config(&self.socket)
                    .await
                    .map_err(|_| Error::Unavailable("无法读取宿主 Caddy 配置".into()))?;
                caddy_receipt(config)
            }
            AgentRead::Runtimes => {
                let catalog = self.runtimes.get().await.map_err(Error::Unavailable)?;
                serde_json::to_value(&*catalog).map_err(|error| Error::Failed(error.to_string()))
            }
            AgentRead::Source => {
                let source = self.sources.get(input.source_id).await?.for_agent();
                serde_json::to_value(source).map_err(|error| Error::Failed(error.to_string()))
            }
            AgentRead::Tasks => {
                let ledger = self.deployments.clone();
                super::blocking(move || {
                    let mut tasks = ledger.list()?;
                    tasks.retain(|task| !input.id.is_empty() && task.agent_target() == input.id);
                    tasks.sort_by(|a, b| b.text("createdAt").cmp(a.text("createdAt")));
                    Ok(Value::Array(
                        tasks.iter().take(100).map(task_receipt).collect(),
                    ))
                })
                .await
            }
            AgentRead::Task | AgentRead::TaskLogs => {
                let ledger = self.deployments.clone();
                super::blocking(move || {
                    let task = ledger.get(&input.task_id)?;
                    if input.id.is_empty() || task.agent_target() != input.id {
                        return Err(Error::Invalid("任务不属于该网站项目".into()));
                    }
                    if matches!(read, AgentRead::Task) {
                        return Ok(task_receipt(&task));
                    }
                    let entries = [
                        json!({"timestamp": task.text("createdAt"), "stream": "status", "state": "queued"}),
                        json!({"timestamp": task.text("updatedAt"), "stream": "status", "state": task.state(), "testResult": task.text("testResult")}),
                    ];
                    let mut page = log_page(&entries, &input)?;
                    page["id"] = task.id().into();
                    page["rawWithheld"] = true.into();
                    page["reason"] = "构建自由日志可能包含源码秘密；仅返回持久化结构化状态".into();
                    Ok(page)
                })
                .await
            }
            AgentRead::Logs => {
                let project = self.record(&input.id).await?;
                let lines = self
                    .logs(&input.id)
                    .await
                    .map_err(|_| Error::Failed("无法读取网站应用日志".into()))?;
                let (mut error, mut warning, mut other) = (0, 0, 0);
                for line in &lines {
                    let lower = line.to_lowercase();
                    if lower.contains("error") || lower.contains("fatal") {
                        error += 1;
                    } else if lower.contains("warn") {
                        warning += 1;
                    } else {
                        other += 1;
                    }
                }
                let entries = [json!({
                    "timestamp": timestamp(),
                    "stream": "combined",
                    "count": lines.len(),
                    "severityCounts": {"error": error, "warning": warning, "other": other},
                })];
                let mut page = log_page(&entries, &input)?;
                page["id"] = project.id.into();
                page["rawWithheld"] = true.into();
                page["currentRelease"] = project
                    .current_release
                    .map_or(String::new(), |r| r.id)
                    .into();
                page["previousRelease"] = project
                    .previous_release
                    .map_or(String::new(), |r| r.id)
                    .into();
                Ok(page)
            }
        }
    }
}

fn project_receipt(row: &registry::Record) -> Value {
    json!({
        "id": row.id, "kind": row.kind, "name": row.name, "category": row.category,
        "port": row.port, "accessMode": row.access_mode, "domain": row.domain,
        "enabled": row.enabled, "runtimeVersion": row.runtime_version,
        "containerName": row.container_name, "imageRef": row.image_ref,
        "rootDir": row.root_dir, "expiryAt": row.expiry_at, "createdAt": row.created_at,
    })
}

fn task_receipt(task: &Task) -> Value {
    json!({
        "id": task.id(), "requestId": task.request_id(), "projectId": task.project_id(),
        "target": task.agent_target(), "sourceId": task.source_id(), "state": task.state(),
        "stage": task.text("stage"), "createdAt": task.text("createdAt"),
        "updatedAt": task.text("updatedAt"), "testResult": task.text("testResult"),
    })
}

fn caddy_receipt(config: Value) -> Result<Value, Error> {
    #[derive(Deserialize)]
    struct Config {
        apps: Option<Apps>,
    }
    #[derive(Default, Deserialize)]
    struct Apps {
        http: Option<Http>,
        tls: Option<Value>,
    }
    #[derive(Deserialize)]
    struct Http {
        servers: Option<BTreeMap<String, Option<Server>>>,
    }
    #[derive(Default, Deserialize)]
    struct Server {
        listen: Option<Vec<String>>,
        routes: Option<Vec<Value>>,
    }
    let invalid = || Error::Failed("宿主 Caddy 返回了无效的配置对象".into());
    if !config.is_object() {
        return Err(invalid());
    }
    let config: Config = serde_json::from_value(config).map_err(|_| invalid())?;
    let apps = config.apps.unwrap_or_default();
    let servers = apps.http.and_then(|http| http.servers).unwrap_or_default();
    let servers: Vec<_> = servers
        .into_iter()
        .map(|(name, server)| {
            let server = server.unwrap_or_default();
            json!({
                "name": name,
                "listen": server.listen.unwrap_or_default(),
                "routeCount": server.routes.as_ref().map_or(0, Vec::len),
            })
        })
        .collect();
    Ok(json!({"servers": servers, "tlsConfigured": apps.tls.is_some()}))
}

fn log_page(entries: &[Value], input: &ReadInput) -> Result<Value, Error> {
    let offset = if input.cursor.is_empty() {
        0
    } else {
        input
            .cursor
            .parse::<usize>()
            .ok()
            .filter(|offset| *offset <= isize::MAX as usize && offset.to_string() == input.cursor)
            .ok_or_else(|| Error::Invalid("结构化日志游标无效".into()))?
    };
    let limit = input.limit.as_deref().map_or(Some(0), |value| {
        crate::json_number::exact_integer(value.get())
    });
    let limit = match limit {
        Some(0) => 50,
        Some(limit @ 1..=100) => limit as usize,
        _ => return Err(Error::Invalid("日志分页数量须为 1 到 100".into())),
    };
    if offset > entries.len() {
        return Err(Error::Invalid("结构化日志游标超出范围".into()));
    }
    let end = (offset + limit).min(entries.len());
    let has_more = end < entries.len();
    Ok(json!({
        "entries": &entries[offset..end], "cursor": input.cursor, "limit": limit,
        "next": if has_more { end.to_string() } else { String::new() }, "hasMore": has_more,
    }))
}
