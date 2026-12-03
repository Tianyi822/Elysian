mod credentials;

pub(super) use credentials::read_credentials;

use super::{
    Docker, Error, Image, Result, Service,
    agent_creation::pinned_reference,
    container_operations::{DOMAIN, Task, access},
    encode_id, query, valid_web_id, views,
};
use crate::{
    firewall::{PortOpening, Service as Firewall},
    maintenance::Permit,
    platform::capacity::{HostCapacity, ResourceTier},
    task_records::{Identity, Reference, State, hex_id, id_for_request},
};
use axum::http::{Method, StatusCode};
use elysian_go_compat::escape_json_for_go;
use serde::{Deserialize, Serialize};
use serde_json::{
    Value, json,
    value::{RawValue, to_raw_value},
};
use sha2::{Digest, Sha256};
use std::{collections::HashSet, time::Duration};
use tokio::sync::oneshot;

const NETWORK: &str = "elysian-agent-net";
const TEMPLATE: &str = "service-v1";
const DIGEST: &str = "elysian.agent.create-digest";
const CREATE_REJECTED: &str = "docker-container-create-rejected";
const START_FAILED: &str = "服务容器启动失败，常见原因是宿主端口被占用或镜像入口异常";
const UNKNOWN: &str = "容器操作结果未确认，请核实实际状态，禁止自动重试";

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct Input {
    name: String,
    image: String,
    request_id: String,
    resource_tier: String,
    network_scope: String,
    #[serde(default, deserialize_with = "integer")]
    port: i64,
    #[serde(default, deserialize_with = "integer")]
    host_port: i64,
    credentials: Option<Vec<String>>,
    env: Option<Vec<String>>,
    volumes: Option<Vec<String>>,
}

fn integer<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> std::result::Result<i64, D::Error> {
    let raw = Box::<RawValue>::deserialize(deserializer)?;
    crate::json_number::exact_integer(raw.get())
        .ok_or_else(|| serde::de::Error::custom("端口必须是可表示的整数"))
}

impl Input {
    pub(crate) fn parse(raw: &str) -> std::result::Result<Self, &'static str> {
        let input: Self = serde_json::from_str(raw).map_err(|_| "服务容器参数无效")?;
        if input.name.len() > 64
            || !valid_web_id(&input.name)
            || !hex_id(&input.request_id)
            || pinned_reference(&input.image).is_none()
        {
            return Err("服务容器需要固定名称、镜像摘要和请求标识");
        }
        Ok(input)
    }

    fn identity(&self) -> Identity {
        let raw = serde_json::to_string(self).expect("serializable service container input");
        Identity {
            id: id_for_request(DOMAIN, &self.request_id),
            request_id: self.request_id.clone(),
            target: format!("name:{}", self.name),
            digest: format!("{:x}", Sha256::digest(escape_json_for_go(&raw))),
        }
    }

    pub(crate) fn reference(&self) -> Reference {
        self.identity().reference(DOMAIN)
    }

    fn validate(&self, reserved: &[u16]) -> Result<&'static ResourceTier> {
        let invalid = Error::rejected;
        let tier = ResourceTier::named(&self.resource_tier)
            .ok_or_else(|| invalid("资源档位必须是 small、medium 或 large"))?;
        match self.network_scope.as_str() {
            "container-net" | "localhost" | "any-host" => {}
            _ => {
                return Err(invalid(
                    "网络档位必须是 container-net、localhost 或 any-host",
                ));
            }
        }
        if self.network_scope != "container-net" && port_number(self.port).is_none() {
            return Err(invalid("映射宿主端口的网络档必须声明 1-65535 的容器端口"));
        }
        if self.network_scope == "any-host" {
            let port = port_number(self.host_port)
                .ok_or_else(|| invalid("任意主机访问必须指定有效宿主端口"))?;
            if reserved.contains(&port) {
                return Err(invalid("宿主端口被面板保留"));
            }
        }
        let mut seen = HashSet::new();
        let credentials = self.credentials.as_deref().unwrap_or_default();
        if credentials.len() > 8 {
            return Err(invalid("凭据变量最多 8 项"));
        }
        if credentials
            .iter()
            .any(|name| !variable(name) || !seen.insert(name.as_str()))
        {
            return Err(invalid("凭据变量名必须是大写字母、数字与下划线且不重复"));
        }
        let env = self.env.as_deref().unwrap_or_default();
        if env.len() > 16 {
            return Err(invalid("非凭据环境变量最多 16 项"));
        }
        for entry in env {
            let (key, _) = entry
                .split_once('=')
                .filter(|(key, _)| entry.len() <= 512 && variable(key))
                .ok_or_else(|| invalid("环境变量必须是 KEY=VALUE 且每项不超过 512 字节"))?;
            if !seen.insert(key) {
                return Err(invalid("环境变量键与凭据变量不得重复"));
            }
        }
        let volumes = self.volumes.as_deref().unwrap_or_default();
        if volumes.len() > 2 {
            return Err(invalid("持久卷挂载点最多 2 个"));
        }
        if volumes.iter().any(|path| {
            path.len() > 128
                || path.len() < 2
                || !path.starts_with('/')
                || !path
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"._/-".contains(&b))
        }) {
            return Err(invalid("卷挂载点必须是容器内绝对路径"));
        }
        Ok(tier)
    }
}

fn variable(name: &str) -> bool {
    name.len() <= 64
        && name.as_bytes().first().is_some_and(u8::is_ascii_uppercase)
        && name
            .bytes()
            .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_')
}

fn port_number(port: i64) -> Option<u16> {
    u16::try_from(port).ok().filter(|port| *port != 0)
}

fn official_database(image: &Image) -> Option<&'static str> {
    fn repository(name: &str) -> Option<&'static str> {
        let name = name.to_ascii_lowercase();
        match name
            .strip_prefix("docker.io/library/")
            .or_else(|| name.strip_prefix("library/"))
            .unwrap_or(&name)
        {
            "mysql" => Some("mysql"),
            "mariadb" => Some("mariadb"),
            "redis" => Some("redis"),
            _ => None,
        }
    }
    repository(&image.name).or_else(|| {
        image
            .other_tags
            .iter()
            .find_map(|tag| tag.rsplit_once(':').and_then(|(name, _)| repository(name)))
    })
}

pub(crate) struct CreationPolicy {
    pub(crate) capacity: HostCapacity,
    pub(crate) firewall: Option<Firewall>,
    pub(crate) background: bool,
}

enum Failure {
    Preflight(&'static str, String),
    RolledBack(&'static str),
    Unknown,
}

impl Failure {
    fn rejected(message: impl Into<String>) -> Self {
        Self::Preflight(CREATE_REJECTED, message.into())
    }

    fn report(self, task: &mut Task) {
        match self {
            Self::Preflight(code, message) => {
                task.state = State::Failed;
                task.stage = "preflight-rejected".into();
                task.error_code = code.into();
                task.message = message;
            }
            Self::RolledBack(message) => {
                task.state = State::Failed;
                task.error_code = "docker-container-create-rolled-back".into();
                task.message = format!("{message}，已回滚并删除本次创建的容器与卷");
            }
            Self::Unknown => {
                task.state = State::Unknown;
                task.error_code = "docker-container-operation-unknown".into();
                task.message = UNKNOWN.into();
            }
        }
    }

    fn synchronous(self) -> Error {
        match self {
            Self::Preflight(_, message) => Error::rejected(message),
            Self::RolledBack(message) => {
                Error::message(format!("{message}，已回滚并删除本次创建的容器与卷"))
            }
            Self::Unknown => Error::message(UNKNOWN),
        }
    }
}

impl Docker {
    pub(crate) async fn create_agent_service(
        &self,
        input: Input,
        policy: CreationPolicy,
        permit: Option<Permit>,
        authorize: impl Future<Output = Result<()>> + Send + 'static,
    ) -> Result<Value> {
        let docker = self.clone();
        let (sender, receiver) = oneshot::channel();
        drop(self.start_mutation(permit, async move {
            let Some(service) = docker.service() else {
                let _ = sender.send(Err(Error::rejected("Docker 能力未配置")));
                return;
            };
            service
                .submit_service(input, policy, authorize, sender)
                .await;
        })?);
        receiver.await.map_err(|_| Error::message(UNKNOWN))?
    }
}

impl Service {
    async fn submit_service(
        &self,
        input: Input,
        policy: CreationPolicy,
        authorize: impl Future<Output = Result<()>>,
        sender: oneshot::Sender<Result<Value>>,
    ) {
        let store = self
            .mutations
            .as_ref()
            .expect("container creation is configured");
        let mut task = Task::accepted(input.identity());
        let prior = async || {
            let (store, reference) = (store.clone(), task.reference());
            access(move || store.container_operation(&reference))
                .await
                .map_err(|error| Error::rejected(error.to_string()))
        };
        let admission = async {
            authorize.await?;
            if policy.background && let Some(prior) = prior().await? {
                return Ok(Err(prior));
            }
            let tier = input.validate(&self.policy.reserved_ports)?;
            if policy.background {
                check_capacity(&policy.capacity, tier).await.map_err(Failure::synchronous)?;
                if let Some(port) = port_number(input.host_port).filter(|_| input.network_scope == "any-host") {
                    let bindings = self.engine.running_ports().await
                        .map_err(|_| Error::rejected("查询宿主端口占用失败，未创建容器"))?;
                    if bindings.iter().any(|binding| binding.protocol == "tcp" && binding.host_port == port) {
                        return Err(Error::rejected(format!("宿主端口已被占用：{port}/tcp，未创建容器；请与用户确认更换端口或释放该端口")));
                    }
                }
                let image = self.resolve_agent_image(&input.image).await
                    .map_err(|error| Error::rejected(error.to_string()))?;
                if let Some(repository) = official_database(&image) {
                    return Err(Error::rejected(format!(
                        "官方数据库镜像 {repository} 的部署请使用 database_provision：它优先复用版本匹配的现有实例，没有时新建受管实例并登记凭据；不要用服务容器模板部署数据库"
                    )));
                }
            }
            let admission = store.service_admission.lock().await;
            if policy.background && let Some(prior) = prior().await? {
                return Ok(Err(prior));
            }
            if self.stop.is_cancelled() || self.panel_runtime() == "unknown" {
                return Err(Error::rejected("面板容器身份未核实或容器操作服务已停止"));
            }
            let target = self.guard_container_mutation("", &input.name).await
                .map_err(|error| Error::rejected(error.to_string()))?;
            let active = if policy.background {
                let (store, accepted) = (store.clone(), task.clone());
                Some(access(move || store.accept_operation(&accepted)).await.map_err(|_| Error::message(UNKNOWN))?)
            } else {
                None
            };
            drop(admission);
            Ok(Ok((target, active, tier)))
        }.await;
        let (_target, active, tier) = match admission {
            Ok(Ok(admitted)) => admitted,
            Ok(Err(prior)) => {
                let _ = sender.send(Ok(submission(prior)));
                return;
            }
            Err(error) => {
                let _ = sender.send(Err(error));
                return;
            }
        };
        let Some(active) = active else {
            let result = self.run_service(&input, tier, &policy, None).await;
            let _ = sender.send(result.map_err(Failure::synchronous));
            return;
        };
        let _ = sender.send(Ok(submission(task.clone())));
        task.stage = "dispatched".into();
        if store.persist_agent_operation(&task).await.is_err() {
            return;
        }
        let result = tokio::select! {
            biased;
            () = active.cancel.cancelled() => Err(Failure::Unknown),
            result = tokio::time::timeout(Duration::from_secs(600), self.run_service(&input, tier, &policy, Some(&mut task))) => {
                result.unwrap_or(Err(Failure::Unknown))
            }
        };
        match result {
            Ok(value) => {
                task.state = State::Succeeded;
                task.stage = "completed".into();
                task.result =
                    Some(to_raw_value(&value).expect("serializable service container receipt"));
            }
            Err(failure) => failure.report(&mut task),
        }
        let _ = store.persist_agent_operation(&task).await;
    }

    async fn run_service(
        &self,
        input: &Input,
        tier: &ResourceTier,
        policy: &CreationPolicy,
        mut task: Option<&mut Task>,
    ) -> std::result::Result<Value, Failure> {
        let store = self
            .mutations
            .as_ref()
            .expect("container creation is configured");
        let _creation = store.creation.lock().await;
        let digest = input.identity().digest;
        let target = format!("/containers/{}", encode_id(&input.name));
        let before = self
            .write_request(Method::GET, &format!("{target}/json"))
            .await
            .map_err(|_| Failure::rejected("查询容器名称占用失败，未创建容器"))?;
        if before.status == StatusCode::OK {
            let id = service_id(&before.value, &digest)
                .ok_or_else(|| Failure::rejected("容器名称已被其他请求使用"))?;
            let canonical = self
                .inspect_for_mutation(id)
                .await
                .map_err(|_| Failure::rejected("无法确认既有容器身份"))?;
            if service_id(&canonical.value, &digest) != Some(id)
                || self
                    .check_agent_lifecycle_target(&canonical.value, true)
                    .is_err()
            {
                return Err(Failure::rejected("无法确认既有容器的服务模板身份"));
            }
            let path = store.agent_credentials.clone();
            let name = input.name.clone();
            let record = access(move || credentials::find(&path, &name))
                .await
                .map_err(|_| Failure::rejected("读取服务容器凭据登记失败"))?;
            if record.is_none() {
                return Err(Failure::rejected("服务容器登记缺失，无法核对凭据"));
            }
            return self.service_receipt(id, input, policy, &digest).await;
        }
        if before.status != StatusCode::NOT_FOUND {
            return Err(Failure::rejected("查询容器名称占用失败，未创建容器"));
        }
        check_capacity(&policy.capacity, tier).await?;
        let image = self
            .resolve_agent_image(&input.image)
            .await
            .map_err(|error| {
                if error.status().is_client_error() {
                    Failure::rejected(error.to_string())
                } else {
                    Failure::rejected("读取本机镜像清单失败，未创建容器")
                }
            })?;
        if policy.background && official_database(&image).is_some() {
            return Err(Failure::rejected(
                "官方数据库镜像的部署请使用 database_provision",
            ));
        }
        let path = store.agent_credentials.clone();
        let name = input.name.clone();
        let names = input.credentials.clone().unwrap_or_default();
        let mut record = access(move || credentials::prepare(&path, name, &names))
            .await
            .map_err(|_| Failure::rejected("读取或生成服务容器凭据失败，未创建容器"))?;
        let mounts = input.volumes.as_deref().unwrap_or_default();
        let mut volumes = Vec::with_capacity(mounts.len());
        for index in 0..mounts.len() {
            let name = format!("elysian-agent-{index}-{}", input.request_id);
            volumes.push(name.clone());
            if let Some(task) = task.as_deref_mut() {
                task.attempted_volumes.clone_from(&volumes);
                store
                    .persist_agent_operation(task)
                    .await
                    .map_err(|_| Failure::Unknown)?;
            }
            let response = self
                .service_post(
                    "/volumes/create",
                    &json!({"Name":name,
                "Labels":{"elysian.managed":"true","elysian.agent":"true",(DIGEST):digest}}),
                )
                .await;
            if !response.as_ref().is_ok_and(|response| {
                matches!(response.status, StatusCode::CREATED | StatusCode::OK)
            }) {
                return Err(self
                    .rollback_service(
                        None,
                        &digest,
                        &volumes,
                        response.is_err(),
                        "创建服务持久卷失败",
                    )
                    .await);
            }
            let verified = self
                .write_request(Method::GET, &format!("/volumes/{name}"))
                .await
                .is_ok_and(|response| owns_volume(&response, &name, &digest));
            if !verified {
                return Err(self
                    .rollback_service(None, &digest, &volumes, false, "无法核实服务持久卷归属")
                    .await);
            }
        }
        if input.network_scope == "container-net" && self.ensure_service_network().await.is_err() {
            return Err(self
                .rollback_service(None, &digest, &volumes, true, "创建 Agent 共享网络失败")
                .await);
        }

        let mut env = input.env.clone().unwrap_or_default();
        for name in input.credentials.iter().flatten() {
            env.push(format!("{name}={}", record.credentials[name]));
        }
        let mut spec = json!({
            "Image":format!("sha256:{}", image.id), "Env":(!env.is_empty()).then_some(env),
            "Labels":{"elysian.managed":"true","elysian.agent.template":TEMPLATE,(DIGEST):digest},
            "HostConfig":{"RestartPolicy":{"Name":"unless-stopped"},"PidsLimit":256,
                "Memory":tier.memory_bytes,"NanoCpus":tier.nano_cpus}
        });
        let host = &mut spec["HostConfig"];
        if !volumes.is_empty() {
            host["Mounts"] = Value::Array(
                mounts
                    .iter()
                    .zip(&volumes)
                    .map(|(mount, volume)| json!({"Type":"volume","Source":volume,"Target":mount}))
                    .collect(),
            );
        }
        if input.network_scope == "container-net" {
            spec["NetworkingConfig"] = json!({"EndpointsConfig":{(NETWORK):{}}});
        } else {
            let key = format!("{}/tcp", input.port);
            let (ip, port) = if input.network_scope == "any-host" {
                ("0.0.0.0", input.host_port.to_string())
            } else {
                ("127.0.0.1", String::new())
            };
            host["PortBindings"] = json!({(&key):[{"HostIp":ip,"HostPort":port}]});
            spec["ExposedPorts"] = json!({(&key):{}});
        }
        let route = format!("/containers/create?{}", query(&[("name", &input.name)]));
        let response = self.service_post(&route, &spec).await;
        let Some(id) = response
            .as_ref()
            .ok()
            .filter(|response| response.status == StatusCode::CREATED)
            .and_then(|response| response.value["Id"].as_str().filter(|id| hex_id(id)))
        else {
            let message = if response
                .as_ref()
                .is_ok_and(|response| response.status == StatusCode::CREATED)
            {
                "容器创建回执无效"
            } else {
                "服务容器创建失败"
            };
            return Err(self
                .rollback_service(
                    Some(&input.name),
                    &digest,
                    &volumes,
                    response.is_err(),
                    message,
                )
                .await);
        };
        let _canonical = store.reserve(id).map_err(|_| Failure::Unknown)?;
        let owned = self.inspect_for_mutation(id).await.is_ok_and(|before| {
            service_id(&before.value, &digest) == Some(id)
                && self
                    .check_agent_lifecycle_target(&before.value, true)
                    .is_ok()
                && before.value["State"]["Paused"] != true
        });
        if !owned {
            return Err(self
                .rollback_service(Some(id), &digest, &volumes, false, START_FAILED)
                .await);
        }
        let started = self
            .write_request(Method::POST, &format!("/containers/{id}/start"))
            .await;
        if !started.is_ok_and(|response| {
            matches!(
                response.status,
                StatusCode::OK | StatusCode::NO_CONTENT | StatusCode::NOT_MODIFIED
            )
        }) {
            return Err(self
                .rollback_service(Some(id), &digest, &volumes, false, START_FAILED)
                .await);
        }
        let verified = self.inspect_for_mutation(id).await.is_ok_and(|after| {
            service_id(&after.value, &digest) == Some(id)
                && views::container(&after.value, &after.body, self.self_id()).is_ok()
        });
        if !verified {
            return Err(self
                .rollback_service(Some(id), &digest, &volumes, false, START_FAILED)
                .await);
        }
        record.container_id = id.into();
        record.volume_names = volumes;
        record.network_scope.clone_from(&input.network_scope);
        record.host_port = input.host_port;
        record.port = input.port;
        record.resource_tier.clone_from(&input.resource_tier);
        record.container_path = mounts.to_vec();
        record.created_at = credentials::now();
        let store = store.clone();
        access(move || {
            let _write = store.agent_credentials_write.lock().unwrap();
            credentials::save(&store.agent_credentials, record)
        })
        .await
        .map_err(|_| Failure::Unknown)?;
        self.service_receipt(id, input, policy, &digest).await
    }

    async fn service_post(&self, path: &str, spec: &Value) -> Result<super::Response> {
        tokio::time::timeout(
            Duration::from_secs(60),
            self.engine.json_request_body(
                Method::POST,
                path,
                64 << 10,
                Some(spec.to_string().into()),
            ),
        )
        .await
        .map_err(|_| Error::message(UNKNOWN))?
    }

    async fn ensure_service_network(&self) -> Result<()> {
        let response = self
            .write_request(Method::GET, &format!("/networks/{NETWORK}"))
            .await?;
        if response.status == StatusCode::OK {
            return Ok(());
        }
        if response.status == StatusCode::NOT_FOUND {
            let response = self
                .service_post(
                    "/networks/create",
                    &json!({"Name":NETWORK,
                "Labels":{"elysian.agent.network":"true"}}),
                )
                .await?;
            if matches!(response.status, StatusCode::CREATED | StatusCode::OK) {
                return Ok(());
            }
        }
        Err(Error::message("创建 Agent 共享网络失败"))
    }

    async fn rollback_service(
        &self,
        container: Option<&str>,
        digest: &str,
        volumes: &[String],
        uncertain: bool,
        message: &'static str,
    ) -> Failure {
        let mut verified = true;
        if let Some(target) = container {
            let route = format!("/containers/{}", encode_id(target));
            let query = format!("{route}/json");
            verified = match self.write_request(Method::GET, &query).await {
                Ok(response) if response.status == StatusCode::NOT_FOUND => true,
                Ok(response) if response.status == StatusCode::OK => {
                    if let Some(id) = service_id(&response.value, digest)
                        .filter(|id| !hex_id(target) || *id == target)
                    {
                        self.remove_service_resource(
                            &format!("/containers/{id}?force=1&v=1"),
                            &format!("/containers/{id}/json"),
                        )
                        .await
                    } else {
                        false
                    }
                }
                _ => false,
            };
        }
        for name in volumes {
            let route = format!("/volumes/{name}");
            let gone = match self.write_request(Method::GET, &route).await {
                Ok(response) if response.status == StatusCode::NOT_FOUND => true,
                Ok(response) if owns_volume(&response, name, digest) => {
                    self.remove_service_resource(&route, &route).await
                }
                _ => false,
            };
            verified &= gone;
        }
        if verified && !uncertain {
            Failure::RolledBack(message)
        } else {
            Failure::Unknown
        }
    }

    async fn remove_service_resource(&self, delete: &str, read: &str) -> bool {
        self.write_request(Method::DELETE, delete)
            .await
            .is_ok_and(|response| {
                matches!(
                    response.status,
                    StatusCode::NO_CONTENT | StatusCode::NOT_FOUND
                )
            })
            && self
                .write_request(Method::GET, read)
                .await
                .is_ok_and(|response| response.status == StatusCode::NOT_FOUND)
    }

    async fn service_receipt(
        &self,
        id: &str,
        input: &Input,
        policy: &CreationPolicy,
        digest: &str,
    ) -> std::result::Result<Value, Failure> {
        let response = self
            .inspect_for_mutation(id)
            .await
            .map_err(|_| Failure::Unknown)?;
        if service_id(&response.value, digest) != Some(id) {
            return Err(Failure::Unknown);
        }
        let container = views::container(&response.value, &response.body, self.self_id())
            .map_err(|_| Failure::Unknown)?;
        let mut names = input.credentials.clone().filter(|names| !names.is_empty());
        if let Some(names) = &mut names {
            names.sort();
        }
        let mut receipt = json!({"container":container.summary(),"credentials":names,
            "volumes":input.volumes.as_ref().filter(|paths| !paths.is_empty()),
            "networkScope":input.network_scope,"port":input.port,"hostPort":input.host_port,
            "resourceTier":input.resource_tier});
        if input.network_scope == "any-host" {
            let port = port_number(input.host_port).expect("validated any-host port");
            let outcome = if let Some(firewall) = &policy.firewall {
                firewall
                    .ensure_public_tcp(port, &format!("Agent 服务容器 {}", input.name))
                    .await
            } else {
                PortOpening::unavailable(port)
            };
            receipt["firewallPort"] =
                serde_json::to_value(outcome).expect("serializable firewall receipt");
        }
        Ok(receipt)
    }
}

fn service_id<'a>(value: &'a Value, digest: &str) -> Option<&'a str> {
    let labels = &value["Config"]["Labels"];
    value["Id"].as_str().filter(|id| {
        hex_id(id) && labels[DIGEST] == digest && labels["elysian.agent.template"] == TEMPLATE
    })
}

fn owns_volume(response: &super::Response, name: &str, digest: &str) -> bool {
    response.status == StatusCode::OK
        && response.value["Name"] == name
        && response.value["Labels"][DIGEST] == digest
}

fn submission(task: Task) -> Value {
    json!({"task":task.reference(),"value":task.public()})
}

async fn check_capacity(
    capacity: &HostCapacity,
    tier: &ResourceTier,
) -> std::result::Result<(), Failure> {
    let capacity = capacity.clone();
    let report = tokio::task::spawn_blocking(move || capacity.sample())
        .await
        .map_err(|_| Failure::rejected("采样宿主容量失败，未创建容器"))?;
    report
        .require_container(&format!(" {} 档", tier.name), tier.memory_bytes)
        .map_err(|message| Failure::Preflight("docker-resource-insufficient", message))
}
