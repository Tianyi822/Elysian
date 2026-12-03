use super::{
    API_PREFIX, Error, MAX_JSON, Result, Service, encode_id, pull_progress, query, transport_error,
};
use crate::{
    task_records::hex_id,
    unix_http::{self, StreamResponse},
};
use axum::{
    body::Bytes,
    http::{Method, StatusCode},
};
use serde_json::json;
use std::time::Duration;

impl Service {
    pub(crate) async fn website_fetch_image(&self, image: &str) -> Result<()> {
        if !image.contains(':') || image.ends_with(":latest") {
            return Err(Error::message("构建镜像必须指定精确版本"));
        }
        let cached = self
            .engine
            .request(
                Method::GET,
                &format!("/images/{}/json", encode_id(image)),
                MAX_JSON,
            )
            .await;
        if matches!(cached, Ok((StatusCode::OK, _))) {
            return Ok(());
        }
        let params = query(&[("fromImage", image)]);
        let mode = pull_progress::Mode::Web;
        let response = pull_progress::open(&self.engine, &format!("/images/create?{params}"), mode)
            .await
            .map_err(pull_progress::Failure::error)?;
        pull_progress::read(response, None, mode)
            .await
            .map_err(pull_progress::Failure::error)
    }

    pub(crate) async fn website_fetch_put(
        &self,
        container: &str,
        directory: &str,
        data: Bytes,
    ) -> Result<()> {
        let params = query(&[("path", directory), ("copyUIDGID", "true")]);
        let uri = format!("{API_PREFIX}/containers/{container}/archive?{params}");
        let socket = self.engine.connect(&uri).await?;
        let (status, _) = unix_http::request_content(
            socket,
            Method::PUT,
            &uri,
            1 << 20,
            Some(("application/x-tar", data)),
        )
        .await
        .map_err(transport_error)?;
        if status.is_success() {
            Ok(())
        } else {
            Err(Error::message("无法传入 Git 准备容器"))
        }
    }

    pub(crate) async fn website_fetch_start(&self, id: &str) -> Result<()> {
        let (status, _) = self
            .engine
            .request(Method::POST, &format!("/containers/{id}/start"), 1 << 20)
            .await?;
        if status == StatusCode::NO_CONTENT {
            Ok(())
        } else {
            Err(Error::message("无法启动 Git 准备容器"))
        }
    }

    pub(crate) async fn website_fetch_exec(&self, id: &str, argv: &[&str]) -> Result<()> {
        let response = self
            .engine
            .json_request_body(
                Method::POST,
                &format!("/containers/{id}/exec"),
                1 << 20,
                Some(
                    json!({"AttachStdout":true, "AttachStderr":true, "Cmd":argv})
                        .to_string()
                        .into(),
                ),
            )
            .await?;
        let exec = response.value["Id"]
            .as_str()
            .filter(|id| hex_id(id))
            .filter(|_| response.status == StatusCode::CREATED)
            .ok_or_else(|| Error::message("无法创建 Git 执行步骤"))?;
        let uri = format!("{API_PREFIX}/exec/{exec}/start");
        let socket = self.engine.connect(&uri).await?;
        let mut stream = unix_http::open_stream_json(
            socket,
            Method::POST,
            &uri,
            Some(Bytes::from_static(br#"{"Detach":false,"Tty":false}"#)),
        )
        .await
        .map_err(transport_error)?;
        if !stream.status.is_success() {
            return Err(Error::message("Git 容器执行失败"));
        }
        let mut remaining = 64_usize << 20;
        while let Some(bytes) = stream.next_chunk().await.map_err(transport_error)? {
            remaining = remaining
                .checked_sub(bytes.len())
                .ok_or_else(|| Error::message("Git 执行输出超限"))?;
        }
        let outcome = self
            .engine
            .json(&format!("/exec/{exec}/json"), 1 << 20)
            .await?;
        if outcome.status.is_success()
            && outcome.value["Running"] == false
            && outcome.value["ExitCode"] == 0
        {
            Ok(())
        } else {
            Err(Error::message("Git 容器执行失败"))
        }
    }

    pub(crate) async fn website_fetch_export(&self, id: &str) -> Result<StreamResponse> {
        self.website_archive(id, "/app").await
    }

    pub(crate) async fn website_archive(&self, id: &str, path: &str) -> Result<StreamResponse> {
        let params = query(&[("path", path)]);
        let route = format!("/containers/{id}/archive?{params}");
        let stream = self.engine.open_stream(Method::GET, &route).await?;
        if stream.status.is_success() {
            Ok(stream)
        } else {
            Err(Error::message("无法导出网站工作区"))
        }
    }

    async fn remove_website_temporary(
        &self,
        target: &str,
        source: Option<&str>,
        owner: &str,
    ) -> Result<()> {
        let route = format!("/containers/{}/json", encode_id(target));
        let response = self.engine.json(&route, MAX_JSON).await?;
        if response.status == StatusCode::NOT_FOUND {
            return Ok(());
        }
        let labels = &response.value["Config"]["Labels"];
        let matches = if let Some(source) = source {
            let name = format!("/elysian-website-source-{source}");
            let matched_source = if target == name.trim_start_matches('/') {
                response.value["Name"] == name && labels["elysian.website.source"] == source
            } else {
                response.value["Id"] == target
                    && labels["elysian.website.source"]
                        .as_str()
                        .is_none_or(|value| value == source)
            };
            matched_source && labels["elysian.website.build"] == "true"
        } else {
            let matches_identity = if hex_id(target) {
                response.value["Id"] == target
            } else {
                labels["elysian.website.deployment-job"]
                    .as_str()
                    .is_some_and(|job| {
                        let prefix = format!("elysian-website-deploy-{job}-");
                        response.value["Name"] == format!("/{target}")
                            && target
                                .strip_prefix(&prefix)
                                .is_some_and(|suffix| matches!(suffix, "probe" | "build" | "tool"))
                    })
            };
            matches_identity
                && labels["elysian.website.source"].is_null()
                && (labels["elysian.website.build"] == "true"
                    || labels["elysian.website.probe"] == "true")
        };
        let id = response.value["Id"]
            .as_str()
            .filter(|id| hex_id(id) && *id != self.self_id())
            .filter(|_| {
                response.status == StatusCode::OK
                    && matches
                    && labels["elysian.managed"] == "true"
                    && labels["elysian.website.deployment-owner"] == owner
            })
            .ok_or_else(|| Error::message("网站临时容器身份无法确认"))?;
        let route = format!("/containers/{id}?force=true&v=true");
        let (status, _) = self.engine.request(Method::DELETE, &route, 1 << 20).await?;
        if matches!(status, StatusCode::NO_CONTENT | StatusCode::NOT_FOUND)
            && self.inspect_container(id).await?.is_none()
        {
            Ok(())
        } else {
            Err(Error::message("网站临时容器清理结果未确认"))
        }
    }

    pub(crate) async fn cleanup_website_fetch(
        &self,
        target: &str,
        source: &str,
        owner: &str,
    ) -> Result<()> {
        tokio::time::timeout(
            Duration::from_secs(30),
            self.remove_website_temporary(target, Some(source), owner),
        )
        .await
        .map_err(|_| Error::message("Git 准备容器清理超时"))?
    }

    pub(crate) async fn cleanup_website_build(&self, id: &str, owner: &str) -> Result<()> {
        if !hex_id(id) && !id.starts_with("elysian-website-deploy-") {
            return Err(Error::message("部署临时容器标识无效"));
        }
        tokio::time::timeout(
            Duration::from_secs(30),
            self.remove_website_temporary(id, None, owner),
        )
        .await
        .map_err(|_| Error::message("部署临时容器清理超时"))?
    }
}
