use super::{Error, Response, Result, Service, encode_id, image_mutations};
use axum::http::{Method, StatusCode};
use serde_json::Value;
use std::time::Duration;

impl Service {
    pub(crate) async fn website_image_exists(&self, reference: &str) -> Result<bool> {
        Ok(self.images().await?.iter().any(|image| {
            format!("{}:{}", image.name, image.tag) == reference
                || image.other_tags.iter().any(|tag| tag == reference)
        }))
    }

    pub(crate) async fn website_port_in_use(&self, port: u16) -> Result<bool> {
        Ok(self
            .containers()
            .await?
            .iter()
            .flat_map(|row| &row.ports)
            .any(|binding| {
                binding.protocol != "udp"
                    && binding.host_port == i64::from(port)
                    && matches!(binding.host_ip.as_str(), "" | "0.0.0.0" | "127.0.0.1")
            }))
    }

    pub(crate) async fn create_website_container(
        &self,
        name: &str,
        spec: &Value,
    ) -> Result<String> {
        let route = format!("/containers/create?name={}", encode_id(name));
        let response = tokio::time::timeout(
            Duration::from_secs(15),
            self.engine.json_request_body(
                Method::POST,
                &route,
                4 * 1024 * 1024,
                Some(spec.to_string().into()),
            ),
        )
        .await
        .map_err(|_| Error::message("Docker 请求超时"))??;
        if response.status == StatusCode::CREATED
            && let Some(id) = response.value["Id"]
                .as_str()
                .filter(|id| crate::task_records::hex_id(id))
        {
            return Ok(id.into());
        }
        Err(website_error("创建", &response))
    }

    pub(crate) async fn wait_website_container(&self, id: &str) -> Result<i64> {
        let route = format!("/containers/{}/wait?condition=not-running", encode_id(id));
        let response = self
            .engine
            .json_request(Method::POST, &route, 1 << 20)
            .await?;
        if response.status.is_success()
            && response.value["Error"]["Message"]
                .as_str()
                .is_none_or(str::is_empty)
            && let Some(code) = response.value["StatusCode"].as_i64()
        {
            return Ok(code);
        }
        Err(website_error("等待", &response))
    }

    pub(crate) async fn find_website_container(&self, name: &str) -> Result<Option<Value>> {
        let route = format!("/containers/{}/json", encode_id(name));
        let response = tokio::time::timeout(
            Duration::from_secs(15),
            self.engine.json(&route, 4 * 1024 * 1024),
        )
        .await
        .map_err(|_| Error::message("Docker 请求超时"))??;
        match response.status {
            StatusCode::NOT_FOUND => Ok(None),
            StatusCode::OK
                if response.value["Name"] == format!("/{name}")
                    && response.value["Id"]
                        .as_str()
                        .is_some_and(crate::task_records::hex_id) =>
            {
                Ok(Some(response.value))
            }
            _ => Err(website_error("核对", &response)),
        }
    }

    pub(crate) async fn remove_website_container(&self, id: &str) -> Result<()> {
        let route = format!("/containers/{}?v=false", encode_id(id));
        let response = tokio::time::timeout(
            Duration::from_secs(15),
            self.engine
                .json_request(Method::DELETE, &route, 4 * 1024 * 1024),
        )
        .await
        .map_err(|_| Error::message("Docker 请求超时"))??;
        if matches!(
            response.status,
            StatusCode::NO_CONTENT | StatusCode::NOT_FOUND
        ) {
            return Ok(());
        }
        Err(website_error("删除", &response))
    }
}

fn website_error(action: &str, response: &Response) -> Error {
    let fallback = format!("HTTP {}", response.status.as_u16());
    let detail = image_mutations::engine_message(&response.value, &fallback);
    Error::message(format!("{action}站点容器失败：{detail}"))
}
