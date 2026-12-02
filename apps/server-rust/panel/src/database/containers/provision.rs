use super::{
    Engine, Error, Instance, Secret, Service,
    create::Request,
    has_tag,
    instances::Action,
    logical::{Admin, Failure, LogicalTarget},
    now,
    registry::{Logical, LogicalUser},
    valid_version,
};
use crate::{
    database::provision_barrier::{Active, Admission, DOMAIN, Task},
    platform::capacity::{HostCapacity, ResourceTier},
    task_records::{self, Identity, hex_id},
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json, value::RawValue};
use sha2::{Digest, Sha256};
use std::{fmt::Write as _, sync::Arc, time::Duration};
use tokio::sync::oneshot;
use tokio_util::sync::CancellationToken;

mod recovery;

const UNKNOWN: &str = "数据库部署结果未确认，请核实实际状态，禁止自动重试";
const CREDENTIALS_NOTE: &str = "用户名和密码只保存在面板登记：到数据库页该实例卡片点「复制用户名」「复制密码」获取，密码不会出现在对话里";
const EXECUTION_TIMEOUT: Duration = Duration::from_secs(600);

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Input {
    engine: String,
    version: String,
    database: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    username: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    instance: String,
    #[serde(skip_serializing_if = "is_false")]
    new_instance: bool,
    #[serde(skip_serializing_if = "String::is_empty")]
    instance_name: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    resource_tier: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    network_scope: String,
    #[serde(skip_serializing_if = "is_zero")]
    host_port: i64,
    request_id: String,
}

fn is_false(value: &bool) -> bool {
    !*value
}
fn is_zero(value: &i64) -> bool {
    *value == 0
}

impl Input {
    pub(crate) fn parse(raw: &RawValue) -> Result<Self, String> {
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase", deny_unknown_fields)]
        struct Fields {
            engine: String,
            version: String,
            database: String,
            #[serde(default)]
            username: String,
            #[serde(default)]
            instance: String,
            #[serde(default)]
            new_instance: bool,
            #[serde(default)]
            instance_name: String,
            #[serde(default)]
            resource_tier: String,
            #[serde(default)]
            network_scope: String,
            host_port: Option<Box<RawValue>>,
            request_id: String,
        }
        let fields: Fields =
            serde_json::from_str(raw.get()).map_err(|_| "数据库部署参数无效".to_owned())?;
        let host_port = fields
            .host_port
            .as_ref()
            .map_or(Some(0), |raw| crate::json_number::exact_integer(raw.get()))
            .ok_or_else(|| "hostPort 必须是可表示的整数".to_owned())?;
        Ok(Self {
            engine: fields.engine,
            version: fields.version,
            database: fields.database,
            username: fields.username,
            instance: fields.instance,
            new_instance: fields.new_instance,
            instance_name: fields.instance_name,
            resource_tier: fields.resource_tier,
            network_scope: fields.network_scope,
            host_port,
            request_id: fields.request_id,
        })
    }

    pub(crate) fn task_reference(&self) -> Option<task_records::Reference> {
        self.identity()
            .ok()
            .map(|identity| identity.reference(DOMAIN))
    }

    fn identity(&self) -> Result<Identity, Rejection> {
        if !hex_id(&self.request_id) {
            return Err(Rejection::preflight(Error::new(
                400,
                "数据库部署需要稳定的 64 位小写十六进制请求标识 requestId",
            )));
        }
        let encoded = serde_json::to_string(self).map_err(|_| Rejection::Indeterminate)?;
        let encoded = elysian_go_compat::compact_json_for_go(&encoded);
        Ok(Identity {
            id: task_records::id_for_request(DOMAIN, &self.request_id),
            request_id: self.request_id.clone(),
            target: format!("{}/{}/{}", self.engine, self.version, self.database),
            digest: format!("{:x}", Sha256::digest(encoded.as_bytes())),
        })
    }

    fn target(&self, engine: Engine) -> Result<LogicalTarget, Error> {
        LogicalTarget::validate_database(engine, &self.database)?;
        let username = if !self.username.is_empty() {
            self.username.clone()
        } else if self.database.len() <= 27 {
            format!("{}_user", self.database)
        } else {
            format!("u_{}", &self.database[..30.min(self.database.len())])
        };
        let target = LogicalTarget {
            database: self.database.clone(),
            username,
            password: String::new(),
        };
        target.validate(engine, engine.default_admin())?;
        Ok(target)
    }
}

pub(crate) enum Rejection {
    BeforeDispatch(&'static str, String),
    Indeterminate,
}

impl Rejection {
    fn preflight(error: Error) -> Self {
        let message = if (400..500).contains(&error.0) {
            error.1
        } else {
            "数据库部署提交预检失败，未受理任何变更；请核实输入与面板状态后重试".into()
        };
        Self::BeforeDispatch("database-provision-rejected", message)
    }
}

struct Prepared {
    engine: Engine,
    instance_id: String,
    name: String,
    logical: LogicalTarget,
    create: Option<Request>,
}

#[derive(Clone, Copy)]
struct RunFailure {
    effect: &'static str,
    code: &'static str,
    message: &'static str,
}

impl RunFailure {
    fn failed(effect: &'static str, message: &'static str) -> Self {
        Self {
            effect,
            code: "database-provision-failed",
            message,
        }
    }

    fn unknown() -> Self {
        Self {
            effect: "",
            code: "database-provision-unknown",
            message: UNKNOWN,
        }
    }

    fn cancelled(self, active: &Active) -> Self {
        Self {
            effect: if matches!(active.has_writes(), Ok(false)) {
                "not-dispatched"
            } else {
                self.effect
            },
            code: "database-provision-cancelled",
            message: "数据库部署已收到停止请求",
        }
    }
}

impl From<std::io::Error> for RunFailure {
    fn from(_: std::io::Error) -> Self {
        Self::unknown()
    }
}

impl Service {
    pub(crate) async fn submit_provision(
        self: Arc<Self>,
        input: Input,
        host: HostCapacity,
        cancel: CancellationToken,
        permit_owner: impl Send + 'static,
    ) -> Result<Value, Rejection> {
        let (receipt, received) = oneshot::channel();
        let service = self.clone();
        self.docker.start_write(None, async move {
            // Keep the Harness maintenance lease until this tracked task has stopped.
            let _permit_owner = permit_owner;
            match service.accept(&input, &host, &cancel).await {
                Ok((value, Some((active, prepared)))) => {
                    let _ = receipt.send(Ok(value));
                    let execution = service.run_provision(&active, prepared, &input, &host);
                    tokio::pin!(execution);
                    let outcome = tokio::select! {
                        biased;
                        interrupted = async {
                            tokio::select! {
                                _ = service.docker.stopping() => true,
                                _ = tokio::time::sleep(EXECUTION_TIMEOUT) => false,
                            }
                        } => {
                            // Stop at the next journal boundary after any in-flight registry
                            // replacement or started command has finished.
                            if let Err(error) = active.request_cancel() {
                                eprintln!("保存数据库部署停止请求失败：{error}");
                            }
                            execution.await.map_err(|failure| {
                                if interrupted { failure.cancelled(&active) } else { RunFailure::unknown() }
                            })
                        }
                        _ = active.cancelled() => execution.await.map_err(|failure| failure.cancelled(&active)),
                        result = &mut execution => result,
                    };
                    if let Err(error) = active.finish(outcome.map_err(|error| (error.effect, error.code, error.message))) {
                        eprintln!("保存数据库部署结果失败：{error}");
                    }
                }
                Ok((value, None)) => { let _ = receipt.send(Ok(value)); }
                Err(error) => { let _ = receipt.send(Err(error)); }
            }
        }).map_err(|_| Rejection::BeforeDispatch("database-provision-rejected", "数据库部署服务已停止".into()))?;
        received.await.map_err(|_| Rejection::Indeterminate)?
    }

    async fn accept(
        &self,
        input: &Input,
        host: &HostCapacity,
        cancel: &CancellationToken,
    ) -> Result<(Value, Option<(Active, Prepared)>), Rejection> {
        let ledger = self.provision.as_ref().ok_or_else(|| {
            Rejection::BeforeDispatch("database-provision-rejected", "数据库部署保护不可用".into())
        })?;
        let identity = input.identity()?;
        let _submission = ledger
            .serialize_submission(&identity.id, cancel)
            .await
            .map_err(|_| {
                Rejection::preflight(Error::new(409, "数据库部署已停止，未受理任何变更"))
            })?;
        if let Some(existing) = ledger
            .existing(&identity)
            .map_err(|_| Rejection::Indeterminate)?
        {
            return existing_receipt(existing, &identity.digest).map(|receipt| (receipt, None));
        }

        let initial = self.prepare(input, host).await;
        let prepared = match initial {
            Ok(prepared) => prepared,
            Err(error) => {
                if let Some(existing) = ledger
                    .existing(&identity)
                    .map_err(|_| Rejection::Indeterminate)?
                {
                    return existing_receipt(existing, &identity.digest)
                        .map(|receipt| (receipt, None));
                }
                return Err(Rejection::preflight(error));
            }
        };
        let guard = self
            .docker
            .guard(&prepared.instance_id, &prepared.name)
            .await;
        // A retry racing with admission should return the original task when it already exists.
        if let Some(existing) = ledger
            .existing(&identity)
            .map_err(|_| Rejection::Indeterminate)?
        {
            return existing_receipt(existing, &identity.digest).map(|receipt| (receipt, None));
        }
        let _guard = guard.map_err(|error| Rejection::preflight(error.into()))?;
        let current = self
            .prepare(input, host)
            .await
            .map_err(Rejection::preflight)?;
        if prepared.instance_id != current.instance_id || prepared.name != current.name {
            return Err(Rejection::preflight(Error::new(
                409,
                "数据库部署目标已变化，请重新核对实例",
            )));
        }
        let digest = identity.digest.clone();
        let task = Task::accepted(identity, current.instance_id.clone(), current.name.clone());
        match ledger.admit(task, cancel) {
            Ok(Admission::Accepted(active, task)) => {
                Ok((agent_receipt(&task)?, Some((active, current))))
            }
            Ok(Admission::Existing(task)) => {
                existing_receipt(task, &digest).map(|receipt| (receipt, None))
            }
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                Err(Rejection::preflight(Error::new(
                    409,
                    "该实例已有进行中或结果未确认的部署，请先核实部署结果",
                )))
            }
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => Err(
                Rejection::preflight(Error::new(409, "数据库部署已停止，未受理任何变更")),
            ),
            Err(_) => Err(Rejection::Indeterminate),
        }
    }

    async fn prepare(&self, input: &Input, host: &HostCapacity) -> Result<Prepared, Error> {
        let engine = Engine::from_label(&input.engine)
            .ok_or_else(|| Error::new(400, "数据库引擎的部署目前支持 MySQL、MariaDB 与 Redis"))?;
        if !valid_version(&input.version) {
            return Err(Error::new(400, "必须指定明确的数据库版本，不能使用 latest"));
        }
        if !input.instance.is_empty() && (!hex_id(&input.instance) || input.new_instance) {
            return Err(Error::new(
                400,
                "instance 必须是 64 位小写十六进制的容器 ID，且不能与 newInstance 同时使用",
            ));
        }
        let mut logical = input.target(engine)?;
        let instances = self.list().await?;
        let views = instances
            .iter()
            .map(Instance::agent_view)
            .collect::<Vec<_>>();
        let plan = self
            .plan(
                engine,
                &input.version,
                &views,
                (!input.instance.is_empty()).then_some(input.instance.as_str()),
                input.new_instance,
                host,
            )
            .await?;
        if matches!(plan.action, Action::Reuse) {
            let instance = plan.instance.expect("reuse selected an instance");
            let admin = self
                .prepare_reuse(engine, instance.id, &mut logical)
                .await?;
            Admin { service: self, id: instance.id, engine, secret: &admin }.inspect(&logical)
                .await.map_err(|_| Error(409, format!("无法核对实例 {} 里是否已有同名的库或用户，未执行任何变更；请稍后重试", instance.name)))
                .and_then(|facts| {
                    if !(facts.user || facts.database) || !logical.password.is_empty() && facts.password_matches {
                        Ok(())
                    } else if facts.user {
                        Err(Error(409, format!("实例 {} 里已存在用户 {}，且它的密码不是面板登记的；继续会改掉它的密码与权限，未执行", instance.name, logical.username)))
                    } else {
                        Err(Error(409, format!("实例 {} 里已存在名为 {} 的库，且它不是面板登记的；未执行。请换一个库名", instance.name, logical.database)))
                    }
                })?;
            return Ok(Prepared {
                engine,
                instance_id: instance.id.into(),
                name: instance.name.into(),
                logical,
                create: None,
            });
        }
        if !matches!(plan.action, Action::Create) {
            return Err(Error(409, plan.reason));
        }
        let tier = resource_tier(input)?;
        check_capacity(host, tier).await?;
        let name = if input.instance_name.is_empty() {
            format!(
                "{}-{}-{}",
                engine.image_name(),
                input.version.replace('.', "-"),
                &input.request_id[..6]
            )
        } else {
            input.instance_name.clone()
        };
        if !matches!(
            input.network_scope.as_str(),
            "container-network" | "localhost" | "any-host"
        ) {
            return Err(Error::new(
                400,
                "网络范围必须是 container-network、localhost 或 any-host；新建实例需要用户选定 networkScope",
            ));
        }
        if input.network_scope == "any-host" {
            let port = u16::try_from(input.host_port)
                .ok()
                .filter(|value| *value != 0)
                .ok_or_else(|| Error::new(400, "任意主机访问必须指定 1–65535 的宿主端口"))?;
            if self.docker.reserved_port(port) {
                return Err(Error::new(400, "宿主端口被面板保留，请换一个端口"));
            }
            if self
                .docker
                .tcp_port_in_use(port)
                .await
                .map_err(|_| Error::new(400, "查询宿主端口占用失败，未创建实例；请稍后重试"))?
            {
                return Err(Error(400, format!("宿主端口已被占用：{port}/tcp")));
            }
        } else if input.host_port != 0 {
            return Err(Error::new(400, "只有 any-host 网络范围需要宿主端口"));
        }
        let image = self
            .docker
            .image_tags()
            .await?
            .into_iter()
            .find(|image| has_tag(&image.tags, &input.engine, &input.version))
            .ok_or_else(|| Error::new(409, "指定版本的数据库镜像尚未拉取"))?;
        let request = Request::provision(
            &json!({
                "engine": input.engine, "versionTag": input.version, "containerName":name, "imageId":image.id,
                "accessScope":input.network_scope, "hostPort":input.host_port, "confirmPublic":true,
            }),
            tier,
        )?;
        if self
            .registry
            .read()
            .await?
            .iter()
            .any(|record| record.container_name == name)
            || self.docker.find_created(&name).await?.is_some()
        {
            return Err(Error::new(409, "同名数据库实例已存在"));
        }
        Ok(Prepared {
            engine,
            instance_id: String::new(),
            name,
            logical,
            create: Some(request),
        })
    }

    async fn prepare_reuse(
        &self,
        engine: Engine,
        id: &str,
        target: &mut LogicalTarget,
    ) -> Result<Secret, Error> {
        let rows = self.registry.read().await?;
        let mut admin = None;
        for row in rows.iter().filter(|row| row.container_id == id) {
            if !row.admin.password.is_empty() {
                admin.get_or_insert(&row.admin);
            }
            for logical in &row.logical {
                if logical.name == target.database {
                    if logical.state != "pending" || logical.users.len() != 1 {
                        return Err(Error(
                            409,
                            format!(
                                "数据库 {} 已由面板登记在该实例上，请换一个库名",
                                target.database
                            ),
                        ));
                    }
                    target.username.clone_from(&logical.users[0].username);
                    target.password.clone_from(&logical.users[0].password);
                }
            }
        }
        for logical in rows
            .iter()
            .filter(|row| row.container_id == id)
            .flat_map(|row| &row.logical)
        {
            if logical.name != target.database
                && logical
                    .users
                    .iter()
                    .any(|user| user.username == target.username)
            {
                return Err(Error(
                    409,
                    format!(
                        "数据库用户名 {} 已被该实例上的另一个数据库占用，请指定其他 username",
                        target.username
                    ),
                ));
            }
        }
        let admin = admin.ok_or_else(|| Error::new(409, "实例的管理员凭据登记缺失"))?;
        target.validate(engine, &admin.username)?;
        Ok(admin.clone())
    }

    async fn run_provision(
        &self,
        active: &Active,
        mut prepared: Prepared,
        input: &Input,
        host: &HostCapacity,
    ) -> Result<Value, RunFailure> {
        active.stage("dispatched")?;
        let mut created = None;
        let mut base_effect = "not-dispatched";
        if let Some(request) = prepared.create {
            active.stage("creating-instance")?;
            let _creation = self
                .docker
                .creation_lock()
                .await
                .map_err(|_| RunFailure::failed(base_effect, "数据库实例创建服务不可用"))?;
            let _mutation = self.mutation.lock().await;
            let tier = resource_tier(input)
                .map_err(|_| RunFailure::failed(base_effect, "资源档位无效，未创建实例"))?;
            check_capacity(host, tier)
                .await
                .map_err(|_| RunFailure::failed(base_effect, "宿主容量不足，未创建实例"))?;
            let result = self.create_locked(request, Some(active)).await;
            let result = result.map_err(|_| {
                if active.creation_rolled_back() {
                    RunFailure::failed("no-change", "数据库实例创建失败，已回读确认本次变更已撤销")
                } else if matches!(active.has_writes(), Ok(false)) {
                    RunFailure::failed(base_effect, "新建实例预检失败，未创建数据库实例")
                } else {
                    RunFailure::unknown()
                }
            })?;
            prepared.instance_id = result.instance.id().into();
            base_effect = "partial";
            created = Some(result);
        }
        let id = &prepared.instance_id;
        let target = &mut prepared.logical;
        let secret = self
            .prepare_reuse(prepared.engine, id, target)
            .await
            .map_err(|_| {
                RunFailure::failed(
                    base_effect,
                    "无法核对实例管理员凭据或逻辑库登记，未执行建库建用户",
                )
            })?;
        let admin = Admin {
            service: self,
            engine: prepared.engine,
            id,
            secret: &secret,
        };
        active.stage("waiting-ready")?;
        admin.wait_ready(active).await.map_err(|_| {
            RunFailure::failed(
                base_effect,
                "数据库实例在限定时间内未就绪，未执行建库建用户",
            )
        })?;
        active.stage("creating-database")?;
        let logical_id = self
            .register_pending(id, prepared.engine, target, &input.request_id)
            .await?;
        match admin.create(target, active).await {
            Ok(()) => (),
            Err(Failure::Preflight(message)) => {
                return Err(RunFailure::failed(base_effect, message));
            }
            Err(Failure::Ended) => {
                let facts = admin
                    .inspect(target)
                    .await
                    .map_err(|_| RunFailure::unknown())?;
                if facts.user && facts.password_matches && !facts.permissions_match {
                    return Err(RunFailure::failed(
                        "partial",
                        "建库命令已结束，回读确认专属账号已创建，登记保留待确认",
                    ));
                }
                if !facts.user && !facts.database {
                    return Err(if created.is_some() {
                        RunFailure::failed(
                            "partial",
                            "新实例已创建，回读未发现本次逻辑库或用户，登记保留待确认",
                        )
                    } else {
                        RunFailure::failed("no-change", "建库命令已结束，回读未发现目标库或用户")
                    });
                }
                return Err(RunFailure::unknown());
            }
            Err(Failure::Unknown) => return Err(RunFailure::unknown()),
        }
        active.stage("verifying")?;
        let (database, instance) = self.activate(id, &logical_id).await?;
        let mut response = json!({
            "action": if created.is_some() { "create" } else { "reuse" },
            "instance":instance, "database":database, "username":target.username, "credentialsNote":CREDENTIALS_NOTE,
        });
        if let Some(firewall) = created.and_then(|created| created.firewall_port) {
            response["firewallPort"] =
                serde_json::to_value(firewall).map_err(|_| RunFailure::unknown())?;
        }
        Ok(response)
    }

    async fn register_pending(
        &self,
        id: &str,
        engine: Engine,
        target: &mut LogicalTarget,
        request: &str,
    ) -> Result<String, RunFailure> {
        let _guard = self.mutation.lock().await;
        let mut rows = self
            .registry
            .read()
            .await
            .map_err(|_| RunFailure::unknown())?;
        // Use the same record that holds the administrator credentials for later verification.
        let row = rows
            .iter_mut()
            .find(|row| row.container_id == id && !row.admin.password.is_empty())
            .ok_or_else(RunFailure::unknown)?;
        let logical_id = if let Some(logical) = row
            .logical
            .iter_mut()
            .find(|logical| logical.name == target.database)
        {
            if logical.state != "pending"
                || logical.users.len() != 1
                || logical.users[0].username != target.username
                || logical.users[0].password != target.password
            {
                return Err(RunFailure::unknown());
            }
            logical.request_id = request.into();
            logical.id.clone()
        } else {
            if !target.password.is_empty() {
                return Err(RunFailure::unknown());
            }
            let mut bytes = [0; 24];
            getrandom::fill(&mut bytes).map_err(|_| RunFailure::unknown())?;
            let mut password = String::with_capacity(48);
            for byte in bytes {
                write!(password, "{byte:02x}").expect("writing to string");
            }
            target.password = password.clone();
            let logical_id = crate::random_id::uuid_v4().map_err(|_| RunFailure::unknown())?;
            row.logical.push(Logical {
                id: logical_id.clone(),
                kind: if engine == Engine::Redis {
                    "acl-user"
                } else {
                    "database"
                }
                .into(),
                name: target.database.clone(),
                users: vec![LogicalUser {
                    username: target.username.clone(),
                    password,
                    host: "%".into(),
                }],
                key_prefix: if engine == Engine::Redis {
                    target.database.clone()
                } else {
                    String::new()
                },
                state: "pending".into(),
                request_id: request.into(),
                created_by: "agent".into(),
                created_at: now(),
            });
            logical_id
        };
        self.registry
            .write_confirmed(&rows)
            .await
            .map_err(|_| RunFailure::unknown())?;
        Ok(logical_id)
    }

    async fn activate(&self, id: &str, logical_id: &str) -> Result<(Value, Value), RunFailure> {
        let _guard = self.mutation.lock().await;
        let mut rows = self
            .registry
            .read()
            .await
            .map_err(|_| RunFailure::unknown())?;
        let logical = rows
            .iter_mut()
            .filter(|row| row.container_id == id)
            .flat_map(|row| &mut row.logical)
            .find(|logical| logical.id == logical_id && logical.state == "pending")
            .ok_or_else(RunFailure::unknown)?;
        logical.state = "active".into();
        let database = json!({"id":logical.id, "kind":logical.kind, "name":logical.name,
            "users":logical.users.iter().map(|user| &user.username).collect::<Vec<_>>(),
            "state":logical.state, "createdAt":logical.created_at});
        self.registry
            .write_confirmed(&rows)
            .await
            .map_err(|_| RunFailure::unknown())?;
        let instance = self
            .require_container(id)
            .await
            .ok()
            .and_then(|facts| {
                Instance::project(&facts, &super::registry::group(&rows, id).ok()?, "", now())
            })
            .and_then(|instance| serde_json::to_value(instance.agent_view()).ok())
            .unwrap_or_else(|| json!({"id": id, "databases":[]}));
        Ok((database, instance))
    }
}

fn resource_tier(input: &Input) -> Result<&'static ResourceTier, Error> {
    ResourceTier::named(&input.resource_tier).ok_or_else(|| Error::new(400,
        "资源档位必须是 small、medium 或 large；新建实例需要用户选定 resourceTier 与 networkScope"))
}

async fn check_capacity(host: &HostCapacity, tier: &'static ResourceTier) -> Result<(), Error> {
    let host = host.clone();
    tokio::task::spawn_blocking(move || host.sample().require_tier(tier))
        .await
        .map_err(|_| Error::new(500, "采样宿主容量失败"))?
        .map_err(|message| Error(409, message))
}

fn existing_receipt(task: Task, digest: &str) -> Result<Value, Rejection> {
    if task.identity.digest != digest {
        return Err(Rejection::BeforeDispatch(
            "database-provision-conflict",
            "requestId 已用于其他数据库部署；同一请求重试必须复用原值与完整参数".into(),
        ));
    }
    agent_receipt(&task)
}

fn agent_receipt(task: &Task) -> Result<Value, Rejection> {
    let value = serde_json::to_value(task.public()).map_err(|_| Rejection::Indeterminate)?;
    Ok(json!({
        "value":value,
        "task":task.identity.reference(DOMAIN),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalized_provision_digest_matches_go_struct_encoding() {
        let raw = format!(
            r#"{{"engine":"MySQL","version":"8.0","database":"tenant_orders","username":"tenant_user","newInstance":true,"instanceName":"fixture<&","resourceTier":"small","networkScope":"any-host","hostPort":3.306e3,"requestId":"{}"}}"#,
            "a".repeat(64)
        );
        let input = Input::parse(&RawValue::from_string(raw.clone()).unwrap()).unwrap();
        let expected = "7efee597f910acf2d8a499cd20a3ff062bb42bc3faae49c44c5754aa7869d5a1";
        assert_eq!(input.host_port, 3306);
        assert_eq!(input.identity().ok().unwrap().digest, expected);
        let invalid = raw.replace("3.306e3", "3306.000000000000000000000000001");
        assert!(Input::parse(&RawValue::from_string(invalid).unwrap()).is_err());
    }
}
