use crate::{
    docker::{
        AgentErrorKind, Docker, Error,
        image_tasks::{self, DOMAIN, Request},
    },
    maintenance::{Maintenance, Permit},
    task_records::{Reference, hex_id},
    tools::{
        Ticket, digest,
        events::{Outcome, ToolError},
    },
};
use serde::Deserialize;
use serde_json::{Value, json, value::RawValue};
use std::sync::LazyLock;
use tokio_util::sync::CancellationToken;

const PULL: &str = "docker_image_pull";
const GET: &str = "docker_image_pull_get";
const LOGS: &str = "docker_image_pull_logs";
pub(crate) const CANCEL: &str = "docker_image_pull_cancel";
const REMOVE: &str = "docker_image_remove";

#[derive(Deserialize)]
struct Descriptor<'a> {
    name: &'a str,
    parameters: &'a RawValue,
}

pub(in crate::tools) struct Tool {
    pub(in crate::tools) name: &'static str,
    pub(in crate::tools) descriptor: &'static RawValue,
    digest: String,
    parameters: &'static RawValue,
}

static CATALOG: LazyLock<Vec<Tool>> = LazyLock::new(|| {
    serde_json::from_str::<Vec<&RawValue>>(include_str!("../docker-image-catalog.json"))
        .expect("valid frozen image tool catalog")
        .into_iter()
        .map(|raw| {
            let descriptor: Descriptor<'_> =
                serde_json::from_str(raw.get()).expect("valid image tool descriptor");
            Tool {
                name: descriptor.name,
                descriptor: raw,
                parameters: descriptor.parameters,
                digest: digest(raw.get().as_bytes()),
            }
        })
        .collect()
});

pub(in crate::tools) fn by_digest(expected: &str) -> Option<&'static Tool> {
    CATALOG.iter().find(|tool| tool.digest == expected)
}

pub(in crate::tools) fn current_descriptors() -> impl Iterator<Item = Box<RawValue>> {
    CATALOG
        .iter()
        .filter(|tool| tool.name != LOGS)
        .map(|tool| tool.descriptor.to_owned())
}

pub(crate) fn asynchronous(name: &str) -> bool {
    matches!(name, PULL | CANCEL)
}

pub(crate) fn write_tool(name: &str) -> bool {
    asynchronous(name) || name == REMOVE
}

pub(crate) fn task_lookup(name: &str) -> bool {
    matches!(name, GET | LOGS | CANCEL)
}

pub(crate) fn retired_replacement(name: &str) -> Option<&'static str> {
    (name == LOGS).then_some(GET)
}

pub(crate) fn search_names(name: &str) -> &'static [&'static str] {
    if name == GET {
        &["拉取日志", "拉取任务日志"]
    } else {
        &[]
    }
}

pub(crate) fn task_intent(name: &str, raw: &str) -> Result<Reference, &'static str> {
    let args: Value = serde_json::from_str(raw).map_err(|_| "镜像任务参数无效")?;
    let target = field(&args, "id");
    let (id, request_id) = match name {
        PULL if hex_id(field(&args, "requestId")) => ("", field(&args, "requestId")),
        CANCEL if hex_id(field(&args, "taskId")) => (field(&args, "taskId"), ""),
        _ => return Err("镜像任务缺少固定请求身份"),
    };
    if target.is_empty() {
        return Err("镜像任务缺少固定目标");
    }
    Ok(Reference {
        domain: DOMAIN.into(),
        id: id.into(),
        request_id: request_id.into(),
        target: target.into(),
        digest: String::new(),
    })
}

pub(crate) fn bind_task(name: &str, raw: &str, task: &Reference) -> Option<Reference> {
    let mut expected = task_intent(name, raw).ok()?;
    if task.domain != DOMAIN
        || !task.digest.is_empty()
        || (!task.target.is_empty() && expected.target != task.target)
        || (!task.id.is_empty() && !hex_id(&task.id))
        || (!task.request_id.is_empty() && !hex_id(&task.request_id))
        || (!expected.id.is_empty() && expected.id != task.id)
        || (!expected.request_id.is_empty() && expected.request_id != task.request_id)
        || (!task.id.is_empty()
            && !task.request_id.is_empty()
            && task.id != image_tasks::task_id(&task.request_id))
    {
        return None;
    }
    if !task.id.is_empty() {
        expected.id.clone_from(&task.id);
    }
    if !task.request_id.is_empty() {
        expected.request_id.clone_from(&task.request_id);
    }
    Some(expected)
}

pub(in crate::tools) struct Arguments(Value);

impl Tool {
    pub(in crate::tools) fn arguments(
        &self,
        value: Value,
        raw: &RawValue,
    ) -> kardia::Result<Arguments> {
        crate::harness::schema::check(self.parameters, raw)
            .map_err(|error| format!("tool-arguments-rejected: {error}"))?;
        Ok(Arguments(value))
    }
}

#[derive(Clone)]
pub(crate) struct Images {
    pub(crate) docker: Docker,
    pub(crate) maintenance: Option<Maintenance>,
}

impl Images {
    pub(in crate::tools) async fn invoke(
        self,
        tool: &'static Tool,
        args: Arguments,
        ticket: Ticket,
        cancel: CancellationToken,
    ) -> Outcome {
        let check = ticket.clone();
        let token = cancel.clone();
        blocking(move || check.consume_backend(&token).map_err(rejected)).await?;
        let permit = if write_tool(tool.name) {
            self.permit().await?
        } else {
            None
        };
        let args = args.0;
        let authorize = move || ticket.recheck_backend(&cancel);
        match tool.name {
            PULL => {
                let request = Request::parse(
                    field(&args, "id"),
                    field(&args, "requestId"),
                    field(&args, "registry"),
                )
                .map_err(input_error)?;
                blocking(move || {
                    let task = self
                        .docker
                        .submit_pull(request, permit, authorize)
                        .map_err(input_error)?;
                    Ok(json!({"value":task,"task":task.reference()}))
                })
                .await
            }
            GET | LOGS | CANCEL => {
                blocking(move || {
                    let _permit = permit;
                    let reference = Reference {
                        domain: DOMAIN.into(),
                        id: field(&args, "taskId").into(),
                        request_id: String::new(),
                        target: field(&args, "id").into(),
                        digest: String::new(),
                    };
                    if reference.target.is_empty() {
                        return Err(rejected("镜像任务缺少固定目标"));
                    }
                    let cancel = tool.name == CANCEL;
                    let task = self
                        .docker
                        .pull_task(&reference, cancel, authorize)
                        .map_err(input_error)?
                        .ok_or_else(|| rejected("镜像任务不存在"))?;
                    match tool.name {
                        CANCEL => Ok(json!({
                            "value": {"id": task.id, "cancelRequested": true},
                            "task": task.reference()
                        })),
                        LOGS => task
                            .logs(field(&args, "cursor"), args.get("limit"))
                            .map_err(input_error),
                        _ => serde_json::to_value(task).map_err(|error| error.to_string().into()),
                    }
                })
                .await
            }
            REMOVE => {
                let id = field(&args, "id").to_owned();
                if !id.strip_prefix("sha256:").is_some_and(hex_id) {
                    return Err(rejected("Agent 删除镜像必须使用完整 sha256 ID"));
                }
                let docker = self.docker.clone();
                docker
                    .start_mutation(permit, async move {
                        blocking(move || authorize().map_err(rejected)).await?;
                        let service = self
                            .docker
                            .service()
                            .ok_or_else(|| rejected("Docker 能力未配置"))?;
                        service.remove_image(&id).await.map_err(|_| {
                            ToolError::Internal("镜像删除结果未确认，请回读本地镜像".into())
                        })?;
                        Ok(json!({"removed":true}))
                    })
                    .map_err(rejected)?
                    .await
                    .map_err(|_| ToolError::Internal("镜像删除结果未确认，请回读本地镜像".into()))?
            }
            _ => unreachable!("frozen image tool"),
        }
    }

    async fn permit(&self) -> Result<Option<Permit>, ToolError> {
        match &self.maintenance {
            Some(maintenance) => maintenance
                .try_admit()
                .await
                .map(Some)
                .map_err(|_| rejected("维护期间暂停镜像变更")),
            None => Ok(None),
        }
    }
}

fn field<'a>(args: &'a Value, name: &str) -> &'a str {
    args[name].as_str().unwrap_or_default()
}

async fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> Result<T, ToolError> + Send + 'static,
) -> Result<T, ToolError> {
    tokio::task::spawn_blocking(work)
        .await
        .map_err(|_| "镜像工具执行异常退出")?
}

fn input_error(error: Error) -> ToolError {
    match error.business() {
        Some((AgentErrorKind::Rejected | AgentErrorKind::InvalidRequest, _)) => {
            let message = error.to_string();
            let code = match message.as_str() {
                "拉取镜像需要固定名称、标签和请求标识" | "镜像名称或标签格式无效" => {
                    "docker-pull-invalid"
                }
                "内嵌镜像源与独立 registry 参数不能同时使用" => {
                    "docker-registry-conflict"
                }
                "镜像源地址格式无效或不允许" => "docker-registry-invalid",
                _ => "docker-invalid-request",
            };
            ToolError::Business {
                code,
                message,
                not_dispatched: true,
            }
        }
        _ => error.to_string().into(),
    }
}

fn rejected(error: impl ToString) -> ToolError {
    ToolError::Business {
        code: "docker-operation-rejected",
        message: error.to_string(),
        not_dispatched: true,
    }
}
