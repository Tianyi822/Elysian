use super::{
    Docker, ENGINE_TIMEOUT, Error, HEALTH_WAIT, MARKER, Plan, Result, Scope, Service, Source,
    disabled_policy, fingerprint, hex_id,
    ledger::{Record, Task, now, operation_id},
    spec::Spec,
    text,
};
use crate::{
    docker::{container_mutations::Mutations, container_operations::DOMAIN, query, views},
    maintenance::Permit,
    task_records::{Identity, Reference, State},
};
use axum::{
    body::Bytes,
    http::{Method, StatusCode},
};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use std::{future::Future, sync::Arc};
use tokio::{
    sync::oneshot,
    time::{Instant, sleep, timeout},
};
use tokio_util::sync::CancellationToken;

const OK: StatusCode = StatusCode::OK;
const NO_CONTENT: StatusCode = StatusCode::NO_CONTENT;
const NOT_MODIFIED: StatusCode = StatusCode::NOT_MODIFIED;
const NOT_FOUND: StatusCode = StatusCode::NOT_FOUND;

#[derive(Default, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields, rename_all = "camelCase")]
pub(crate) struct Submission {
    #[serde(deserialize_with = "super::null_default")]
    pub(crate) id: String,
    #[serde(deserialize_with = "super::null_default")]
    pub(super) plan_id: String,
    #[serde(deserialize_with = "super::null_default")]
    pub(super) revision: String,
    #[serde(deserialize_with = "super::null_default")]
    pub(crate) request_id: String,
}

impl Submission {
    pub(crate) fn parse(raw: &str) -> std::result::Result<Self, &'static str> {
        let input: Self = serde_json::from_str(raw).map_err(|_| "重建参数无效")?;
        if [
            &input.id,
            &input.plan_id,
            &input.revision,
            &input.request_id,
        ]
        .into_iter()
        .all(|id| hex_id(id))
        {
            Ok(input)
        } else {
            Err("重建参数或运行身份无效")
        }
    }

    pub(crate) fn reference(&self) -> Reference {
        Identity {
            id: operation_id(&self.request_id),
            request_id: self.request_id.clone(),
            target: self.id.clone(),
            digest: self.digest(),
        }
        .reference(DOMAIN)
    }

    fn digest(&self) -> String {
        #[derive(Serialize)]
        struct Identity<'a> {
            operation: &'static str,
            input: &'a Submission,
        }
        let raw = serde_json::to_vec(&Identity {
            operation: "recreate/v1",
            input: self,
        })
        .expect("container rebuild identity is serializable");
        format!("{:x}", Sha256::digest(raw))
    }
}

impl Docker {
    pub(crate) async fn submit_recreate(
        &self,
        submission: Submission,
        session: &str,
        permit: Option<Permit>,
    ) -> Result<Task> {
        self.submit_scoped_recreate(submission, Scope::Web(session), permit, async { Ok(()) })
            .await
    }

    pub(crate) async fn submit_agent_recreate(
        &self,
        submission: Submission,
        run: &str,
        permit: Option<Permit>,
        verify: impl Future<Output = Result<()>> + Send + 'static,
    ) -> Result<Task> {
        self.submit_scoped_recreate(submission, Scope::Agent(run), permit, verify)
            .await
    }

    async fn submit_scoped_recreate(
        &self,
        submission: Submission,
        scope: Scope<'_>,
        permit: Option<Permit>,
        verify: impl Future<Output = Result<()>> + Send + 'static,
    ) -> Result<Task> {
        if !hex_id(&submission.request_id) {
            return Err(Error::invalid_request("重建请求 ID 无效"));
        }
        if !hex_id(&submission.id) {
            return Err(Error::invalid_request("容器 ID 无效，须使用完整 ID"));
        }
        let scope = scope.digest();
        let (send, accepted) = oneshot::channel();
        let docker = self.clone();
        let _worker = self.start_mutation(permit, async move {
            let service = docker.service().expect("Docker readiness is fixed");
            let mut send = Some(send);
            let result = service
                .admit_recreate(submission, scope, verify, &mut send)
                .await;
            if let Some(send) = send {
                let _ = send.send(result);
            }
        })?;
        accepted
            .await
            .map_err(|_| Error::message("容器重建任务执行失败"))?
            .map(Task::public)
    }
}

impl Service {
    async fn admit_recreate(
        &self,
        submission: Submission,
        scope: [u8; 32],
        verify: impl Future<Output = Result<()>>,
        accepted: &mut Option<oneshot::Sender<Result<Task>>>,
    ) -> Result<Task> {
        let store = self.recreate_history()?;
        let admission = store.recreate_admission.lock().await;
        let task_id = operation_id(&submission.request_id);
        let digest = submission.digest();
        if let Some(prior) = store.prior(&task_id, &submission.id, &digest).await? {
            return Ok(prior);
        }
        if self.stop.is_cancelled() {
            return Err(Error::http(
                StatusCode::SERVICE_UNAVAILABLE,
                "容器操作服务已停止",
            ));
        }
        let plan = self.recreate_plans.lookup(&submission, scope)?;
        let _target = store.reserve(&submission.id)?;
        let (source, spec) = self.revalidate(&plan).await?;
        let record = Record {
            name: source.name().into(),
            candidate_name: format!("ely-recreate-{}", &plan.preview.plan_id[..24]),
            candidate_id: String::new(),
            backup_name: format!("ely-backup-{}", &plan.preview.plan_id[..24]),
            running: source.running(),
            image_id: text(&spec.body["Image"]).into(),
            restart_policy: source.policy(),
            changes: plan.preview.changes.clone(),
            observation: None,
        };
        let _name = store.reserve(&record.name)?;
        let _candidate_name = store.reserve(&record.candidate_name)?;
        let _backup_name = store.reserve(&record.backup_name)?;
        let _database = store.reserve_database(&submission.id, &record.name)?;
        store.verify(&submission.id, &record.name).await?;
        store.verify("", &record.candidate_name).await?;
        store.verify("", &record.backup_name).await?;
        verify.await?;
        if Instant::now() >= plan.expires {
            return Err(Error::http(
                StatusCode::CONFLICT,
                "预览无效或已过期，请重新预览",
            ));
        }
        let task = Task {
            id: task_id.clone(),
            request_id: submission.request_id,
            target: submission.id,
            digest,
            state: State::Running,
            stage: "accepted".into(),
            updated_at: now(),
            recreate: record,
            message: String::new(),
            error_code: String::new(),
            extra: Map::from_iter([("cancelRequested".to_owned(), Value::Bool(false))]),
        };
        let active = store.record_recreate(&task).await?;
        self.recreate_plans.remove(&submission.plan_id);
        if let Some(send) = accepted.take() {
            let _ = send.send(Ok(task.clone()));
        }
        drop(admission);
        let mut worker = Worker {
            task,
            service: self,
            store,
            cancel: &active.cancel,
        };
        let result = worker.execute(&plan).await;
        worker.finish(result).await;
        Ok(worker.task)
    }

    async fn revalidate(&self, plan: &Plan) -> Result<(Source, Spec)> {
        let source = self.recreate_source(&plan.preview.id).await?;
        if source.fingerprint() != plan.source {
            return Err(Error::http(
                StatusCode::CONFLICT,
                "容器配置已经变更，请重新预览",
            ));
        }
        let reason = source.blocked(self);
        if !reason.is_empty() {
            return Err(Error::invalid_request(reason));
        }
        let spec = self
            .build_recreate(&source, &plan.patch, plan.allow_sensitive)
            .await?;
        if fingerprint(&spec.body) != plan.create {
            return Err(Error::http(
                StatusCode::CONFLICT,
                "容器配置已经变更，请重新预览",
            ));
        }
        Ok((source, spec))
    }

    pub(crate) async fn observe_recreate(&self, request: &str) -> Result<Task> {
        if !hex_id(request) {
            return Err(Error::invalid_request("重建请求 ID 无效"));
        }
        let store = self.recreate_history()?;
        let task = store
            .recreate_task(operation_id(request))
            .await?
            .ok_or_else(|| Error::http(NOT_FOUND, "重建任务不存在"))?;
        if task.state != State::Unknown
            || task.recreate.observation.is_some()
            || task
                .extra
                .get("resolution")
                .is_some_and(|resolution| !resolution.is_null())
            || !hex_id(&task.recreate.candidate_id)
        {
            return Ok(task.public());
        }
        let record = &task.recreate;
        let Ok(old) = self.recreate_source(&task.target).await else {
            return Ok(task.public());
        };
        let state = match task.stage.as_str() {
            "recreate-committing" | "recreate-verifying"
                if old.name() == record.backup_name
                    && !old.running()
                    && old.policy()["Name"] == "no" =>
            {
                match self.recreate_source(&record.candidate_id).await {
                    Ok(candidate) if final_candidate(&candidate, record, &task.request_id) => self
                        .transfer_firewall(&old, &candidate)
                        .await
                        .ok()
                        .map(|()| State::Succeeded),
                    _ => None,
                }
            }
            "recreate-rolling-back" if original_restored(&old, record) => {
                if self.candidate_absent(&record.candidate_id).await {
                    Some(State::Failed)
                } else {
                    None
                }
            }
            _ => None,
        };
        match state {
            Some(state) => store
                .add_recreate_observation(task, state)
                .await
                .map(Task::public),
            None => Ok(task.public()),
        }
    }

    async fn transfer_firewall(&self, old: &Source, next: &Source) -> std::io::Result<()> {
        let Some(firewall) = &self.firewall else {
            return Ok(());
        };
        let old_id = text(&old.raw()["Id"]);
        let next_id = text(&next.raw()["Id"]);
        let mut previous = crate::docker::published_ports::inspect(old_id, old.raw(), true)?;
        for binding in &mut previous {
            binding.container_id = next_id.to_owned();
        }
        let mut unchanged = crate::docker::published_ports::inspect(next_id, next.raw(), true)?;
        unchanged.retain(|binding| previous.contains(binding));
        firewall.transfer(old_id, next_id, &unchanged).await
    }

    async fn candidate_absent(&self, candidate: &str) -> bool {
        self.recreate_read(&format!("/containers/{candidate}/json"))
            .await
            .is_ok_and(|response| response.status == NOT_FOUND)
    }
}

enum Failure {
    Rejected(String),
    RolledBack(&'static str),
    Unknown,
}

enum DockerWrite {
    Rejected(StatusCode),
    Unknown,
}

impl From<DockerWrite> for Failure {
    fn from(_: DockerWrite) -> Self {
        Self::Unknown
    }
}

struct Worker<'a> {
    service: &'a Service,
    store: &'a Arc<Mutations>,
    cancel: &'a CancellationToken,
    task: Task,
}

impl Worker<'_> {
    async fn stage(&mut self, stage: &str) -> std::result::Result<(), Failure> {
        self.task.stage = stage.into();
        self.task.updated_at = now();
        self.store
            .update_recreate(&self.task)
            .await
            .map_err(|_| Failure::Unknown)
    }

    async fn finish(&mut self, result: std::result::Result<Value, Failure>) {
        match result {
            Ok(result) => {
                self.task.state = State::Succeeded;
                self.task.stage = "completed".into();
                self.task.extra.insert("result".into(), result);
            }
            Err(error) => match error {
                Failure::Rejected(message) => {
                    self.task.state = State::Failed;
                    self.task.stage = "preflight-rejected".into();
                    self.task.error_code = "docker-operation-rejected".into();
                    self.task.message = message;
                }
                Failure::RolledBack(reason) => {
                    self.task.state = State::Failed;
                    self.task.error_code = "docker-recreate-rolled-back".into();
                    self.task.message = format!("{reason}，已恢复原容器");
                }
                Failure::Unknown => {
                    self.task.state = State::Unknown;
                    self.task.error_code = "docker-container-operation-unknown".into();
                    self.task.message = "容器操作结果未确认，请核实实际状态，禁止自动重试".into();
                }
            },
        }
        self.task.updated_at = now();
        if let Err(error) = self.store.update_recreate(&self.task).await {
            // The last persisted stage stays protected. The next reader marks it interrupted.
            eprintln!("无法保存容器重建结果：{error}");
        }
    }

    async fn execute(&mut self, plan: &Plan) -> std::result::Result<Value, Failure> {
        self.stage("dispatched").await?;
        if self.cancel.is_cancelled() {
            return Err(Failure::Rejected("容器重建已取消".into()));
        }
        if self.service.stop.is_cancelled() {
            return Err(Failure::Rejected("容器操作服务已停止".into()));
        }
        let (source, spec) = self
            .service
            .revalidate(plan)
            .await
            .map_err(|error| Failure::Rejected(error.to_string()))?;
        if self.cancel.is_cancelled() {
            return Err(Failure::Rejected("容器重建已取消".into()));
        }
        let candidate = self.create_candidate(&source, &spec, plan).await?;
        let _candidate = self
            .store
            .reserve(&candidate)
            .map_err(|_| Failure::Unknown)?;
        let old = self
            .service
            .recreate_source(&self.task.target)
            .await
            .map_err(|_| Failure::Unknown)?;
        if old.fingerprint() != source.fingerprint() {
            self.delete_candidate(&candidate).await?;
            return Err(Failure::Rejected("容器配置已经变更，请重新预览".into()));
        }
        if self.cancel.is_cancelled() {
            self.delete_candidate(&candidate).await?;
            return Err(Failure::RolledBack("容器重建已取消"));
        }
        self.stage("recreate-switching").await?;
        if let Err(error) = self.switch(&candidate).await {
            return match error {
                DockerWrite::Rejected(_) => self.rollback("Docker 拒绝切换容器").await,
                DockerWrite::Unknown => Err(Failure::Unknown),
            };
        }
        self.stage("recreate-verifying").await?;
        let healthy = self.await_health(&candidate).await?;
        if self.cancel.is_cancelled() {
            return self.rollback("容器重建已取消").await;
        }
        if !healthy {
            return self.rollback("新容器未通过启动或健康核验").await;
        }
        self.stage("recreate-committing").await?;
        if let Err(error) = self
            .policy(&candidate, self.task.recreate.restart_policy.clone())
            .await
        {
            return match error {
                DockerWrite::Rejected(_) => self.rollback("新容器重启策略未能设置").await,
                DockerWrite::Unknown => Err(Failure::Unknown),
            };
        }

        let (old, next) = tokio::join!(
            self.service.recreate_source(&self.task.target),
            self.service.recreate_source(&candidate)
        );
        let (old, next) = (
            old.map_err(|_| Failure::Unknown)?,
            next.map_err(|_| Failure::Unknown)?,
        );
        let record = &self.task.recreate;
        if old.name() != record.backup_name
            || old.running()
            || old.policy()["Name"] != "no"
            || !candidate_identity(&next, record, &self.task.request_id)
        {
            return Err(Failure::Unknown);
        }
        if record.running && !next.healthy() {
            return self.rollback("新容器健康状态未通过最终核验").await;
        }
        if !final_candidate(&next, record, &self.task.request_id) {
            return Err(Failure::Unknown);
        }
        self.service
            .transfer_firewall(&source, &next)
            .await
            .map_err(|_| Failure::Unknown)?;
        Ok(json!({
            "originalId": self.task.target, "containerId": candidate, "backupName": record.backup_name,
            "running": next.running(), "changes": record.changes,
        }))
    }

    async fn create_candidate(
        &mut self,
        source: &Source,
        spec: &Spec,
        plan: &Plan,
    ) -> std::result::Result<String, Failure> {
        let mut body = spec.body.clone();
        body["HostConfig"]["RestartPolicy"] = disabled_policy();
        let mut labels = source.labels().as_object().cloned().unwrap_or_default();
        labels.insert(MARKER.into(), json!(self.task.request_id));
        body["Labels"] = labels.into();
        self.stage("recreate-creating").await?;
        let params = query(&[("name", &self.task.recreate.candidate_name)]);
        let reply = match self
            .write(
                Method::POST,
                &format!("/containers/create?{params}"),
                Some(body),
                &[StatusCode::CREATED],
            )
            .await
        {
            Ok(reply) => reply,
            Err(DockerWrite::Rejected(status)) if status.is_client_error() => {
                return Err(Failure::Rejected(
                    "Docker 拒绝创建候选容器，原容器保持原状".into(),
                ));
            }
            Err(_) => return Err(Failure::Unknown),
        };
        let response: Value = serde_json::from_slice(&reply).map_err(|_| Failure::Unknown)?;
        let id = text(&response["Id"]);
        if !hex_id(id) || id == self.task.target {
            return Err(Failure::Unknown);
        }
        self.task.recreate.candidate_id = id.to_owned();
        self.stage("recreate-candidate").await?;
        let next = self
            .service
            .recreate_source(id)
            .await
            .map_err(|_| Failure::Unknown)?;
        if next.name() != self.task.recreate.candidate_name
            || next.running()
            || next.labels()[MARKER] != self.task.request_id
        {
            return Err(Failure::Unknown);
        }
        if !spec.matches(source, &next, &plan.patch)
            || views::object_id(next.image()) != views::object_id(&self.task.recreate.image_id)
            || !same_policy(&next.policy(), &disabled_policy())
        {
            self.delete_candidate(id).await?;
            return Err(Failure::Rejected(
                "候选容器配置核对失败，原容器保持原状".into(),
            ));
        }
        Ok(id.to_owned())
    }

    async fn switch(&self, candidate: &str) -> std::result::Result<(), DockerWrite> {
        let original = &self.task.target;
        let record = &self.task.recreate;
        self.policy(original, disabled_policy()).await?;
        if record.running {
            self.action(original, "stop", &[NO_CONTENT, NOT_MODIFIED])
                .await?;
        }
        self.rename(original, &record.backup_name).await?;
        self.rename(candidate, &record.name).await?;
        if record.running {
            self.action(candidate, "start", &[NO_CONTENT, NOT_MODIFIED])
                .await?;
        }
        Ok(())
    }

    async fn await_health(&self, candidate: &str) -> std::result::Result<bool, Failure> {
        let end = Instant::now() + HEALTH_WAIT;
        let record = &self.task.recreate;
        loop {
            let next = self
                .service
                .recreate_source(candidate)
                .await
                .map_err(|_| Failure::Unknown)?;
            if !candidate_identity(&next, record, &self.task.request_id) {
                return Err(Failure::Unknown);
            }
            if next.running() == record.running && (!record.running || next.healthy()) {
                return Ok(true);
            }
            if (record.running && !next.running())
                || next.health() == "unhealthy"
                || Instant::now() >= end
            {
                return Ok(false);
            }
            tokio::select! {
                _ = self.cancel.cancelled() => return Ok(false),
                _ = sleep(std::time::Duration::from_secs(1)) => {}
            }
        }
    }

    async fn rollback(&mut self, reason: &'static str) -> std::result::Result<Value, Failure> {
        self.stage("recreate-rolling-back").await?;
        let original = &self.task.target;
        let record = &self.task.recreate;
        let candidate = &record.candidate_id;
        let (old, next) = tokio::join!(
            self.service.recreate_source(original),
            self.service.recreate_source(candidate)
        );
        let (old, next) = (
            old.map_err(|_| Failure::Unknown)?,
            next.map_err(|_| Failure::Unknown)?,
        );
        if (old.name() != record.name && old.name() != record.backup_name)
            || (next.name() != record.name && next.name() != record.candidate_name)
            || next.labels()[MARKER] != self.task.request_id
        {
            return Err(Failure::Unknown);
        }
        self.policy(candidate, disabled_policy()).await?;
        if next.running() {
            self.action(candidate, "stop", &[NO_CONTENT, NOT_MODIFIED])
                .await?;
        }
        if next.name() == record.name {
            self.rename(candidate, &record.candidate_name).await?;
        }
        if old.name() == record.backup_name {
            self.rename(original, &record.name).await?;
        }
        self.policy(original, record.restart_policy.clone()).await?;
        if record.running && !old.running() {
            self.action(original, "start", &[NO_CONTENT, NOT_MODIFIED])
                .await?;
        }
        let restored = self
            .service
            .recreate_source(original)
            .await
            .map_err(|_| Failure::Unknown)?;
        if !original_restored(&restored, record) {
            return Err(Failure::Unknown);
        }
        self.delete_candidate(candidate).await?;
        Err(Failure::RolledBack(reason))
    }

    async fn action(
        &self,
        id: &str,
        action: &str,
        codes: &[StatusCode],
    ) -> std::result::Result<(), DockerWrite> {
        self.write(
            Method::POST,
            &format!("/containers/{id}/{action}"),
            None,
            codes,
        )
        .await
        .map(drop)
    }

    async fn rename(&self, id: &str, name: &str) -> std::result::Result<(), DockerWrite> {
        let params = query(&[("name", name)]);
        self.action(id, &format!("rename?{params}"), &[NO_CONTENT])
            .await
    }

    async fn policy(&self, id: &str, policy: Value) -> std::result::Result<(), DockerWrite> {
        self.write(
            Method::POST,
            &format!("/containers/{id}/update"),
            Some(json!({"RestartPolicy": policy})),
            &[OK],
        )
        .await
        .map(drop)
    }

    async fn delete_candidate(&self, id: &str) -> std::result::Result<(), Failure> {
        self.write(
            Method::DELETE,
            &format!("/containers/{id}"),
            None,
            &[NO_CONTENT, NOT_FOUND],
        )
        .await?;
        if !self.service.candidate_absent(id).await {
            return Err(Failure::Unknown);
        }
        Ok(())
    }

    async fn write(
        &self,
        method: Method,
        route: &str,
        value: Option<Value>,
        statuses: &[StatusCode],
    ) -> std::result::Result<Bytes, DockerWrite> {
        let body = value.map(|value| value.to_string().into());
        let (status, bytes) = timeout(
            ENGINE_TIMEOUT,
            self.service
                .engine
                .request_body(method, route, 1 << 20, body),
        )
        .await
        .map_err(|_| DockerWrite::Unknown)?
        .map_err(|_| DockerWrite::Unknown)?;
        if statuses.contains(&status) {
            Ok(bytes)
        } else if status.is_client_error() || status.is_server_error() {
            Err(DockerWrite::Rejected(status))
        } else {
            Err(DockerWrite::Unknown)
        }
    }
}

fn candidate_identity(candidate: &Source, record: &Record, request_id: &str) -> bool {
    candidate.name() == record.name
        && candidate.labels()[MARKER] == request_id
        && views::object_id(candidate.image()) == views::object_id(&record.image_id)
}

fn final_candidate(candidate: &Source, record: &Record, request_id: &str) -> bool {
    candidate_identity(candidate, record, request_id)
        && candidate.running() == record.running
        && (!record.running || candidate.healthy())
        && same_policy(&candidate.policy(), &record.restart_policy)
}

fn original_restored(original: &Source, record: &Record) -> bool {
    original.name() == record.name
        && original.running() == record.running
        && same_policy(&original.policy(), &record.restart_policy)
}

fn same_policy(left: &Value, right: &Value) -> bool {
    left["Name"] == right["Name"]
        && (left["MaximumRetryCount"] == right["MaximumRetryCount"]
            || !super::nonzero(&left["MaximumRetryCount"])
                && !super::nonzero(&right["MaximumRetryCount"]))
}
