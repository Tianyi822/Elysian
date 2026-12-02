use super::{
    super::{
        instances::version_matches,
        registry::{Logical, Record},
    },
    Admin, Engine, Error, Input, LogicalTarget, Service, Task, valid_version,
};
use crate::{
    database::ProvisionBarrier,
    task_records::{Reference, Resolution, State},
};
use elysian_go_compat::compact_json_for_go;
use serde_json::value::RawValue;
use std::io;

pub(crate) struct ProvisionObservation {
    pub(crate) reference: Reference,
    pub(crate) state: State,
    pub(crate) stage: String,
    pub(crate) effect: String,
    pub(crate) code: String,
    pub(crate) message: String,
    pub(crate) updated_at: String,
    pub(crate) receipt: Option<Box<RawValue>>,
}

impl Service {
    pub(crate) fn observe_provision(
        &self,
        reference: &Reference,
    ) -> Result<Option<ProvisionObservation>, Error> {
        let Some(task) = self
            .provision_ledger()?
            .inspect(reference)
            .map_err(ledger_error)?
        else {
            return Ok(None);
        };
        let receipt = (task.state != State::Running)
            .then(|| {
                let raw = compact_json_for_go(&serde_json::to_string(&task.public())?);
                RawValue::from_string(raw).map_err(io::Error::from)
            })
            .transpose()
            .map_err(ledger_error)?;
        Ok(Some(ProvisionObservation {
            reference: task.identity.reference(super::DOMAIN),
            state: task.state,
            stage: task.stage,
            effect: task.effect,
            code: task.error_code,
            message: task.message,
            updated_at: task.updated_at,
            receipt,
        }))
    }

    pub(crate) fn cancel_provision(&self, reference: &Reference) -> Result<(), Error> {
        self.provision_ledger()?
            .cancel(reference)
            .map_err(ledger_error)
    }

    /// Only called after the Harness has committed the verification intent
    /// for an exited submitter and synchronized that intent to its replica.
    pub(crate) async fn seal_unaccepted_provision(
        &self,
        reference: &Reference,
        arguments: &RawValue,
        cancel: &tokio_util::sync::CancellationToken,
    ) -> Result<Reference, Error> {
        let expected = validated_reference(reference, arguments)?;
        if !reference.id.is_empty() {
            return Err(Error::new(400, "该请求已有受理身份"));
        }
        let input = Input::parse(arguments).map_err(|_| Error::new(400, "部署原参数无法核实"))?;
        if !input.instance.is_empty() && !crate::task_records::hex_id(&input.instance) {
            return Err(Error::new(400, "部署原实例身份无法核实"));
        }
        let ledger = self.provision_ledger()?;
        let _submission = ledger
            .serialize_submission(&expected.id, cancel)
            .await
            .map_err(ledger_error)?;
        if cancel.is_cancelled() {
            return Err(Error::new(409, "核实已停止"));
        }
        let candidate = Task::accepted(
            input
                .identity()
                .map_err(|_| Error::new(400, "部署原请求身份无法核实"))?,
            input.instance,
            input.instance_name,
        );
        let receipt = ledger.seal(candidate).map_err(ledger_error)?;
        Ok(receipt.identity.reference(super::DOMAIN))
    }

    pub(crate) async fn reconcile_provision(
        &self,
        id: String,
        reference: &Reference,
        arguments: &RawValue,
        decision: String,
        evidence: String,
    ) -> Result<(), Error> {
        let expected = validated_reference(reference, arguments)?;
        if reference.id.is_empty() {
            return Err(Error::new(409, "须先核实异步任务的完整受理身份"));
        }
        let resolution = Resolution {
            id,
            task_id: expected.id.clone(),
            request_id: expected.request_id.clone(),
            target: expected.target.clone(),
            digest: expected.digest.clone(),
            decision,
            evidence,
            effect: String::new(),
        };
        let ledger = self.provision_ledger()?;
        let original = ledger
            .inspect(&expected)
            .map_err(ledger_error)?
            .ok_or_else(|| Error::new(404, "数据库部署任务不存在"))?;
        if resolution_saved(&original, &resolution)? {
            return Ok(());
        }
        let _guard = self
            .docker
            .guard_reconciliation(&original.instance_id, &original.instance_name)
            .await?;
        let task = ledger
            .inspect(&expected)
            .map_err(ledger_error)?
            .ok_or_else(|| Error::new(404, "数据库部署任务不存在"))?;
        if task.instance_id != original.instance_id || task.instance_name != original.instance_name
        {
            return Err(Error::new(409, "数据库部署核实期间实例已变化"));
        }
        if resolution_saved(&task, &resolution)? {
            return Ok(());
        }
        let completed = resolution.decision == "confirmed-completed";
        let effect = match task.state {
            State::Running => return Err(Error::new(409, "数据库部署仍在执行")),
            State::Succeeded if completed => "",
            State::Failed if !completed => &task.effect,
            State::Unknown => self.verify_provision_resolution(&task, completed).await?,
            _ => return Err(Error::new(409, "核实决定与原回执不一致")),
        };
        ledger
            .publish_resolution(&task, resolution, effect.into())
            .map_err(ledger_error)
    }

    async fn verify_provision_resolution(
        &self,
        task: &Task,
        completed: bool,
    ) -> Result<&'static str, Error> {
        let mut volume = "";
        let mut created = false;
        let mut redis_persisted = false;
        for write in &task.writes {
            if !write.volume.is_empty() {
                volume = &write.volume;
            }
            created |= write.stage == "create-container";
            redis_persisted |= write.stage == "redis-acl-persisted" && write.finished;
            if !write.finished {
                if write.exec_id.is_empty() || write.instance_id != task.instance_id {
                    return Err(Error::new(409, "原变更请求尚无可信结束证据"));
                }
                self.docker
                    .confirmed_exec_exit(&task.instance_id, &write.exec_id)
                    .await
                    .map_err(|_| Error::new(409, "原容器命令运行状态或身份无法确认"))?;
            }
        }

        let (engine, version, database) = target(&task.identity.target)?;
        let rows = self.registry.read().await?;
        for row in rows.iter().filter(|row| {
            row.container_id == task.instance_id
                && row.engine == engine.label()
                && version_matches(&row.version_tag, version)
        }) {
            if let Some(logical) = row.logical.iter().find(|logical| {
                logical.request_id == task.identity.request_id
                    && logical.name == database
                    && logical.users.len() == 1
            }) {
                return self
                    .verify_registered_provision(
                        task,
                        engine,
                        row,
                        logical,
                        completed,
                        (created, redis_persisted),
                    )
                    .await;
            }
        }
        if !completed
            && created
            && !task.instance_id.is_empty()
            && !volume.is_empty()
            && matches!(self.docker.inspect(&task.instance_id).await, Ok(None))
            && matches!(self.docker.volume(volume).await, Ok(None))
        {
            return Ok("no-change");
        }
        Err(Error::new(409, "没有可核实的部署结束记录"))
    }

    async fn verify_registered_provision(
        &self,
        task: &Task,
        engine: Engine,
        row: &Record,
        logical: &Logical,
        completed: bool,
        (created, redis_persisted): (bool, bool),
    ) -> Result<&'static str, Error> {
        if row.admin.password.is_empty() {
            return Err(Error::new(409, "实例管理凭据不可核验"));
        }
        let admin = Admin {
            service: self,
            engine,
            id: &task.instance_id,
            secret: &row.admin,
        };
        let user = &logical.users[0];
        let facts = admin
            .inspect(&LogicalTarget {
                database: logical.name.clone(),
                username: user.username.clone(),
                password: user.password.clone(),
            })
            .await
            .map_err(|_| Error::new(409, "无法回读实例内的部署事实"))?;
        let complete = facts.user
            && facts.password_matches
            && facts.permissions_match
            && if engine == Engine::Redis {
                redis_persisted || logical.state == "active"
            } else {
                facts.database
            };
        if completed && complete {
            if logical.state == "active" {
                return Ok("");
            }
            if logical.state == "pending" && !task.writes.is_empty() {
                self.activate(&task.instance_id, &logical.id)
                    .await
                    .map_err(|_| Error::new(500, "保存已核实的数据库登记失败"))?;
                return Ok("");
            }
        }
        if !completed && !complete && !task.writes.is_empty() {
            if facts.password_matches || created {
                return Ok("partial");
            }
            if !facts.database && !facts.user && logical.state == "pending" {
                return Ok("no-change");
            }
        }
        Err(Error::new(409, "回读证据与核实决定不一致，保持部署保护"))
    }

    fn provision_ledger(&self) -> Result<&ProvisionBarrier, Error> {
        self.provision
            .as_deref()
            .ok_or_else(|| Error::new(503, "数据库部署任务服务未装配"))
    }
}

fn validated_reference(reference: &Reference, arguments: &RawValue) -> Result<Reference, Error> {
    let malformed = || Error::new(400, "数据库部署核实身份或原参数无效");
    let input = Input::parse(arguments).map_err(|_| malformed())?;
    let identity = input.identity().map_err(|_| malformed())?;
    if reference.domain != super::DOMAIN
        || reference.request_id.is_empty()
        || !identity.matches(reference)
    {
        return Err(malformed());
    }
    Ok(identity.reference(super::DOMAIN))
}

fn target(value: &str) -> Result<(Engine, &str, &str), Error> {
    let malformed = || Error::new(400, "部署目标无法核实");
    let (engine, rest) = value.split_once('/').ok_or_else(malformed)?;
    let (version, name) = rest.split_once('/').ok_or_else(malformed)?;
    let engine = Engine::from_label(engine).ok_or_else(malformed)?;
    if !valid_version(version) {
        return Err(malformed());
    }
    LogicalTarget::validate_database(engine, name)?;
    Ok((engine, version, name))
}

fn resolution_saved(task: &Task, resolution: &Resolution) -> Result<bool, Error> {
    if !resolution.matches(&task.identity) {
        return Err(Error::new(400, "数据库部署核实身份或证据不匹配"));
    }
    if let Some(saved) = &task.resolution {
        let mut retry = resolution.clone();
        retry.effect.clone_from(&saved.effect);
        if *saved != retry {
            return Err(Error::new(409, "数据库部署已有不同核实决定"));
        }
        return Ok(true);
    }
    Ok(false)
}

fn ledger_error(error: io::Error) -> Error {
    match error.kind() {
        io::ErrorKind::InvalidInput => Error::new(400, "数据库部署请求身份不匹配"),
        io::ErrorKind::NotFound => Error::new(404, "数据库部署任务不存在或账本未准备"),
        io::ErrorKind::WouldBlock | io::ErrorKind::AlreadyExists => {
            Error::new(409, "数据库部署核实期间任务状态已变化")
        }
        _ => Error::new(503, "数据库部署任务账本暂不可用"),
    }
}
