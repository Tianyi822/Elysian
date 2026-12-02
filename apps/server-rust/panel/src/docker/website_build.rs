use super::{API_PREFIX, Error, Result, Service, query, transport_error};
use crate::unix_http;
use axum::http::{Method, StatusCode};
use tokio::io::{AsyncRead, AsyncWrite, AsyncWriteExt};

impl Service {
    pub(crate) async fn website_build_arch(&self) -> Result<&'static str> {
        let response = self.engine.json("/info", 4 << 20).await?;
        if response.status != StatusCode::OK {
            return Err(Error::message("无法读取部署机器架构"));
        }
        match response.value["Architecture"].as_str() {
            Some("aarch64" | "arm64") => Ok("arm64"),
            Some("x86_64" | "amd64") => Ok("amd64"),
            _ => Err(Error::message("部署机器架构暂不支持")),
        }
    }

    pub(crate) async fn website_build_put(
        &self,
        container: &str,
        reader: impl AsyncRead + Send + 'static,
    ) -> Result<()> {
        let params = query(&[("path", "/"), ("copyUIDGID", "true")]);
        let uri = format!("{API_PREFIX}/containers/{container}/archive?{params}");
        let socket = self.engine.connect(&uri).await?;
        let (status, _) = unix_http::request_tar(socket, &uri, reader, 1 << 20)
            .await
            .map_err(transport_error)?;
        if !status.is_success() {
            return Err(Error::message(format!(
                "无法传入构建工作区（HTTP {}）",
                status.as_u16()
            )));
        }
        Ok(())
    }

    pub(crate) async fn website_build_logs(
        &self,
        id: &str,
        mut output: impl AsyncWrite + Unpin,
    ) -> Result<()> {
        let params = query(&[("stdout", "true"), ("stderr", "true"), ("follow", "true")]);
        let mut stream = self
            .engine
            .open_stream(Method::GET, &format!("/containers/{id}/logs?{params}"))
            .await?;
        if !stream.status.is_success() {
            return Err(Error::message("读取构建日志失败"));
        }
        let mut budget = 64_usize << 20;
        let mut header = [0_u8; 8];
        let mut header_size = 0;
        let mut remaining = 0;
        while let Some(chunk) = stream.next_chunk().await.map_err(transport_error)? {
            let mut bytes = chunk.as_ref();
            budget = budget
                .checked_sub(bytes.len())
                .ok_or_else(|| Error::message("构建日志过大"))?;
            while !bytes.is_empty() {
                let n = if remaining == 0 {
                    let copied = bytes.len().min(header.len() - header_size);
                    header[header_size..header_size + copied].copy_from_slice(&bytes[..copied]);
                    header_size += copied;
                    if header_size == header.len() {
                        remaining =
                            u32::from_be_bytes(header[4..].try_into().expect("4 bytes")) as usize;
                        header_size = 0;
                        if remaining > 4 << 20
                            || !matches!(header[0], 1 | 2)
                            || header[1..4] != [0; 3]
                        {
                            return Err(Error::message("构建日志帧无效"));
                        }
                    }
                    copied
                } else {
                    let count = bytes.len().min(remaining);
                    output
                        .write_all(&bytes[..count])
                        .await
                        .map_err(|cause| Error::message(cause.to_string()))?;
                    remaining -= count;
                    count
                };
                bytes = &bytes[n..];
            }
        }
        if remaining != 0 || header_size != 0 {
            return Err(Error::message("构建日志提前结束"));
        }
        output
            .flush()
            .await
            .map_err(|cause| Error::message(cause.to_string()))?;
        Ok(())
    }
}
