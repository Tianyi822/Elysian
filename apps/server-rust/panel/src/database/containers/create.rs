use super::{
    Engine, Error, Instance, Record, Secret, Service, has_tag, image_id, mounted, name, now,
    running, valid_version,
};
use crate::{
    database::provision_barrier::{Active, Write},
    docker::database_access::CreateReceipt,
    firewall::PortOpening,
    platform::capacity::ResourceTier,
    task_records::hex_id,
};
use base64::{
    Engine as _,
    engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD},
};
use serde::Serialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

pub(crate) struct Request {
    pub(crate) container_name: String,
    pub(crate) version_tag: String,
    engine: Engine,
    image_id: String,
    access: Access,
    tier: Option<&'static ResourceTier>,
}

enum Access {
    Loopback,
    Network,
    Public(u16),
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Created {
    pub(super) instance: Instance,
    pub(super) firewall_port: Option<PortOpening>,
}

impl Request {
    pub(crate) fn parse(body: &Value) -> Result<Self, Error> {
        let engine = Engine::from_label(body["engine"].as_str().unwrap_or_default())
            .ok_or_else(|| Error::new(400, "数据库引擎不受支持"))?;
        let version_tag = body["versionTag"]
            .as_str()
            .filter(|value| valid_version(value))
            .ok_or_else(|| Error::new(400, "必须指定明确的数据库版本标签"))?;
        let (Some(id), Some(name)) = (body["imageId"].as_str(), body["containerName"].as_str())
        else {
            return Err(Error::new(400, "创建容器参数无效"));
        };
        let access = match body["accessScope"].as_str() {
            Some("localhost") => Access::Loopback,
            Some("container-network") => Access::Network,
            Some("any-host") => {
                let port = body["hostPort"]
                    .as_f64()
                    .filter(|value| (1.0..=65535.0).contains(value) && value.fract() == 0.0)
                    .map(|value| value as u16)
                    .ok_or_else(|| Error::new(400, "任意主机访问必须指定宿主端口"))?;
                if body["confirmPublic"] != true {
                    return Err(Error::new(400, "任意主机访问必须再次确认"));
                }
                Access::Public(port)
            }
            _ => return Err(Error::new(400, "访问范围无效")),
        };
        if name.len() > 64
            || !name
                .as_bytes()
                .first()
                .is_some_and(u8::is_ascii_alphanumeric)
            || !name
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b"_.-".contains(&byte))
        {
            return Err(Error::new(400, "容器名称无效"));
        }
        let id = image_id(id).to_ascii_lowercase();
        if !hex_id(&id) {
            return Err(Error::new(400, "镜像 ID 无效"));
        }
        Ok(Self {
            engine,
            version_tag: version_tag.into(),
            container_name: name.into(),
            image_id: id,
            access,
            tier: None,
        })
    }

    pub(super) fn provision(body: &Value, tier: &'static ResourceTier) -> Result<Self, Error> {
        let mut request = Self::parse(body)?;
        request.tier = Some(tier);
        Ok(request)
    }

    pub(crate) fn engine(&self) -> &'static str {
        self.engine.label()
    }

    fn network(&self) -> &'static str {
        match self.access {
            Access::Loopback => "elysian-db-local",
            Access::Network | Access::Public(_) => "elysian-db-shared",
        }
    }

    fn scope(&self) -> &'static str {
        match self.access {
            Access::Loopback => "localhost",
            Access::Network => "container-network",
            Access::Public(_) => "any-host",
        }
    }

    fn spec(&self, reference: &str, record: &Record, volume_labels: &Value) -> Value {
        let port = format!("{}/tcp", self.engine.port());
        let network = self.network();
        let target = if matches!(self.engine, Engine::Redis) {
            "/data"
        } else {
            "/var/lib/mysql"
        };
        let mut host = json!({
            "Mounts":[{"Type":"volume","Source":record.volume_name,"Target":target}],
            "RestartPolicy":{"Name":"unless-stopped"}, "NetworkMode":network,
        });
        if let Some(tier) = self.tier {
            host["Memory"] = tier.memory_bytes.into();
            host["NanoCpus"] = tier.nano_cpus.into();
            host["PidsLimit"] = 256.into();
        }
        let binding = match self.access {
            Access::Loopback => Some(("127.0.0.1", String::new())),
            Access::Network => None,
            Access::Public(port) => Some(("0.0.0.0", port.to_string())),
        };
        if let Some((host_ip, host_port)) = binding {
            host["PortBindings"] = json!({port.clone():[{"HostIp":host_ip,"HostPort":host_port}]});
        }
        let mut labels = volume_labels.clone();
        labels["elysian.managed"] = true.to_string().into();
        labels["elysian.database.volume"] = record.volume_name.clone().into();
        let mut spec = json!({
            "Image":reference, "Labels":labels, "HostConfig":host,
            "NetworkingConfig":{"EndpointsConfig":{network:{}}}, "ExposedPorts":{port:{}},
        });
        match self.engine {
            Engine::Redis => {
                let hash = format!("{:x}", Sha256::digest(record.admin.password.as_bytes()));
                let acl = STANDARD.encode(format!("user default on #{hash} ~* &* +@all\n"));
                spec["Cmd"] = json!([
                    "sh",
                    "-c",
                    format!(
                        "[ -s /data/users.acl ] || printf '%s' '{acl}' | base64 -d > /data/users.acl && exec redis-server --appendonly yes --aclfile /data/users.acl"
                    )
                ]);
            }
            Engine::MySql => {
                spec["Env"] = json!([format!("MYSQL_ROOT_PASSWORD={}", record.admin.password)]);
            }
            Engine::MariaDb => {
                spec["Env"] = json!([format!("MARIADB_ROOT_PASSWORD={}", record.admin.password)]);
            }
        }
        spec
    }
}

impl Service {
    pub(crate) async fn create(&self, input: Request) -> Result<Created, Error> {
        let _creation = self.docker.creation_lock().await?;
        let _mutation = self.mutation.lock().await;
        let _target = self.docker.guard("", &input.container_name).await?;
        self.create_locked(input, None).await
    }

    pub(super) async fn create_locked(
        &self,
        input: Request,
        execution: Option<&Active>,
    ) -> Result<Created, Error> {
        let mut rows = self.registry.read().await?;
        if rows
            .iter()
            .any(|row| row.container_name == input.container_name)
        {
            return Err(Error::new(409, "数据库容器已登记"));
        }
        if self
            .docker
            .find_created(&input.container_name)
            .await?
            .is_some()
        {
            return Err(Error::new(409, "同名容器已存在"));
        }
        if let Access::Public(port) = input.access {
            if self.docker.reserved_port(port) {
                return Err(Error::new(400, "宿主端口被面板保留"));
            }
            if self.docker.tcp_port_in_use(port).await? {
                return Err(Error(400, format!("宿主端口已被占用：{port}/tcp")));
            }
        }
        let images = self
            .docker
            .image_tags()
            .await
            .map_err(|_| Error::new(500, "读取本机镜像清单失败，未创建实例"))?;
        let reference = images
            .iter()
            .filter(|image| image_id(&image.id) == input.image_id)
            .flat_map(|image| &image.tags)
            .find(|reference| {
                has_tag(
                    std::slice::from_ref(reference),
                    input.engine(),
                    &input.version_tag,
                )
            })
            .ok_or_else(|| Error::new(409, "指定版本的数据库镜像尚未拉取"))?;
        let mut record = new_record(&input)?;
        // Check the bound before creating any Docker resources.
        self.registry.check_insert(&rows, &record)?;
        let volume_labels = json!({
            "elysian.database":"true",
            "elysian.database.engine":record.engine,
            "elysian.database.version":record.version_tag,
        });
        self.docker.ensure_network(input.network()).await?;
        journal(execution, "create-volume", &record, false)?;
        let volume_result = self
            .docker
            .create_volume(&record.volume_name, &volume_labels)
            .await;
        if !self
            .docker
            .volume(&record.volume_name)
            .await?
            .is_some_and(|facts| volume_matches(&facts["Labels"], &volume_labels))
        {
            volume_result?;
            return Err(Error::new(503, "数据库持久卷创建结果未确认"));
        }
        journal(execution, "create-volume", &record, true)?;
        journal(execution, "create-container", &record, false)?;
        let spec = input.spec(reference, &record, &volume_labels);
        let facts = match self
            .docker
            .create_container(&input.container_name, &spec)
            .await
        {
            CreateReceipt::Created(id) => self.docker.inspect(&id).await?,
            CreateReceipt::Unconfirmed => self.docker.find_created(&input.container_name).await?,
            CreateReceipt::Rejected(status) => {
                journal(execution, "create-container", &record, true)?;
                self.rollback_empty_volume(&record.volume_name, &volume_labels)
                    .await?;
                journal(execution, "rollback-instance", &record, true)?;
                return Err(if status.as_u16() == 409 {
                    Error::new(409, "同名容器已存在")
                } else {
                    Error::new(500, "创建数据库容器失败")
                });
            }
        }
        .filter(|facts| owns_container(facts, &record))
        .ok_or_else(|| Error::new(503, "数据库容器创建结果未确认，请核实容器和持久卷"))?;
        record.container_id = facts["Id"]
            .as_str()
            .expect("verified Docker identity")
            .into();
        journal(execution, "create-container", &record, true)?;
        if !matches_image(&facts, &input.image_id) {
            self.rollback_unstarted(&facts, &record, &volume_labels)
                .await?;
            journal(execution, "rollback-instance", &record, true)?;
            return Err(Error::new(
                409,
                "数据库容器镜像与所选镜像不一致，已撤销创建",
            ));
        }
        rows.push(record);
        let index = rows.len() - 1;
        if execution.is_some() {
            self.registry.write_confirmed(&rows).await?;
        } else if let Err(error) = self.registry.write(&rows).await {
            self.rollback_unstarted(&facts, &rows[index], &volume_labels)
                .await?;
            return Err(error);
        }

        let id = rows[index].container_id.clone();
        journal(execution, "start-container", &rows[index], false)?;
        let start = self.docker.start(&id, input.network()).await;
        let inspected = self
            .docker
            .inspect(&id)
            .await
            .ok()
            .flatten()
            .filter(|facts| {
                owns_container(facts, &rows[index]) && matches_image(facts, &input.image_id)
            });
        if execution.is_some()
            && start.is_err()
            && let Some(stopped) = inspected.as_ref().filter(|facts| !running(facts))
        {
            self.rollback_unstarted(stopped, &rows[index], &volume_labels)
                .await?;
            let record = rows.pop().expect("instance was registered at the end");
            self.registry.write_confirmed(&rows).await?;
            journal(execution, "start-container", &record, true)?;
            journal(execution, "rollback-instance", &record, true)?;
            return Err(Error::new(
                409,
                "数据库实例启动失败，已回读确认本次创建的容器与卷已删除",
            ));
        }
        let facts = inspected.filter(running).ok_or_else(|| {
            let reason = start
                .err()
                .map_or_else(|| "容器运行状态未确认".into(), |error| error.to_string());
            Error(
                503,
                format!(
                    "数据库创建未完成；容器 {} 已登记为待处理：{reason}；可在容器页修复后重新核对",
                    &id[..12]
                ),
            )
        })?;
        journal(execution, "start-container", &rows[index], true)?;
        rows[index].state = "active".into();
        if execution.is_some() {
            self.registry.write_confirmed(&rows).await?;
        } else {
            self.registry.write(&rows).await?;
        }
        let instance = self
            .project(&facts, &[&rows[index]], "")
            .await
            .ok_or_else(|| Error::new(500, "数据库容器投影失败"))?;
        let firewall_port = if let Access::Public(port) = input.access {
            Some(self.open_for_instance(&facts, &input, port).await)
        } else {
            None
        };
        Ok(Created {
            instance,
            firewall_port,
        })
    }

    async fn rollback_empty_volume(&self, volume: &str, labels: &Value) -> Result<(), Error> {
        let retained = || Error::new(503, "数据库创建失败，持久卷清理结果未确认");
        if let Some(facts) = self.docker.volume(volume).await.map_err(|_| retained())? {
            if !volume_matches(&facts["Labels"], labels) {
                return Err(retained());
            }
            let _ = self.docker.remove_volume(volume).await;
        }
        if self
            .docker
            .volume(volume)
            .await
            .is_ok_and(|facts| facts.is_none())
        {
            Ok(())
        } else {
            Err(retained())
        }
    }

    async fn rollback_unstarted(
        &self,
        facts: &Value,
        record: &Record,
        labels: &Value,
    ) -> Result<(), Error> {
        let id = &record.container_id;
        let retained = || Error::new(503, "数据库创建失败，容器清理结果未确认");
        let current = self.docker.inspect(id).await.map_err(|_| retained())?;
        if let Some(current) = current {
            if running(facts)
                || running(&current)
                || !owns_container(&current, record)
                || self.docker.protected(&current)
            {
                return Err(retained());
            }
            let _ = self.docker.remove_container(id).await;
            if !self
                .docker
                .inspect(id)
                .await
                .is_ok_and(|facts| facts.is_none())
            {
                return Err(retained());
            }
        }
        self.rollback_empty_volume(&record.volume_name, labels)
            .await
    }

    async fn open_for_instance(&self, facts: &Value, input: &Request, port: u16) -> PortOpening {
        let Some(firewall) = &self.firewall else {
            return PortOpening::unavailable(port);
        };
        let bound = super::ports(facts)
            .into_iter()
            .any(|binding| binding.is_public_tcp(input.engine.port(), port));
        if !bound {
            return PortOpening::failed(port, "Docker 未确认请求中的宿主端口绑定");
        }
        firewall
            .ensure_public_tcp(port, &format!("Elysian 数据库 {}", input.container_name))
            .await
    }
}

fn journal(
    execution: Option<&Active>,
    stage: &str,
    record: &Record,
    finished: bool,
) -> Result<(), Error> {
    if let Some(execution) = execution {
        execution
            .write(Write {
                stage: stage.into(),
                instance_id: record.container_id.clone(),
                volume: record.volume_name.clone(),
                finished,
                ..Write::default()
            })
            .map_err(|_| Error::new(503, "数据库部署写入证据保存失败"))?;
    }
    Ok(())
}

fn new_record(input: &Request) -> Result<Record, Error> {
    let failed = || Error::new(500, "生成数据库登记身份或凭据失败");
    let mut bytes = [0u8; 32];
    getrandom::fill(&mut bytes).map_err(|_| failed())?;
    let id = crate::random_id::uuid_v4().map_err(|_| failed())?;
    let volume_id = crate::random_id::uuid_v4().map_err(|_| failed())?;
    Ok(Record {
        id,
        name: input.container_name.clone(),
        container_name: input.container_name.clone(),
        engine: input.engine().into(),
        version_tag: input.version_tag.clone(),
        volume_name: format!("elysian-db-{volume_id}"),
        source: "managed".into(),
        access_scope: input.scope().into(),
        admin: Secret {
            username: input.engine.default_admin().into(),
            password: URL_SAFE_NO_PAD.encode(bytes),
        },
        state: "needs-attention".into(),
        created_at: now(),
        resource_tier: input.tier.map_or("", |tier| tier.name).into(),
        ..Record::default()
    })
}

fn owns_container(facts: &Value, record: &Record) -> bool {
    let labels = &facts["Config"]["Labels"];
    facts["Id"].as_str().is_some_and(hex_id)
        && name(facts) == record.container_name
        && labels["elysian.managed"] == "true"
        && labels["elysian.database"] == "true"
        && labels["elysian.database.engine"] == record.engine
        && labels["elysian.database.version"] == record.version_tag
        && labels["elysian.database.volume"] == record.volume_name
        && mounted(facts, &record.volume_name)
}

fn matches_image(facts: &Value, expected: &str) -> bool {
    facts["Image"]
        .as_str()
        .is_some_and(|id| image_id(id) == expected)
}

fn volume_matches(actual: &Value, expected: &Value) -> bool {
    [
        "elysian.database",
        "elysian.database.engine",
        "elysian.database.version",
    ]
    .iter()
    .all(|key| actual[*key] == expected[*key])
}
