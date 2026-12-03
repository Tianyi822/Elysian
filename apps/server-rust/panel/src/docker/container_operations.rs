use super::{
    Docker, Error,
    container_mutations::{Mutations, history},
    valid_web_id,
};
use crate::task_records::{self, Identity, Reference, Resolution, State, hex_id};
use serde::{Deserialize, Serialize};
use serde_json::{
    Value,
    value::{RawValue, to_raw_value},
};
use std::{fs::DirBuilder, io, os::unix::fs::DirBuilderExt, sync::Arc};
use time::{OffsetDateTime, format_description::well_known::Rfc3339};
use tokio_util::sync::CancellationToken;

pub(crate) const DOMAIN: &str = history::DOMAIN;

#[derive(Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Task {
    #[serde(flatten)]
    pub(super) identity: Identity,
    pub(crate) state: State,
    pub(crate) stage: String,
    pub(crate) updated_at: String,
    #[serde(default)]
    cancel_requested: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) result: Option<Box<RawValue>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) recreate: Option<Box<RawValue>>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub(super) exec_id: String,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    exec_observed_running: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) observation: Option<ExecObservation>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub(crate) message: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub(crate) error_code: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(super) attempted_volumes: Vec<String>,
}

impl Task {
    pub(super) fn accepted(identity: Identity) -> Self {
        Self {
            identity,
            state: State::Running,
            stage: "accepted".into(),
            updated_at: now(),
            cancel_requested: false,
            result: None,
            recreate: None,
            exec_id: String::new(),
            exec_observed_running: false,
            observation: None,
            message: String::new(),
            error_code: String::new(),
            attempted_volumes: Vec::new(),
        }
    }

    pub(crate) fn reference(&self) -> Reference {
        self.identity.reference(DOMAIN)
    }

    pub(crate) fn public(mut self) -> Self {
        self.attempted_volumes.clear();
        self
    }
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ExecObservation {
    task_id: String,
    request_id: String,
    target: String,
    digest: String,
    exec_id: String,
    pub(crate) exit_code: i32,
    observed_at: String,
    #[serde(default)]
    output_recovered: bool,
}

impl ExecObservation {
    pub(super) fn matches(&self, identity: &Identity, exec_id: &str) -> bool {
        !exec_id.is_empty()
            && self.exec_id == exec_id
            && self.task_id == identity.id
            && self.request_id == identity.request_id
            && self.target == identity.target
            && self.digest == identity.digest
            && (0..=255).contains(&self.exit_code)
            && !self.observed_at.is_empty()
            && !self.output_recovered
    }
}

pub(crate) enum OperationKind {
    Update,
    Rebuild,
    Exec,
    CreateService,
}

pub(super) fn target_name(target: &str) -> Option<&str> {
    target
        .strip_prefix("name:")
        .filter(|name| name.len() <= 64 && valid_web_id(name))
}

fn now() -> String {
    OffsetDateTime::now_utc()
        .format(&Rfc3339)
        .expect("valid current UTC time")
}

fn record_path(store: &Mutations, identity: &Identity) -> std::path::PathBuf {
    store.operations.join(format!("{}.json", identity.id))
}

fn lookup(
    store: &Mutations,
    active: &std::collections::HashSet<String>,
    reference: &Reference,
) -> io::Result<Option<(task_records::Document, Identity)>> {
    if reference.domain != DOMAIN
        || !hex_id(&reference.request_id)
        || !(hex_id(&reference.target) || target_name(&reference.target).is_some())
        || !hex_id(&reference.digest)
        || reference.id != task_records::id_for_request(DOMAIN, &reference.request_id)
    {
        return Err(io::Error::other("容器操作请求身份无效"));
    }
    let mut found = None;
    history::visit(
        &store.operations,
        active,
        &store.identities,
        |document, identity, _| {
            if identity.id == reference.id {
                if !identity.matches(reference) {
                    return Err(io::Error::other("requestId已用于其他容器操作"));
                }
                found = Some((document, identity));
            }
            Ok(())
        },
    )?;
    Ok(found)
}

fn save(store: &Mutations, task: &Task) -> io::Result<()> {
    DirBuilder::new()
        .mode(0o700)
        .recursive(true)
        .create(&store.operations)?;
    task_records::write(
        &record_path(store, &task.identity),
        &serde_json::to_vec(task)?,
    )
}

pub(super) struct Active {
    pub(super) store: Arc<Mutations>,
    pub(super) id: String,
    pub(super) cancel: CancellationToken,
}

pub(crate) fn bind_task(expected: Reference, task: &Reference) -> Option<Reference> {
    let optional = |recorded: &str, exact: &str| recorded.is_empty() || recorded == exact;
    (task.domain == DOMAIN
        && optional(&task.id, &expected.id)
        && optional(&task.digest, &expected.digest)
        && optional(&task.target, &expected.target)
        && task.request_id == expected.request_id)
        .then_some(expected)
}

impl Drop for Active {
    fn drop(&mut self) {
        let mut history = self.store.history.lock().unwrap();
        self.store.cancellations.lock().unwrap().remove(&self.id);
        history.remove(&self.id);
    }
}

impl Mutations {
    pub(super) fn container_operation(&self, reference: &Reference) -> io::Result<Option<Task>> {
        let active = self.history.lock().unwrap();
        lookup(self, &active, reference)?
            .map(|(document, _)| document.decode())
            .transpose()
    }

    pub(super) fn accept_operation(self: Arc<Self>, task: &Task) -> io::Result<Active> {
        let cancel = CancellationToken::new();
        {
            let closed = self.closed.lock().unwrap();
            if *closed {
                return Err(io::Error::other("容器操作服务已停止"));
            }
            let mut active = self.history.lock().unwrap();
            if lookup(&self, &active, &task.reference())?.is_some() {
                return Err(io::Error::other("容器操作任务已经存在"));
            }
            save(&self, task)?;
            self.identities
                .lock()
                .unwrap()
                .insert(task.identity.id.clone(), task.identity.clone());
            active.insert(task.identity.id.clone());
            self.cancellations
                .lock()
                .unwrap()
                .insert(task.identity.id.clone(), cancel.clone());
        }
        Ok(Active {
            store: self,
            id: task.identity.id.clone(),
            cancel,
        })
    }

    pub(super) fn persist_operation(&self, task: &mut Task) -> io::Result<()> {
        let active = self.history.lock().unwrap();
        if !active.contains(&task.identity.id) {
            return Err(io::Error::other("容器操作任务已结束"));
        }
        let (document, _) = lookup(self, &active, &task.reference())?
            .ok_or_else(|| io::Error::other("容器操作任务不存在"))?;
        task.updated_at = now();
        task.cancel_requested = document.decode::<Task>()?.cancel_requested;
        save(self, task)
    }

    pub(super) async fn persist_agent_operation(self: &Arc<Self>, task: &Task) -> io::Result<()> {
        let (store, mut task) = (self.clone(), task.clone());
        access(move || store.persist_operation(&mut task)).await
    }
}

impl Docker {
    pub(super) fn operation_store(&self) -> io::Result<&Arc<Mutations>> {
        self.service()
            .and_then(|service| service.mutations.as_ref())
            .ok_or_else(|| io::Error::other("容器操作任务服务未就绪"))
    }

    pub(crate) fn observe_container_operation(
        &self,
        reference: &Reference,
    ) -> io::Result<Option<Task>> {
        let mut reference = reference.clone();
        if reference.id.is_empty() {
            reference.id = task_records::id_for_request(DOMAIN, &reference.request_id);
        }
        self.operation_store()?.container_operation(&reference)
    }

    pub(crate) fn cancel_container_operation(&self, reference: &Reference) -> io::Result<()> {
        let store = self.operation_store()?;
        let active = store.history.lock().unwrap();
        let Some((mut document, _)) = lookup(store, &active, reference)? else {
            return Err(io::Error::other("容器操作任务不存在"));
        };
        #[derive(Deserialize)]
        struct Evidence {
            resolution: Option<Box<RawValue>>,
        }
        if document.decode::<Evidence>()?.resolution.is_none() {
            document.patch([
                ("cancelRequested", Value::Bool(true)),
                ("updatedAt", Value::String(now())),
            ])?;
            if let Some(cancel) = store.cancellations.lock().unwrap().get(&reference.id) {
                cancel.cancel();
            }
        }
        Ok(())
    }

    pub(crate) fn seal_container_operation(
        &self,
        reference: &Reference,
        cancel: &CancellationToken,
    ) -> io::Result<Reference> {
        let store = self.operation_store()?;
        let name = target_name(&reference.target);
        let _container = store
            .reserve(name.unwrap_or(&reference.target))
            .map_err(io::Error::other)?;
        let active = store.history.lock().unwrap();
        if cancel.is_cancelled() || active.contains(&reference.id) {
            return Err(io::Error::other("原容器操作尚未结束"));
        }
        if let Some((_, identity)) = lookup(store, &active, reference)? {
            return Ok(identity.reference(DOMAIN));
        }
        if history::blocks(
            &store.operations,
            &active,
            &store.identities,
            name.map_or(&reference.target, |_| ""),
            name.unwrap_or_default(),
        )? {
            return Err(io::Error::other("目标仍有待核实的容器操作"));
        }
        let identity = Identity {
            id: reference.id.clone(),
            request_id: reference.request_id.clone(),
            target: reference.target.clone(),
            digest: reference.digest.clone(),
        };
        let mut task = Task::accepted(identity);
        task.state = State::Failed;
        task.stage = "not-accepted".into();
        task.error_code = "docker-operation-not-accepted".into();
        task.message =
            "已核实原提交未被受理、业务变更未执行；原请求已封存，请修正参数后使用新的请求编号"
                .into();
        save(store, &task)?;
        store
            .identities
            .lock()
            .unwrap()
            .insert(task.identity.id.clone(), task.identity.clone());
        Ok(task.reference())
    }

    pub(crate) fn resolve_container_operation(
        &self,
        resolution: Resolution,
        kind: OperationKind,
    ) -> io::Result<()> {
        let reference = Reference {
            domain: DOMAIN.into(),
            id: resolution.task_id.clone(),
            request_id: resolution.request_id.clone(),
            target: resolution.target.clone(),
            digest: resolution.digest.clone(),
        };
        let stopped_exec = if matches!(kind, OperationKind::Exec) {
            let store = self.operation_store()?;
            let task: Task = {
                let active = store.history.lock().unwrap();
                let (document, identity) = lookup(store, &active, &reference)?
                    .ok_or_else(|| io::Error::other("容器操作任务不存在"))?;
                let evidence = document.decode::<Evidence>()?;
                if !resolution.matches(&identity)
                    || active.contains(&identity.id)
                    || evidence.recreate.is_some()
                {
                    return Err(io::Error::other("无法核实容器命令任务身份及结束状态"));
                }
                if let Some(previous) = evidence.resolution {
                    return if previous == resolution {
                        Ok(())
                    } else {
                        Err(io::Error::other("容器操作已有不同核实决定"))
                    };
                }
                document.decode()?
            };
            if !task.exec_id.is_empty() {
                let service = self
                    .service()
                    .ok_or_else(|| io::Error::other("Docker 服务未就绪"))?;
                let status = tokio::runtime::Handle::try_current()
                    .map_err(io::Error::other)?
                    .block_on(service.agent_exec_status(&reference.target, &task.exec_id))
                    .map_err(io::Error::other)?;
                if !status.is_some_and(|status| !status.running) {
                    return Err(io::Error::other("容器命令仍在运行或身份无法确认"));
                }
            }
            task.exec_id
        } else {
            String::new()
        };
        let store = self.operation_store()?;
        let active = store.history.lock().unwrap();
        let Some((mut document, identity)) = lookup(store, &active, &reference)? else {
            return Err(io::Error::other("容器操作任务不存在"));
        };
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Evidence {
            resolution: Option<Resolution>,
            exec_id: Option<String>,
            recreate: Option<Box<RawValue>>,
            stage: String,
        }
        let evidence = document.decode::<Evidence>()?;
        if !resolution.matches(&identity)
            || active.contains(&identity.id)
            || evidence.exec_id.as_deref().unwrap_or_default() != stopped_exec
            || match kind {
                OperationKind::Rebuild => {
                    evidence.recreate.is_none() && evidence.stage != "not-accepted"
                }
                OperationKind::CreateService => {
                    evidence.recreate.is_some() || target_name(&reference.target).is_none()
                }
                OperationKind::Exec | OperationKind::Update => {
                    evidence.recreate.is_some() || !hex_id(&reference.target)
                }
            }
        {
            return Err(io::Error::other("无法核实容器操作任务身份及结束状态"));
        }
        match evidence.resolution {
            Some(previous) if previous == resolution => Ok(()),
            Some(_) => Err(io::Error::other("容器操作已有不同核实决定")),
            None => document.patch([("resolution", resolution)]),
        }
    }

    pub(crate) fn observe_container_exec(&self, task: Task) -> io::Result<Task> {
        if task.state != State::Unknown || task.exec_id.is_empty() || task.observation.is_some() {
            return Ok(task);
        }
        #[derive(Deserialize)]
        struct Evidence {
            resolution: Option<Resolution>,
        }
        let store = self.operation_store()?;
        let reference = task.reference();
        {
            let active = store.history.lock().unwrap();
            let Some((document, _)) = lookup(store, &active, &reference)? else {
                return Ok(task);
            };
            if active.contains(&reference.id) || document.decode::<Evidence>()?.resolution.is_some()
            {
                return Ok(task);
            }
        }
        let service = self
            .service()
            .ok_or_else(|| io::Error::other("Docker 服务未就绪"))?;
        let Some(status) = tokio::runtime::Handle::try_current()
            .map_err(io::Error::other)?
            .block_on(service.agent_exec_status(&reference.target, &task.exec_id))
            .map_err(io::Error::other)?
        else {
            return Ok(task);
        };
        let active = store.history.lock().unwrap();
        let Some((mut document, _)) = lookup(store, &active, &reference)? else {
            return Ok(task);
        };
        let mut current: Task = document.decode()?;
        if active.contains(&reference.id)
            || current.state != State::Unknown
            || current.exec_id != task.exec_id
            || current.observation.is_some()
            || document.decode::<Evidence>()?.resolution.is_some()
        {
            return Ok(current);
        }
        if status.running {
            if !current.exec_observed_running {
                document.patch([("execObservedRunning", true)])?;
                current.exec_observed_running = true;
            }
        } else if current.exec_observed_running
            && let Some(exit_code) = status.exit_code.filter(|code| (0..=255).contains(code))
        {
            let observation = ExecObservation {
                task_id: reference.id,
                request_id: reference.request_id,
                target: reference.target,
                digest: reference.digest,
                exec_id: task.exec_id,
                exit_code,
                observed_at: now(),
                output_recovered: false,
            };
            document.patch([("observation", to_raw_value(&observation)?)])?;
            current.observation = Some(observation);
        }
        Ok(current)
    }
}

pub(super) async fn access<T: Send + 'static>(
    action: impl FnOnce() -> io::Result<T> + Send + 'static,
) -> io::Result<T> {
    tokio::task::spawn_blocking(action)
        .await
        .map_err(io::Error::other)?
}

pub(super) fn rejected(error: impl ToString) -> Error {
    Error::rejected(error.to_string())
}
