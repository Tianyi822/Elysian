//! Resolve the exact runtime displayed for approval and prepare that same image.
use super::docker::{Docker, digest_image, valid_digest};
use super::{Engine, Profile};
use hyper::{Method, StatusCode};
use percent_encoding::{NON_ALPHANUMERIC, utf8_percent_encode};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{collections::HashMap, future::Future, time::Duration};
use tokio_util::sync::CancellationToken;

#[cfg(test)]
mod tests;

const PULL_LIMIT: usize = 16 << 20;
const EVENT_LIMIT: usize = 128 << 10;

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct Environment {
    pub profile: RuntimeProfile,
    pub version: String,
    pub platform: String,
    pub requires_download: bool,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct RuntimeProfile {
    pub id: String,
    pub revision: u32,
    pub enabled: bool,
    pub name: String,
    pub image: String,
    pub runtime: String,
    pub command: Vec<String>,
    pub timeout_seconds: u32,
    pub cpu_millis: u32,
    pub memory_bytes: u64,
    pub pids: u32,
    pub created_at: String,
}

impl Environment {
    pub fn limits(&self) -> Profile {
        Profile {
            image: self.profile.image.clone(),
            platform: Some(self.platform.clone()),
            timeout: Duration::from_secs(self.profile.timeout_seconds.into()),
            cpu_millis: self.profile.cpu_millis,
            memory_bytes: self.profile.memory_bytes,
            pids: self.profile.pids,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    InvalidRuntime,
    InvalidImage,
    Platform,
    ImageMismatch,
    Engine,
    Cancelled,
    MissingImage,
    PullFailed,
    PullUnknown,
    Progress,
}

impl std::fmt::Display for Error {
    fn fmt(&self, out: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(out, "execution runtime failed ({self:?})")
    }
}

impl std::error::Error for Error {}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub struct Progress {
    pub state: &'static str,
    pub current: u64,
    pub total: u64,
}

type Result<T> = std::result::Result<T, Error>;

impl Engine {
    pub async fn resolve_mcp_runtime(&self, image: &str) -> Result<Environment> {
        if !digest_image(image) {
            return Err(Error::InvalidImage);
        }
        let platform = platform(&self.docker).await?;
        let installed = inspect(&self.docker, image, &platform).await?;
        if installed.is_none() {
            let digest = distribution(&self.docker, image, &platform).await?;
            if image.rsplit_once('@').map(|(_, pin)| pin) != Some(&digest) {
                return Err(Error::ImageMismatch);
            }
        }
        Ok(Environment {
            profile: RuntimeProfile {
                id: "runtime-mcp".into(),
                name: "MCP 容器运行环境".into(),
                ..profile("bash", image.into(), "bash")
            },
            version: "configured".into(),
            platform,
            requires_download: installed.is_none(),
        })
    }

    pub async fn resolve_runtime(&self, runtime: &str) -> Result<Environment> {
        let (repository, version, command) = match runtime {
            "bash" => ("docker.io/library/bash", "5.2.37", "bash"),
            "python" => (
                "docker.io/library/python",
                "3.12.9-slim-bookworm",
                "python3",
            ),
            "node" => ("docker.io/library/node", "22.14.0-bookworm-slim", "node"),
            _ => return Err(Error::InvalidRuntime),
        };
        let platform = platform(&self.docker).await?;
        let tag = format!("{repository}:{version}");
        let local = inspect(&self.docker, &tag, &platform).await?;
        let digest = local.and_then(|local| {
            local.repo_digests.into_iter().find_map(|image| {
                let canonical = canonical_image(&image);
                let (name, digest) = canonical.rsplit_once('@')?;
                (name == repository && valid_digest(digest)).then(|| digest.to_owned())
            })
        });
        let digest = match digest {
            Some(digest) => digest,
            None => distribution(&self.docker, &tag, &platform).await?,
        };
        let image = format!("{repository}@{digest}");
        let installed = inspect(&self.docker, &image, &platform).await?;
        Ok(Environment {
            profile: RuntimeProfile {
                name: format!("{runtime} {version}"),
                ..profile(runtime, image, command)
            },
            version: version.into(),
            platform,
            requires_download: installed.is_none(),
        })
    }

    /// A missing image alone does not settle a previously interrupted download.
    pub async fn inspect_runtime(&self, approved: &Environment) -> Result<bool> {
        validate(approved)?;
        Ok(
            inspect(&self.docker, &approved.profile.image, &approved.platform)
                .await?
                .is_some(),
        )
    }

    /// The caller holds the persisted one-time approval through this future.
    /// Once the pull may have started, interruption requires reconciliation.
    pub async fn ensure_runtime<F>(
        &self,
        approved: &Environment,
        cancel: &CancellationToken,
        mut report: impl FnMut(Progress) -> F,
    ) -> Result<()>
    where
        F: Future<Output = Result<()>>,
    {
        let mut dispatched = false;
        let prepare = async {
            if !self.inspect_runtime(approved).await? {
                if !approved.requires_download {
                    return Err(Error::MissingImage);
                }
                report(Progress {
                    state: "pulling",
                    current: 0,
                    total: 0,
                })
                .await?;
                if cancel.is_cancelled() {
                    return Err(Error::Cancelled);
                }
                let image = utf8_percent_encode(&approved.profile.image, NON_ALPHANUMERIC);
                let platform = utf8_percent_encode(&approved.platform, NON_ALPHANUMERIC);
                let path = format!("/images/create?fromImage={image}&platform={platform}");
                dispatched = true;
                let mut response = self
                    .docker
                    .pull(&path)
                    .await
                    .map_err(|_| Error::PullUnknown)?;
                if response.status != StatusCode::OK {
                    return if response.status.is_client_error() {
                        Err(Error::PullFailed)
                    } else {
                        Err(Error::PullUnknown)
                    };
                }
                let mut progress = PullProgress::default();
                while let Some(chunk) = response.chunk().await.map_err(|_| Error::PullUnknown)? {
                    progress.account(chunk.len())?;
                    for part in chunk.split_inclusive(|&byte| byte == b'\n') {
                        if let Some(counters) = progress.consume(part)? {
                            report(counters).await.map_err(|_| Error::PullUnknown)?;
                        }
                    }
                }
                // As in bufio.Scanner, a final line need not have a newline.
                if !progress.event.is_empty() {
                    let counters = progress.complete_event()?;
                    report(counters).await.map_err(|_| Error::PullUnknown)?;
                }
                drop(response);
                if self.inspect_runtime(approved).await != Ok(true) {
                    return Err(Error::PullUnknown);
                }
            }
            report(Progress {
                state: "ready",
                current: 0,
                total: 0,
            })
            .await
        };
        let finished = tokio::select! {
            biased;
            () = cancel.cancelled() => None,
            result = tokio::time::timeout(Duration::from_secs(600), prepare) => result.ok(),
        };
        finished.unwrap_or(Err(if dispatched {
            Error::PullUnknown
        } else {
            Error::Cancelled
        }))
    }
}

fn profile(runtime: &str, image: String, command: &str) -> RuntimeProfile {
    RuntimeProfile {
        id: format!("runtime-{runtime}"),
        revision: 1,
        enabled: true,
        name: format!("{runtime} 运行环境"),
        image,
        runtime: runtime.into(),
        command: vec![command.into()],
        timeout_seconds: 300,
        cpu_millis: 500,
        memory_bytes: 256 << 20,
        pids: 64,
        created_at: String::new(),
    }
}

fn validate(approved: &Environment) -> Result<()> {
    if !approved.profile.enabled || !super::docker::valid_profile(&approved.limits()) {
        return Err(Error::InvalidImage);
    }
    if !matches!(approved.platform.as_str(), "linux/amd64" | "linux/arm64") {
        return Err(Error::Platform);
    }
    Ok(())
}

async fn platform(docker: &Docker) -> Result<String> {
    let (status, bytes) = docker
        .json(Method::GET, "/info", None)
        .await
        .map_err(|_| Error::Engine)?;
    if status != StatusCode::OK {
        return Err(Error::Engine);
    }
    let info: Value = serde_json::from_slice(&bytes).map_err(|_| Error::Engine)?;
    match (info["OSType"].as_str(), info["Architecture"].as_str()) {
        (Some("linux"), Some("x86_64" | "amd64")) => Ok("linux/amd64".into()),
        (Some("linux"), Some("aarch64" | "arm64")) => Ok("linux/arm64".into()),
        _ => Err(Error::Platform),
    }
}

#[derive(Deserialize)]
struct Image {
    #[serde(rename = "Os")]
    os: String,
    #[serde(rename = "Architecture")]
    architecture: String,
    #[serde(rename = "RepoDigests", default, deserialize_with = "nullable_vec")]
    repo_digests: Vec<String>,
    #[serde(rename = "Config", default)]
    config: Value,
}

fn nullable_vec<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> std::result::Result<Vec<String>, D::Error> {
    Ok(Option::deserialize(deserializer)?.unwrap_or_default())
}

async fn inspect(docker: &Docker, image: &str, platform: &str) -> Result<Option<Image>> {
    let path = format!(
        "/images/{}/json",
        utf8_percent_encode(image, NON_ALPHANUMERIC)
    );
    let (status, bytes) = docker
        .json(Method::GET, &path, None)
        .await
        .map_err(|_| Error::Engine)?;
    if status == StatusCode::NOT_FOUND {
        return Ok(None);
    }
    if status != StatusCode::OK {
        return Err(Error::Engine);
    }
    let info: Image = serde_json::from_slice(&bytes).map_err(|_| Error::Engine)?;
    let volumes = &info.config["Volumes"];
    if format!("{}/{}", info.os, info.architecture) != platform
        || !(volumes.is_null() || volumes.as_object().is_some_and(|value| value.is_empty()))
    {
        return Err(Error::InvalidImage);
    }
    if image.contains('@') {
        let expected = canonical_image(image);
        if !info
            .repo_digests
            .iter()
            .any(|digest| canonical_image(digest) == expected)
        {
            return Err(Error::ImageMismatch);
        }
    }
    Ok(Some(info))
}

fn canonical_image(image: &str) -> String {
    if image.starts_with("library/") {
        return format!("docker.io/{image}");
    }
    if !image.split('@').next().unwrap_or_default().contains('/') {
        return format!("docker.io/library/{image}");
    }
    image.into()
}

async fn distribution(docker: &Docker, image: &str, platform: &str) -> Result<String> {
    let path = format!(
        "/distribution/{}/json",
        utf8_percent_encode(image, NON_ALPHANUMERIC)
    );
    let (status, bytes) = docker
        .json(Method::GET, &path, None)
        .await
        .map_err(|_| Error::Engine)?;
    if status != StatusCode::OK {
        return Err(Error::Engine);
    }
    let result: Value = serde_json::from_slice(&bytes).map_err(|_| Error::Engine)?;
    let digest = result["Descriptor"]["digest"]
        .as_str()
        .filter(|digest| valid_digest(digest))
        .ok_or(Error::Engine)?;
    if !result["Platforms"].as_array().is_some_and(|platforms| {
        platforms.iter().any(|row| {
            let arch = row["architecture"].as_str().unwrap_or_default();
            let os = row["os"].as_str().unwrap_or_default();
            let variant = row["variant"].as_str().unwrap_or_default();
            format!("{os}/{arch}") == platform
                && (variant.is_empty() || arch == "arm64" && variant == "v8")
        })
    }) {
        return Err(Error::Platform);
    }
    Ok(digest.into())
}

#[derive(Default)]
struct PullProgress {
    bytes: usize,
    event: Vec<u8>,
    layers: HashMap<String, (i64, i64)>,
}

#[derive(Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct Event {
    id: String,
    error: String,
    error_detail: Value,
    progress_detail: Option<Layer>,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct Layer {
    current: i64,
    total: i64,
}

impl PullProgress {
    fn account(&mut self, bytes: usize) -> Result<()> {
        self.bytes += bytes;
        if self.bytes > PULL_LIMIT {
            return Err(Error::PullUnknown);
        }
        Ok(())
    }

    fn consume(&mut self, part: &[u8]) -> Result<Option<Progress>> {
        let data = part.strip_suffix(b"\n").unwrap_or(part);
        if self.event.len() + data.len() > EVENT_LIMIT {
            return Err(Error::PullUnknown);
        }
        self.event.extend_from_slice(data);
        if part.ends_with(b"\n") {
            return self.complete_event().map(Some);
        }
        Ok(None)
    }

    fn complete_event(&mut self) -> Result<Progress> {
        let event: Event = serde_json::from_slice(&self.event).map_err(|_| Error::PullUnknown)?;
        self.event.clear();
        if !event.error.is_empty() || !event.error_detail.is_null() {
            return Err(Error::PullFailed);
        }
        if let Some(layer) = event.progress_detail
            && !event.id.is_empty()
            && layer.current >= 0
            && layer.total >= layer.current
        {
            if self.layers.len() >= 512 && !self.layers.contains_key(&event.id) {
                return Err(Error::PullUnknown);
            }
            self.layers.insert(event.id, (layer.current, layer.total));
        }
        let mut progress = Progress {
            state: "pulling",
            current: 0,
            total: 0,
        };
        for &(current, total) in self.layers.values() {
            progress.current = progress
                .current
                .checked_add(current as u64)
                .ok_or(Error::PullUnknown)?;
            progress.total = progress
                .total
                .checked_add(total as u64)
                .ok_or(Error::PullUnknown)?;
        }
        Ok(progress)
    }
}
