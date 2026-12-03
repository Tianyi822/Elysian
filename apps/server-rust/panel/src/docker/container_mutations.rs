pub(in crate::docker) mod history;
#[cfg(test)]
mod tests;

use super::{
    Container, Docker, Error, MAX_JSON, Response, Result, Service, encode_id, image_mutations,
    inventory::text, views,
};
use crate::{
    maintenance::Permit,
    task_records::{self, ContainerProvisionGuard, Reservation, Reservations},
};
use axum::http::{Method, StatusCode};
use std::{
    collections::{HashMap, HashSet},
    future::Future,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::time::timeout;
use tokio_util::{sync::CancellationToken, task::TaskTracker};

const ACTION_TIMEOUT: Duration = Duration::from_secs(30);
const ACTION_BUSY: &str = "该容器正在执行其他操作";
const CONTAINER_MISSING: &str = "容器不存在";
const ACTION_SELF: &str = "不能对面板所在的容器执行该操作";
const CONTAINER_RUNNING: &str = "容器正在运行，请先停止再删除";

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum ContainerMutation {
    Start,
    Stop,
    Restart,
    Delete,
}

impl ContainerMutation {
    pub(crate) fn verb(self) -> &'static str {
        match self {
            Self::Start => "start",
            Self::Stop => "stop",
            Self::Restart => "restart",
            Self::Delete => "delete",
        }
    }
}

pub(crate) enum MutationReply {
    Updated(Box<Container>),
    Removed,
}

#[derive(Clone, Copy)]
pub(crate) enum MutationAccess {
    Web,
    Agent { templates_only: bool },
}

pub(crate) struct LifecycleFailure {
    pub(crate) message: String,
    pub(crate) dispatched: bool,
}

impl LifecycleFailure {
    pub(crate) fn new(error: impl ToString, dispatched: bool) -> Self {
        Self {
            message: error.to_string(),
            dispatched,
        }
    }
}

pub(super) struct Mutations {
    pub(super) operations: PathBuf,
    pub(super) agent_credentials: PathBuf,
    pub(super) agent_credentials_write: Mutex<()>,
    pub(super) history: Mutex<HashSet<String>>,
    pub(super) identities: Mutex<HashMap<String, task_records::Identity>>,
    pub(super) cancellations: Mutex<HashMap<String, CancellationToken>>,
    pub(super) recreate_admission: tokio::sync::Mutex<()>,
    pub(super) service_admission: tokio::sync::Mutex<()>,
    provision: Arc<dyn ContainerProvisionGuard>,
    containers: Reservations,
    pub(super) creation: tokio::sync::Mutex<()>,
    tasks: TaskTracker,
    pub(super) closed: Mutex<bool>,
}

impl Mutations {
    pub(super) fn new(root: &Path, provision: Arc<dyn ContainerProvisionGuard>) -> Self {
        Self {
            operations: root.join("state/agent-container-operations"),
            agent_credentials: root.join("config/agent-service-containers.json"),
            agent_credentials_write: Mutex::default(),
            history: Mutex::default(),
            identities: Mutex::default(),
            cancellations: Mutex::default(),
            recreate_admission: tokio::sync::Mutex::default(),
            service_admission: tokio::sync::Mutex::default(),
            provision,
            containers: Reservations::default(),
            creation: tokio::sync::Mutex::default(),
            tasks: TaskTracker::new(),
            closed: Mutex::default(),
        }
    }

    pub(super) fn reserve(&self, key: &str) -> Result<Reservation<'_>> {
        self.containers
            .try_acquire(vec![key.to_owned()])
            .ok_or_else(|| Error::http(StatusCode::CONFLICT, ACTION_BUSY))
    }

    pub(super) fn reserve_database(&self, id: &str, name: &str) -> Result<Reservation<'_>> {
        self.provision.try_reserve(id, name).ok_or_else(|| {
            Error::http(
                StatusCode::CONFLICT,
                "该容器正在受理数据库部署或执行其他操作",
            )
        })
    }

    fn check_history(&self, id: &str, name: &str) -> Result<()> {
        if self
            .provision
            .blocks(id, name)
            .map_err(|cause| Error::message(format!("读取数据库部署任务失败：{cause}")))?
        {
            return Err(Error::http(
                StatusCode::CONFLICT,
                "该实例已有进行中或结果未确认的部署，请先核实部署结果",
            ));
        }
        self.check_container_history(id, name)
    }

    pub(super) fn check_container_history(&self, id: &str, name: &str) -> Result<()> {
        let history = self.history.lock().unwrap();
        if history::blocks(&self.operations, &history, &self.identities, id, name)
            .map_err(|cause| Error::message(format!("读取容器操作任务失败：{cause}")))?
        {
            return Err(Error::http(
                StatusCode::CONFLICT,
                "此容器有进行中或结果未确认的操作，请先核实实际状态",
            ));
        }
        Ok(())
    }

    pub(super) async fn verify(self: &Arc<Self>, id: &str, name: &str) -> Result<()> {
        let (state, id, name) = (self.clone(), id.to_owned(), name.to_owned());
        tokio::task::spawn_blocking(move || state.check_history(&id, &name))
            .await
            .map_err(|_| Error::message("容器操作任务核验失败"))?
    }

    pub(super) async fn close(&self) {
        {
            *self.closed.lock().unwrap() = true;
            self.tasks.close();
        }
        for cancel in self.cancellations.lock().unwrap().values() {
            cancel.cancel();
        }
        self.tasks.wait().await;
    }
}

pub(crate) fn valid_web_id(id: &str) -> bool {
    let bytes = id.as_bytes();
    bytes.len() <= 128
        && bytes.first().is_some_and(u8::is_ascii_alphanumeric)
        && bytes
            .iter()
            .all(|byte| byte.is_ascii_alphanumeric() || b"_.-".contains(byte))
}

impl Docker {
    pub(crate) async fn mutate_container(
        &self,
        requested: String,
        operation: ContainerMutation,
        permit: Option<Permit>,
    ) -> Result<MutationReply> {
        if !valid_web_id(&requested) {
            return Err(Error::invalid_request("容器 ID 格式无效"));
        }
        let docker = self.clone();
        self.track_mutation(permit, async move {
            docker
                .service()
                .expect("Docker readiness is fixed")
                .run_mutation(&requested, operation, MutationAccess::Web, async || Ok(()))
                .await
        })
        .await
    }

    pub(super) async fn track_mutation<T: Send + 'static>(
        &self,
        permit: Option<Permit>,
        operation: impl Future<Output = Result<T>> + Send + 'static,
    ) -> Result<T> {
        self.start_mutation(permit, operation)?
            .await
            .map_err(|_| Error::message("容器操作任务执行失败"))?
    }

    pub(crate) fn start_mutation<T: Send + 'static>(
        &self,
        permit: Option<Permit>,
        operation: impl Future<Output = T> + Send + 'static,
    ) -> Result<tokio::task::JoinHandle<T>> {
        let Some(state) = self
            .service()
            .and_then(|service| service.mutations.as_ref())
        else {
            return Err(Error::http(
                StatusCode::SERVICE_UNAVAILABLE,
                "容器操作服务未就绪",
            ));
        };
        // Retain the maintenance permit even if the caller drops the response future.
        let closed = state.closed.lock().unwrap();
        if *closed {
            return Err(Error::http(
                StatusCode::SERVICE_UNAVAILABLE,
                "容器操作服务已停止",
            ));
        }
        Ok(state.tasks.spawn(async move {
            let _permit = permit;
            operation.await
        }))
    }
}

impl Service {
    pub(crate) async fn guard_container_mutation(
        &self,
        id: &str,
        name: &str,
    ) -> Result<(Reservation<'_>, Reservation<'_>)> {
        let state = self
            .mutations
            .as_ref()
            .ok_or_else(|| Error::http(StatusCode::SERVICE_UNAVAILABLE, "容器操作保护不可用"))?;
        let operation = state.reserve(if id.is_empty() { name } else { id })?;
        let deployment = state.reserve_database(id, name)?;
        state.verify(id, name).await?;
        Ok((operation, deployment))
    }

    pub(crate) async fn run_mutation(
        &self,
        requested: &str,
        operation: ContainerMutation,
        access: MutationAccess,
        before_write: impl AsyncFnOnce() -> Result<()>,
    ) -> Result<MutationReply> {
        let agent = matches!(access, MutationAccess::Agent { .. });
        let denied = |error: Error| match access {
            MutationAccess::Agent { .. } => Error::rejected(error.to_string()),
            MutationAccess::Web => error,
        };
        let mutations = self
            .mutations
            .as_ref()
            .expect("container mutations are configured");
        let _requested = mutations.reserve(requested).map_err(denied)?;
        let before = self.inspect_for_mutation(requested).await.map_err(denied)?;
        let id = text(&before.value["Id"]);
        if id.is_empty() {
            return Err(denied(Error::message("容器详情格式无效：缺少 Id")));
        }
        if task_records::hex_id(requested) && requested != id {
            return Err(denied(Error::invalid_request("容器详情与请求 ID 不匹配")));
        }
        let _canonical = (id != requested)
            .then(|| mutations.reserve(id))
            .transpose()
            .map_err(denied)?;
        let name = text(&before.value["Name"]);
        let name = name.strip_prefix('/').unwrap_or(name);
        if name.is_empty() {
            return Err(denied(Error::message("容器名称身份不可核验")));
        }
        let _database = mutations.reserve_database(id, name).map_err(denied)?;
        mutations.verify(id, name).await.map_err(denied)?;

        if let MutationAccess::Agent { templates_only } = access {
            self.check_agent_lifecycle_target(&before.value, templates_only)?;
        }
        if !matches!(operation, ContainerMutation::Start) && self.is_panel_container(&before.value)
        {
            return Err(denied(Error::invalid_request(ACTION_SELF)));
        }
        let state = &before.value["State"];
        if matches!(operation, ContainerMutation::Delete) {
            let labels = &before.value["Config"]["Labels"];
            if labels["elysian.database"] == "true" {
                return Err(denied(Error::http(
                    StatusCode::CONFLICT,
                    "数据库容器须在数据库页使用“删除容器及数据”操作",
                )));
            }
            if labels["elysian.website"] == "true" {
                return Err(denied(Error::http(
                    StatusCode::CONFLICT,
                    "网站容器须在网站页处理",
                )));
            }
            check_stopped(state).map_err(denied)?;
            before_write().await?;
            return self.delete_stopped(id, agent).await;
        }
        if text(&state["Status"]) == "paused" {
            return Err(denied(Error::http(
                StatusCode::CONFLICT,
                "容器已暂停，面板暂不支持恢复",
            )));
        }
        before_write().await?;
        if matches!(operation, ContainerMutation::Restart) {
            let started_at = text(&state["StartedAt"]);
            let started_at = (!started_at.is_empty()
                && !started_at.starts_with("0001-01-01")
                && matches!(text(&state["Status"]), "running" | "restarting" | "paused"))
            .then_some(started_at);
            self.events.notify_restarting(id, started_at);
        }
        let action = operation.verb();
        let query = if matches!(operation, ContainerMutation::Stop) {
            "?t=10"
        } else {
            ""
        };
        let route = format!("/containers/{}/{action}{query}", encode_id(id));
        let reply = self.write_request(Method::POST, &route).await?;
        match reply.status {
            StatusCode::NOT_FOUND => {
                return Err(Error::http(StatusCode::NOT_FOUND, CONTAINER_MISSING));
            }
            StatusCode::OK | StatusCode::NO_CONTENT | StatusCode::NOT_MODIFIED => {}
            status => {
                return Err(Error::message(format!(
                    "容器{action}失败（HTTP {}）",
                    status.as_u16()
                )));
            }
        }
        let after = self.inspect_for_mutation(id).await?;
        if text(&after.value["Id"]) != id {
            return Err(Error::message("容器详情与请求 ID 不匹配"));
        }
        if agent
            && after.value["State"]["Running"].as_bool()
                != Some(operation != ContainerMutation::Stop)
        {
            return Err(Error::message("容器启停状态尚未确认"));
        }
        let mut container = views::container(&after.value, &after.body, self.self_id())?;
        container.remove_blocked_reason = "";
        Ok(MutationReply::Updated(Box::new(container)))
    }

    async fn delete_stopped(&self, id: &str, verify: bool) -> Result<MutationReply> {
        let query = if verify { "?force=false&v=false" } else { "" };
        let reply = self
            .write_request(
                Method::DELETE,
                &format!("/containers/{}{query}", encode_id(id)),
            )
            .await?;
        match reply.status {
            StatusCode::OK | StatusCode::NO_CONTENT => {
                if verify && self.inspect_container(id).await?.is_some() {
                    return Err(Error::message("容器删除结果尚未确认"));
                }
                if let Some(firewall) = &self.firewall {
                    let _ = firewall.reconcile(Duration::from_secs(5)).await;
                }
                Ok(MutationReply::Removed)
            }
            StatusCode::NOT_FOUND => Err(Error::http(StatusCode::NOT_FOUND, CONTAINER_MISSING)),
            StatusCode::CONFLICT => Err(Error::http(StatusCode::CONFLICT, CONTAINER_RUNNING)),
            status => Err(Error::message(format!(
                "容器删除失败（HTTP {}）：{}",
                status.as_u16(),
                image_mutations::engine_message(&reply.value, "未知错误")
            ))),
        }
    }

    pub(super) async fn inspect_for_mutation(&self, id: &str) -> Result<Response> {
        let reply = self
            .write_request(Method::GET, &format!("/containers/{}/json", encode_id(id)))
            .await?;
        if reply.status == StatusCode::NOT_FOUND {
            return Err(Error::http(StatusCode::NOT_FOUND, CONTAINER_MISSING));
        }
        if !reply.status.is_success() {
            return Err(Error::message(format!(
                "获取容器详情失败（HTTP {}）",
                reply.status.as_u16()
            )));
        }
        Ok(reply)
    }

    pub(super) async fn write_request(&self, method: Method, route: &str) -> Result<Response> {
        timeout(
            ACTION_TIMEOUT,
            self.engine.json_request(method, route, MAX_JSON),
        )
        .await
        .map_err(|_| Error::message("Docker 请求超时"))?
    }
}

fn check_stopped(state: &serde_json::Value) -> Result<()> {
    let status = text(&state["Status"]);
    if matches!(status, "running" | "paused" | "restarting")
        || ["Running", "Paused", "Restarting"]
            .iter()
            .any(|key| state[key] == true)
    {
        return Err(Error::http(StatusCode::CONFLICT, CONTAINER_RUNNING));
    }
    if !matches!(status, "created" | "exited" | "dead") {
        return Err(Error::http(
            StatusCode::CONFLICT,
            "容器未处于可删除的停止状态",
        ));
    }
    Ok(())
}
