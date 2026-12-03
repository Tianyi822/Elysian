use super::{
    Container, Docker, Error, Image, MAX_JSON, Result, Service, encode_id, query, valid_web_id,
    views,
};
use crate::{maintenance::Permit, platform::capacity::HostCapacity, task_records::hex_id};
use axum::http::{Method, StatusCode};
use elysian_go_compat::escape_json_for_go;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::time::Duration;
use tokio::time::timeout;

const RESTRICTED_MEMORY: u64 = 512 << 20;
const CREATE_DIGEST: &str = "elysian.agent.create-digest";

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct RestrictedInput {
    name: String,
    image: String,
    request_id: String,
}

impl RestrictedInput {
    pub(crate) fn parse(raw: &str) -> std::result::Result<Self, &'static str> {
        let input = serde_json::from_str::<Self>(raw)
            .map_err(|_| "安全模板需要固定名称、镜像摘要和请求标识")?;
        if input.name.len() > 64
            || !valid_web_id(&input.name)
            || !hex_id(&input.request_id)
            || pinned_reference(&input.image).is_none()
        {
            return Err("安全模板需要固定名称、镜像摘要和请求标识");
        }
        Ok(input)
    }

    fn digest(&self) -> String {
        let raw = serde_json::to_string(self).expect("serializable restricted container input");
        format!("{:x}", Sha256::digest(escape_json_for_go(&raw)))
    }
}

pub(super) fn pinned_reference(reference: &str) -> Option<(&str, &str, &str)> {
    let (reference, digest) = reference.rsplit_once("@sha256:")?;
    if !hex_id(digest)
        || !reference
            .as_bytes()
            .first()
            .is_some_and(u8::is_ascii_alphanumeric)
        || !reference
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b"._:/-".contains(&b))
    {
        return None;
    }
    let (name, tag) = reference
        .rsplit_once(':')
        .filter(|(_, tag)| !tag.contains('/'))
        .unwrap_or((reference, ""));
    Some((name, if tag.is_empty() { "latest" } else { tag }, digest))
}

impl Docker {
    pub(crate) async fn create_restricted(
        &self,
        input: RestrictedInput,
        capacity: HostCapacity,
        permit: Option<Permit>,
        authorize: impl Future<Output = Result<()>> + Send + 'static,
    ) -> Result<Container> {
        let docker = self.clone();
        self.track_mutation(permit, async move {
            docker
                .service()
                .expect("Docker readiness is fixed")
                .create_restricted(input, capacity, authorize)
                .await
        })
        .await
    }
}

impl Service {
    async fn create_restricted(
        &self,
        input: RestrictedInput,
        capacity: HostCapacity,
        authorize: impl Future<Output = Result<()>>,
    ) -> Result<Container> {
        let store = self
            .mutations
            .as_ref()
            .expect("container creation is configured");
        let _creation = store.creation.lock().await;
        if self.stop.is_cancelled() || self.panel_runtime() == "unknown" {
            return Err(Error::rejected("面板容器身份未核实或容器操作服务已停止"));
        }
        let (_name, _database) = self
            .guard_container_mutation("", &input.name)
            .await
            .map_err(|error| Error::rejected(error.to_string()))?;
        let digest = input.digest();
        let existing = self
            .write_request(
                Method::GET,
                &format!("/containers/{}/json", encode_id(&input.name)),
            )
            .await?;
        let id = match existing.status {
            StatusCode::OK => {
                if existing.value["Config"]["Labels"][CREATE_DIGEST] != digest {
                    return Err(Error::rejected("容器名称已被其他请求使用"));
                }
                let id = existing.value["Id"]
                    .as_str()
                    .filter(|id| hex_id(id))
                    .ok_or_else(|| Error::message("容器创建回执格式无效"))?;
                let canonical = self.inspect_for_mutation(id).await?;
                self.check_restricted_identity(&canonical.value, id, &input.name, &digest)?;
                return views::container(&canonical.value, &canonical.body, self.self_id());
            }
            StatusCode::NOT_FOUND => {
                let report = tokio::task::spawn_blocking(move || capacity.sample())
                    .await
                    .map_err(|_| Error::rejected("采样宿主容量失败，未创建容器"))?;
                report
                    .require_container(" 该容器", RESTRICTED_MEMORY)
                    .map_err(Error::rejected)?;
                let image = format!("sha256:{}", self.resolve_agent_image(&input.image).await?.id);
                let record = self
                    .write_request(Method::GET, &format!("/images/{}/json", encode_id(&image)))
                    .await?;
                let config = &record.value["Config"];
                if record.status != StatusCode::OK
                    || record.value["Id"] != image
                    || !config.is_object()
                {
                    return Err(Error::message("读取镜像配置失败"));
                }
                if config["Volumes"]
                    .as_object()
                    .is_some_and(|volumes| !volumes.is_empty())
                {
                    return Err(Error::rejected("安全模板不允许镜像声明匿名卷"));
                }
                authorize.await?;
                let body = json!({
                    "Image":image, "User":"65532:65532", "Healthcheck":{"Test":["NONE"]},
                    "Labels":{"elysian.managed":"true","elysian.agent.template":"restricted-v1",
                        (CREATE_DIGEST):digest},
                    "HostConfig":{"NetworkMode":"none", "ReadonlyRootfs":true, "CapDrop":["ALL"],
                        "SecurityOpt":["no-new-privileges:true"], "PidsLimit":128,
                        "Memory":RESTRICTED_MEMORY, "NanoCpus":1_000_000_000,
                        "Tmpfs":{"/tmp":"rw,nosuid,nodev,noexec,size=64m,mode=1777"},
                        "RestartPolicy":{"Name":"no"}}
                });
                let args = query(&[("name", &input.name)]);
                let response = timeout(
                    Duration::from_secs(30),
                    self.engine.json_request_body(
                        Method::POST,
                        &format!("/containers/create?{args}"),
                        MAX_JSON,
                        Some(body.to_string().into()),
                    ),
                )
                .await
                .map_err(|_| Error::message("安全模板创建结果未确认"))??;
                response.value["Id"]
                    .as_str()
                    .filter(|id| response.status == StatusCode::CREATED && hex_id(id))
                    .map(str::to_owned)
                    .ok_or_else(|| Error::message("安全模板创建结果未确认"))?
            }
            _ => return Err(Error::message("查询容器名称占用失败")),
        };
        let _id = store.reserve(&id)?;
        let before = self.inspect_for_mutation(&id).await?;
        self.check_restricted_identity(&before.value, &id, &input.name, &digest)
            .map_err(|error| Error::message(error.to_string()))?;
        let status = self
            .write_request(Method::POST, &format!("/containers/{id}/start"))
            .await?
            .status;
        if !matches!(
            status,
            StatusCode::OK | StatusCode::NO_CONTENT | StatusCode::NOT_MODIFIED
        ) {
            return Err(Error::message(format!(
                "容器启动失败（HTTP {}）",
                status.as_u16()
            )));
        }
        let after = self.inspect_for_mutation(&id).await?;
        self.check_restricted_identity(&after.value, &id, &input.name, &digest)
            .map_err(|error| Error::message(error.to_string()))?;
        views::container(&after.value, &after.body, self.self_id())
    }

    pub(super) async fn resolve_agent_image(&self, reference: &str) -> Result<Image> {
        let (name, tag, digest) = pinned_reference(reference)
            .ok_or_else(|| Error::rejected("服务容器镜像引用必须带 sha256 摘要"))?;
        let tagged = format!("{name}:{tag}");
        let mut matches = self.images().await?.into_iter().filter(|image| {
            hex_id(&image.id)
                && image.matches_digest(digest)
                && (image.name.eq_ignore_ascii_case(name) && image.tag.eq_ignore_ascii_case(tag)
                    || image
                        .other_tags
                        .iter()
                        .any(|candidate| candidate.eq_ignore_ascii_case(&tagged)))
        });
        let image = matches.next().ok_or_else(|| {
            Error::rejected(
                "服务容器只使用本机已存在的固定摘要镜像；请先用 docker_image_pull 拉取后重试",
            )
        })?;
        if matches.next().is_some() {
            return Err(Error::rejected(
                "本机存在多个匹配该摘要的镜像，无法唯一钉死",
            ));
        }
        Ok(image)
    }

    fn check_restricted_identity(
        &self,
        inspect: &Value,
        id: &str,
        name: &str,
        digest: &str,
    ) -> Result<()> {
        let labels = &inspect["Config"]["Labels"];
        if inspect["Id"] != id
            || inspect["Name"].as_str().map(|s| s.trim_start_matches('/')) != Some(name)
            || labels[CREATE_DIGEST] != digest
            || labels["elysian.agent.template"] != "restricted-v1"
        {
            return Err(Error::rejected("安全模板容器身份不匹配"));
        }
        self.check_agent_lifecycle_target(inspect, true)
    }
}
