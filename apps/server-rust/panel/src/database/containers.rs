mod create;
mod instances;
mod lifecycle;
mod logical;
mod projection;
mod provision;
mod registry;

use crate::{
    docker::{self, database_access::DatabaseAccess},
    firewall,
    maintenance::Permit,
    task_records::hex_id,
};
use projection::{
    Engine, Instance, created_at, has_tag, image_ref, mounted, name, now, ports, running,
    split_image_ref, valid_version,
};
use registry::{Record, Registry, Secret};
use serde_json::Value;
use std::{
    collections::HashMap,
    path::Path,
    sync::{Arc, LazyLock},
};
use tokio::sync::Mutex;

pub(crate) struct Service {
    docker: DatabaseAccess,
    firewall: Option<firewall::Service>,
    registry: Registry,
    mutation: Mutex<()>,
    provision: Option<Arc<super::ProvisionBarrier>>,
}

pub(crate) struct Error(pub(crate) u16, pub(crate) String);

impl Error {
    fn new(status: u16, message: &str) -> Self {
        Self(status, message.into())
    }
}

impl From<docker::Error> for Error {
    fn from(cause: docker::Error) -> Self {
        Self(cause.status().as_u16(), cause.to_string())
    }
}

impl Service {
    pub(crate) fn new(
        root: &Path,
        docker: docker::Docker,
        firewall: Option<firewall::Service>,
    ) -> Option<Self> {
        Some(Self {
            docker: DatabaseAccess::new(docker)?,
            firewall,
            registry: Registry::new(root),
            mutation: Mutex::default(),
            provision: None,
        })
    }

    pub(crate) fn with_provision(mut self, provision: Arc<super::ProvisionBarrier>) -> Self {
        self.provision = Some(provision);
        self
    }
    pub(crate) async fn track_write<T: Send + 'static>(
        &self,
        permit: Option<Permit>,
        operation: impl Future<Output = T> + Send + 'static,
    ) -> Result<T, Error> {
        Ok(self.docker.track_write(permit, operation).await?)
    }

    pub(crate) async fn list(&self) -> Result<Vec<Instance>, Error> {
        let rows = self.registry.read().await?;
        let mut registered = HashMap::<&str, Vec<&Record>>::new();
        for row in &rows {
            if !row.container_id.is_empty() && row.container_id != self.docker.self_id() {
                registered.entry(&row.container_id).or_default().push(row);
            }
        }
        let mut instances = Vec::new();
        let mut image_refs = None;
        for item in self.docker.containers().await? {
            if item.id == self.docker.self_id() {
                continue;
            }
            let mut tagged = "";
            if Engine::repository(split_image_ref(&item.image_ref).0).is_none()
                && !registered.contains_key(item.id.as_str())
            {
                if !hex_id(image_id(&item.image_ref)) {
                    continue;
                }
                if image_refs.is_none() {
                    image_refs = Some(self.image_refs().await?);
                }
                let Some(reference) = image_refs
                    .as_ref()
                    .and_then(|images| images.get(image_id(&item.image_id)))
                else {
                    continue;
                };
                tagged = reference;
            }
            let Some(info) = self.docker.inspect(&item.id).await? else {
                continue;
            };
            let group = registered.remove(item.id.as_str()).unwrap_or_default();
            if let Some(instance) = self.project(&info, &group, tagged).await {
                instances.push(instance);
            }
        }
        for row in &rows {
            if let Some(group) = registered.remove(row.container_id.as_str()) {
                instances.push(Instance::missing(&group));
            }
        }
        Ok(instances)
    }

    pub(crate) async fn reveal(
        &self,
        id: &str,
        database: &str,
        username: &str,
    ) -> Result<Secret, Error> {
        let records = self.registry.read().await?;
        let rows = registry::group(&records, id)?;
        if database.is_empty() {
            return rows
                .into_iter()
                .find(|row| !row.admin.password.is_empty())
                .map(|row| row.admin.clone())
                .ok_or_else(|| Error::new(409, "没有已保存的管理员凭据"));
        }
        for logical in rows.iter().flat_map(|row| &row.logical) {
            if logical.name != database {
                continue;
            }
            if let Some(user) = logical.users.iter().find(|user| user.username == username) {
                if logical.state != "active" {
                    return Err(Error::new(
                        409,
                        "该数据库的创建尚未确认，凭据暂不可读取；请核实对应部署任务的结果",
                    ));
                }
                return Ok(Secret {
                    username: user.username.clone(),
                    password: user.password.clone(),
                });
            }
        }
        Err(Error::new(404, "该数据库用户不存在于面板登记"))
    }

    pub(crate) async fn reconcile(&self, id: &str) -> Result<Instance, Error> {
        let _mutation = self.mutation.lock().await;
        let mut rows = self.registry.read().await?;
        let anchor = registry::group(&rows, id)?[0];
        let _lease = self.docker.guard(id, &anchor.container_name).await?;
        if !valid_version(&anchor.version_tag) {
            return Err(Error::new(400, "必须指定明确数据库版本，不能使用 latest"));
        }
        let info = self.require_container(id).await?;
        if !running(&info) {
            return Err(Error::new(409, "数据库容器未运行"));
        }
        let reference = image_ref(&info);
        let (repository, tag) = split_image_ref(reference);
        let exact = Engine::repository(repository)
            .is_some_and(|engine| engine.label() == anchor.engine && tag == anchor.version_tag);
        if (!reference.is_empty() && !exact && !hex_id(image_id(reference)))
            || !self.registered_image(&info, anchor).await?
        {
            return Err(Error::new(409, "容器镜像与所选引擎或版本不一致"));
        }
        if !anchor.volume_name.is_empty() && !mounted(&info, &anchor.volume_name) {
            return Err(Error::new(409, "容器没有挂载登记的数据库持久卷"));
        }
        let mut changed = false;
        for row in &mut rows {
            if row.container_id == id && row.state != "active" {
                row.state = "active".into();
                changed = true;
            }
        }
        let instance = self
            .project(&info, &registry::group(&rows, id)?, "")
            .await
            .ok_or_else(|| Error::new(500, "数据库容器投影失败"))?;
        if changed {
            self.registry.write(&rows).await?;
        }
        Ok(instance)
    }

    pub(crate) async fn forget(&self, id: &str) -> Result<(), Error> {
        let _mutation = self.mutation.lock().await;
        let mut rows = self.registry.read().await?;
        let anchor = registry::group(&rows, id)?[0];
        let _lease = self.docker.guard(id, &anchor.container_name).await?;
        if self.docker.inspect(id).await?.is_some() {
            return Err(Error::new(409, "数据库容器仍然存在，请先删除容器及数据"));
        }
        rows.retain(|row| row.container_id != id);
        self.registry.write(&rows).await
    }

    pub(crate) async fn adopt(
        &self,
        id: &str,
        username: &str,
        password: &str,
    ) -> Result<Instance, Error> {
        if !hex_id(id) {
            return Err(Error::new(400, "容器 ID 无效"));
        }
        if password.is_empty() {
            return Err(Error::new(400, "接管需要容器里的管理员密码"));
        }
        let _mutation = self.mutation.lock().await;
        let mut rows = self.registry.read().await?;
        if rows.iter().any(|row| row.container_id == id) {
            return Err(Error::new(409, "该容器已登记，不需要再次接管"));
        }
        let before = self.require_container(id).await?;
        let _lease = self.docker.guard(id, name(&before)).await?;
        let info = self.require_container(id).await?;
        if self.docker.protected(&info) || name(&info) != name(&before) {
            return Err(Error::new(409, "数据库容器身份无法核对"));
        }
        if !running(&info) {
            return Err(Error::new(400, "数据库容器未运行，请先启动后再接管"));
        }
        let (engine, tag, reference) = self.adoption_image(&info).await?;
        let admin = Secret {
            username: if username.is_empty() {
                engine.default_admin()
            } else {
                username
            }
            .into(),
            password: password.into(),
        };
        self.verify(id, engine, &admin).await?;
        let scope = ports(&info)
            .into_iter()
            .find(|port| port.host_port.is_some())
            .map_or("container-network", |port| {
                if matches!(port.host_ip.as_str(), "0.0.0.0" | "::") {
                    "any-host"
                } else {
                    "localhost"
                }
            });
        let record = Record {
            id: crate::random_id::uuid_v4()
                .map_err(|_| Error::new(500, "生成数据库登记身份失败"))?,
            engine: engine.label().into(),
            version_tag: tag,
            container_id: id.into(),
            source: "adopted".into(),
            access_scope: scope.into(),
            admin,
            created_at: now(),
            state: "active".into(),
            container_name: name(&info).into(),
            ..Record::default()
        };
        let instance = self
            .project(&info, &[&record], &reference)
            .await
            .ok_or_else(|| Error::new(409, "未能确认该容器的数据库引擎，请检查镜像"))?;
        rows.push(record);
        self.registry.write(&rows).await?;
        Ok(instance)
    }

    pub(crate) async fn release(&self, id: &str) -> Result<(), Error> {
        let _mutation = self.mutation.lock().await;
        let mut rows = self.registry.read().await?;
        let group = registry::group(&rows, id)?;
        let _lease = self.docker.guard(id, &group[0].container_name).await?;
        if registry::managed(&group).is_some() {
            return Err(Error::new(
                400,
                "该实例由面板受管，不能解除接管；不再需要时请在数据库页删除容器及数据",
            ));
        }
        let before = rows.len();
        rows.retain(|row| row.container_id != id || row.source != "adopted");
        if rows.len() != before {
            self.registry.write(&rows).await?;
        }
        Ok(())
    }

    pub(crate) async fn remove(&self, id: &str) -> Result<(), Error> {
        let _mutation = self.mutation.lock().await;
        let rows = self.registry.read().await?;
        self.remove_registered(id, rows, &mut false, async || Ok(()))
            .await
    }

    async fn remove_registered(
        &self,
        id: &str,
        mut rows: Vec<Record>,
        dispatched: &mut bool,
        authorize: impl AsyncFnOnce() -> Result<(), String>,
    ) -> Result<(), Error> {
        let group = registry::group(&rows, id)?;
        let _lease = self.docker.guard(id, &group[0].container_name).await?;
        let managed = registry::managed(&group)
            .ok_or_else(|| Error::new(403, "只能删除面板创建的数据库容器和专属卷"))?;
        let volume = &managed.volume_name;
        if !valid_owned_volume(volume) {
            return Err(Error::new(409, "数据库持久卷名称无效"));
        }
        let info = self.docker.inspect(id).await?;
        let volume_facts = self.docker.volume(volume).await?;
        if info.is_some() || volume_facts.is_some() {
            let labels = volume_facts
                .as_ref()
                .map(|facts| &facts["Labels"])
                .unwrap_or(&Value::Null);
            let engine = labels["elysian.database.engine"]
                .as_str()
                .unwrap_or_default();
            let version = labels["elysian.database.version"]
                .as_str()
                .unwrap_or_default();
            if labels["elysian.database"] != "true"
                || !engine.is_empty() && engine != managed.engine
                || !version.is_empty() && version != managed.version_tag
            {
                return Err(Error::new(409, "数据库持久卷身份核对失败"));
            }
        }
        if let Some(info) = &info {
            let labels = &info["Config"]["Labels"];
            if info["Id"] != id
                || self.docker.protected(info)
                || labels["elysian.managed"] != "true"
                || labels["elysian.database"] != "true"
                || labels["elysian.database.engine"] != managed.engine
                || labels["elysian.database.version"] != managed.version_tag
                || labels["elysian.database.volume"] != volume.as_str()
                || !self.registered_image(info, managed).await?
            {
                return Err(Error::new(409, "容器或持久卷不属于面板管理的数据库"));
            }
            if !mounted(info, volume) {
                return Err(Error::new(409, "容器没有挂载登记的数据库持久卷"));
            }
        }
        authorize().await.map_err(|error| Error(409, error))?;
        *dispatched = true;
        if let Some(info) = info {
            if running(&info) {
                self.docker.stop(id).await?;
            }
            self.docker.remove_container(id).await?;
            if self.docker.inspect(id).await?.is_some() {
                return Err(Error::new(503, "数据库容器删除结果未确认"));
            }
        }
        if volume_facts.is_some() {
            self.docker.remove_volume(volume).await?;
            if self.docker.volume(volume).await?.is_some() {
                return Err(Error::new(503, "数据库持久卷删除结果未确认"));
            }
        }
        rows.retain(|row| row.container_id != id);
        self.registry.write(&rows).await
    }

    async fn project(&self, info: &Value, group: &[&Record], tagged: &str) -> Option<Instance> {
        let mut instance = Instance::project(info, group, tagged, created_at(info))?;
        instance.set_memory(self.docker.memory(instance.id()).await);
        Some(instance)
    }

    async fn registered_image(&self, info: &Value, row: &Record) -> Result<bool, Error> {
        let id = image_id(info["Image"].as_str().unwrap_or_default());
        Ok(self.docker.image_tags().await?.iter().any(|image| {
            image_id(&image.id) == id && has_tag(&image.tags, &row.engine, &row.version_tag)
        }))
    }

    async fn require_container(&self, id: &str) -> Result<Value, Error> {
        self.docker
            .inspect(id)
            .await?
            .ok_or_else(|| Error::new(404, "数据库容器已不存在"))
    }

    async fn image_refs(&self) -> Result<HashMap<String, String>, Error> {
        let mut refs = HashMap::new();
        for image in self.docker.image_tags().await? {
            for reference in image.tags {
                let (repository, tag) = split_image_ref(&reference);
                if Engine::repository(repository).is_some() {
                    let precise = valid_version(tag);
                    refs.insert(image_id(&image.id).into(), reference);
                    if precise {
                        break;
                    }
                }
            }
        }
        Ok(refs)
    }

    async fn adoption_image(&self, info: &Value) -> Result<(Engine, String, String), Error> {
        let mut reference = image_ref(info).to_owned();
        let (repository, tag) = split_image_ref(&reference);
        let mut engine = Engine::repository(repository);
        let mut tag = tag.to_owned();
        if (engine.is_none() || !valid_version(&tag))
            && let Some(tagged) = self
                .image_refs()
                .await?
                .remove(image_id(info["Image"].as_str().unwrap_or_default()))
        {
            let (repository, version) = split_image_ref(&tagged);
            engine = engine.or_else(|| Engine::repository(repository));
            if !valid_version(&tag) {
                tag = version.into();
                reference = tagged;
            }
        }
        let engine = engine
            .ok_or_else(|| Error::new(400, "只能接管 MySQL、MariaDB 或 Redis 的官方镜像容器"))?;
        if !valid_version(&tag) {
            return Err(Error::new(
                400,
                "无法确认该容器的明确数据库版本，请使用带版本标签的官方镜像",
            ));
        }
        Ok((engine, tag, reference))
    }

    async fn verify(&self, id: &str, engine: Engine, secret: &Secret) -> Result<(), Error> {
        let valid = match engine {
            Engine::MySql | Engine::MariaDb => {
                let client = if matches!(engine, Engine::MariaDb) {
                    "mariadb"
                } else {
                    "mysql"
                };
                self.docker
                    .exec(
                        id,
                        &[
                            client,
                            "--protocol=TCP",
                            "-h127.0.0.1",
                            "-P3306",
                            &format!("-u{}", secret.username),
                            "--connect-timeout=5",
                            "--batch",
                            "--skip-column-names",
                            "-e",
                            "SELECT 1",
                        ],
                        &[&format!("MYSQL_PWD={}", secret.password)],
                        30,
                    )
                    .await
                    .is_ok_and(|(exit, stdout)| exit == 0 && stdout.trim_ascii() == b"1")
            }
            Engine::Redis => self
                .docker
                .exec(
                    id,
                    &[
                        "redis-cli",
                        "-h",
                        "127.0.0.1",
                        "-p",
                        "6379",
                        "--user",
                        &secret.username,
                        "--no-auth-warning",
                        "PING",
                    ],
                    &[&format!("REDISCLI_AUTH={}", secret.password)],
                    20,
                )
                .await
                .is_ok_and(|(exit, stdout)| exit == 0 && stdout.trim_ascii() == b"PONG"),
        };
        if valid {
            Ok(())
        } else {
            Err(Error::new(
                400,
                "无法用该凭据登录容器内的数据库，请确认用户名与密码后重试",
            ))
        }
    }
}

fn valid_owned_volume(name: &str) -> bool {
    static VOLUME: LazyLock<regex::Regex> =
        LazyLock::new(|| regex::Regex::new(r"^elysian-db-[0-9a-f-]{36}$").unwrap());
    VOLUME.is_match(name)
}

pub(crate) use create::Request as CreateRequest;
pub(crate) use provision::{Input as ProvisionInput, Rejection as ProvisionRejection};

fn image_id(reference: &str) -> &str {
    reference.strip_prefix("sha256:").unwrap_or(reference)
}
