use super::{
    Error, Image, MAX_JSON, Result, Service, encode_id, pull_progress, query, registry, views,
};
use axum::http::{Method, StatusCode};
use futures_util::{StreamExt, TryStreamExt, stream};
use pull_progress::{Failure as PullFailure, Mode as PullMode};
use serde_json::Value;
use std::time::Duration;
use tokio::{sync::mpsc, time::timeout};

const ACTION_LIMIT: Duration = Duration::from_secs(30);
const PULL_LIMIT: Duration = Duration::from_secs(15 * 60);
const IMAGE_MISSING: &str = "镜像不存在，删除失败";

impl Service {
    pub(crate) async fn pull_image(
        &self,
        body: &Value,
        output: Option<&mpsc::Sender<pull_progress::Progress>>,
    ) -> Result<Image> {
        self.pull_in_mode(body, output, PullMode::Web)
            .await
            .map_err(PullFailure::error)
    }

    pub(super) async fn pull_in_mode(
        &self,
        body: &Value,
        output: Option<&mpsc::Sender<pull_progress::Progress>>,
        mode: PullMode,
    ) -> std::result::Result<Image, PullFailure> {
        let _single = self.image_pull.try_lock().map_err(|_| {
            PullFailure::Confirmed(Error::http(StatusCode::CONFLICT, "已有镜像正在拉取"))
        })?;
        let limit = if mode == PullMode::Agent {
            Duration::from_secs(2 * 60 * 60)
        } else {
            PULL_LIMIT
        };
        tokio::select! {
            biased;
            _ = self.stop.cancelled() => Err(Error::message("拉取已取消").into()),
            result = timeout(limit, self.pull_inner(body, output, mode)) => result
                .map_err(|_| PullFailure::Deadline)?,
        }
    }

    async fn pull_inner(
        &self,
        body: &Value,
        output: Option<&mpsc::Sender<pull_progress::Progress>>,
        mode: PullMode,
    ) -> std::result::Result<Image, PullFailure> {
        let (input, reference) = async {
            let input = PullInput::parse(body)?;
            let embedded = embedded_registry(&input.name);
            if input.registry.is_some() && embedded.is_some() {
                return Err(Error::invalid_request("镜像源与引用中的仓库地址请只填一处"));
            }
            pull_progress::status(output, "preparing", "正在检查本地镜像").await?;
            let expected = format!("{}:{}", input.name, input.tag);
            if self
                .images()
                .await?
                .iter()
                .any(|image| image.has_primary_tag(&input.name, &input.tag))
            {
                return Err(Error::invalid_request(format!("镜像已存在：{expected}")));
            }
            let mut reference = expected;
            if let Some(registry) = input.registry.or(embedded) {
                pull_progress::status(output, "preparing", "正在校验镜像源").await?;
                let registry = registry::allow_image_registry(registry).await?;
                if input.registry.is_some() {
                    let name = if input.name.contains('/') {
                        input.name.clone()
                    } else {
                        format!("library/{}", input.name)
                    };
                    reference = format!("{registry}/{name}:{}", input.tag);
                }
            }
            Ok((input, reference))
        }
        .await
        .map_err(PullFailure::Confirmed)?;
        self.pull_confirm(&input, &reference, output, mode).await
    }

    async fn pull_confirm(
        &self,
        input: &PullInput<'_>,
        reference: &str,
        output: Option<&mpsc::Sender<pull_progress::Progress>>,
        mode: PullMode,
    ) -> std::result::Result<Image, PullFailure> {
        pull_progress::status(output, "preparing", "正在等待 Docker 返回镜像拉取进度").await?;
        let params = query(&[("fromImage", reference)]);
        let response =
            pull_progress::open(&self.engine, &format!("/images/create?{params}"), mode).await?;
        pull_progress::read(response, output, mode).await?;
        if input.registry.is_some() {
            pull_progress::status(output, "finalizing", "正在写入镜像标签").await?;
            let query = query(&[("repo", &input.name), ("tag", &input.tag)]);
            let route = format!("/images/{}/tag?{query}", encode_id(reference));
            let response = self.image_request(Method::POST, &route).await?;
            if !response.status.is_success() {
                let message = engine_message(&response.value, "未知错误");
                return Err(Error::message(format!(
                    "镜像打标签失败（HTTP {}）：{message}",
                    response.status.as_u16()
                ))
                .into());
            }
            if let Some(message) = self.delete_image_ref(reference).await? {
                return Err(
                    Error::invalid_request(format!("拉取后清理镜像源标签失败：{message}")).into(),
                );
            }
        }
        pull_progress::status(output, "finalizing", "正在核对本地镜像").await?;
        self.images()
            .await?
            .into_iter()
            .find(|image| image.has_primary_tag(&input.name, &input.tag))
            .ok_or_else(|| Error::message("拉取完成但未找到本地镜像").into())
    }

    pub(crate) async fn remove_image(&self, id: &str) -> Result<()> {
        let id = views::object_id(id.trim());
        if id.is_empty() {
            return Err(Error::invalid_request("镜像 ID 不能为空"));
        }
        if self.image_in_use(id).await? {
            return Err(Error::http(
                StatusCode::CONFLICT,
                "镜像仍被容器引用，删除失败",
            ));
        }
        let response = self
            .image_request(Method::GET, &format!("/images/{}/json", encode_id(id)))
            .await?;
        if response.status == StatusCode::NOT_FOUND {
            return Err(Error::http(StatusCode::NOT_FOUND, IMAGE_MISSING));
        }
        if !response.status.is_success() {
            return Err(Error::message(format!(
                "获取镜像详情失败（HTTP {}）",
                response.status.as_u16()
            )));
        }
        let mut tags = response.value["RepoTags"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .filter(|tag| !tag.is_empty())
            .collect::<Vec<_>>();
        if tags.is_empty() {
            if let Some(message) = self.delete_image_ref(id).await? {
                return Err(Error::invalid_request(format!("删除镜像失败：{message}")));
            }
            return Ok(());
        }
        views::sort_repo_tags(&mut tags);
        let mut removed = None;
        for tag in tags {
            if let Some(message) = self.delete_image_ref(tag).await? {
                let prefix = removed
                    .map(|first| format!("已移除 {first}，"))
                    .unwrap_or_default();
                return Err(Error::invalid_request(format!(
                    "{prefix}删除 {tag} 失败：{message}"
                )));
            }
            removed.get_or_insert(tag);
        }
        Ok(())
    }

    async fn image_in_use(&self, target: &str) -> Result<bool> {
        let response = self
            .image_request(Method::GET, "/containers/json?all=1")
            .await?;
        if !response.status.is_success() {
            return Err(Error::message(format!(
                "获取容器列表失败（HTTP {}）",
                response.status.as_u16()
            )));
        }
        let rows = response
            .value
            .as_array()
            .ok_or_else(|| Error::message("容器列表格式无效"))?;
        let ids = rows
            .iter()
            .map(|row| {
                row["Id"]
                    .as_str()
                    .filter(|id| !id.is_empty())
                    .map(str::to_owned)
                    .ok_or_else(|| Error::message("容器摘要缺少 Id"))
            })
            .collect::<Result<Vec<_>>>()?;
        stream::iter(ids)
            .map(|id| async move {
                let path = format!("/containers/{}/json", encode_id(&id));
                let response = self.image_request(Method::GET, &path).await?;
                if response.status == StatusCode::NOT_FOUND {
                    return Ok(false);
                }
                if !response.status.is_success() {
                    return Err(Error::message(format!(
                        "获取容器详情失败（HTTP {}）",
                        response.status.as_u16()
                    )));
                }
                Ok(response.value["Image"]
                    .as_str()
                    .is_some_and(|id| views::object_id(id) == target))
            })
            .buffered(super::INSPECT_CONCURRENCY)
            .try_fold(false, |found, current| async move { Ok(found || current) })
            .await
    }

    async fn delete_image_ref(&self, reference: &str) -> Result<Option<String>> {
        let response = self
            .image_request(
                Method::DELETE,
                &format!("/images/{}?force=false", encode_id(reference)),
            )
            .await?;
        Ok(
            (!matches!(response.status, StatusCode::OK | StatusCode::NO_CONTENT)).then(|| {
                engine_message(
                    &response.value,
                    &format!("HTTP {}", response.status.as_u16()),
                )
                .to_owned()
            }),
        )
    }

    async fn image_request(&self, method: Method, route: &str) -> Result<super::Response> {
        tokio::select! {
            biased;
            _ = self.stop.cancelled() => Err(Error::message("Docker 请求已取消")),
            result = timeout(ACTION_LIMIT, self.engine.json_request(method, route, MAX_JSON)) =>
                result.map_err(|_| Error::message("Docker 请求超时"))?,
        }
    }
}

pub(super) fn engine_message<'a>(payload: &'a Value, default: &'a str) -> &'a str {
    payload["message"]
        .as_str()
        .filter(|value| !value.is_empty())
        .unwrap_or(default)
}

pub(super) fn embedded_registry(name: &str) -> Option<&str> {
    let first = name.split('/').next().unwrap_or_default();
    (first == "localhost" || first.contains(['.', ':'])).then_some(first)
}

pub(super) struct PullInput<'a> {
    name: String,
    tag: String,
    registry: Option<&'a str>,
}

impl<'a> PullInput<'a> {
    pub(super) fn parse(body: &'a Value) -> Result<Self> {
        let object = body
            .as_object()
            .ok_or_else(|| Error::invalid_request("请求体必须是 JSON 对象"))?;
        if object.contains_key("auth") || object.contains_key("password") {
            return Err(Error::invalid_request("不支持私有仓库认证"));
        }
        let (name, tag) = body["name"]
            .as_str()
            .zip(body["tag"].as_str())
            .ok_or_else(|| Error::invalid_request("请提供镜像名称与标签"))?;
        let reference = format!("{}:{}", name.trim(), tag.trim());
        let registry = body.get("registry").map(|raw| {
            let text = raw
                .as_str()
                .ok_or_else(|| Error::invalid_request("镜像源格式无效"))?
                .trim();
            if text.is_empty() {
                return Err(Error::invalid_request("镜像源不能为空"));
            }
            Ok(text)
        });
        let (raw_name, tag) = reference
            .rsplit_once(':')
            .filter(|(_, suffix)| !suffix.contains('/'))
            .unwrap_or((&reference, ""));
        let tag = tag.trim();
        let tag = if tag.is_empty() { "latest" } else { tag };
        let name = raw_name.trim().to_lowercase();
        if name.is_empty() {
            return Err(Error::invalid_request("镜像名称不能为空"));
        }
        if !name.as_bytes()[0].is_ascii_alphanumeric()
            || !name
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b":_./-".contains(&byte))
        {
            return Err(Error::invalid_request(
                "名称仅限小写字母、数字与 : _ . / -，且以字母或数字开头",
            ));
        }
        if !tag
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"_.-".contains(&byte))
        {
            return Err(Error::invalid_request("标签仅限字母、数字与 _ . -"));
        }
        Ok(Self {
            name,
            tag: tag.into(),
            registry: registry.transpose()?,
        })
    }
}
