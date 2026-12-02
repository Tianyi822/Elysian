use super::{
    Error, Mode, Source, Sources, archive, blocking, internal, limit, read_dir, remove_tree,
    valid_id,
};
use crate::{atomic_file::atomic_write, docker::Service, random_id::uuid_v4};
use axum::body::Bytes;
use serde::Deserialize;
use serde_json::json;
use std::{fs, io, time::Duration};
use tokio::{
    io::AsyncWriteExt,
    sync::{oneshot, watch},
    time::Instant,
};
use tokio_util::{io::SyncIoBridge, sync::CancellationToken};

const FAILURE: &str = "Git 获取失败，请检查 HTTPS 地址、引用、认证与网络";
const CHECKOUT: &str = r#"set -eu
git -c core.hooksPath=/dev/null init /app
cd /app
git remote add origin "$1"
git -c core.hooksPath=/dev/null fetch --no-tags --depth=1 origin "$2"
git -c core.hooksPath=/dev/null checkout --detach FETCH_HEAD
rm -f .elysian-commit
git rev-parse HEAD > .elysian-commit
rm -rf .git
"#;
const ASKPASS: &[u8] = b"#!/bin/sh\ncase \"$1\" in *Username*) printf '%s' oauth2;; *) cat /run/credentials/token;; esac\n";

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Input {
    url: String,
    #[serde(default)]
    #[serde(rename = "ref")]
    git_ref: Option<String>,
    #[serde(default)]
    token: Option<String>,
    #[serde(default)]
    mode: Option<String>,
}

#[derive(Clone)]
pub(super) struct Job {
    pub(super) done: watch::Receiver<bool>,
    pub(super) cancel: CancellationToken,
}

impl Sources {
    pub(crate) async fn git(
        &self,
        input: Input,
        catalog: super::super::RuntimeCatalog,
        accepted: oneshot::Sender<Result<Source, Error>>,
    ) {
        let result = async {
            let mode = Mode::parse(input.mode.as_deref().unwrap_or_default())?;
            validate(&input)?;
            let name = input
                .url
                .trim_end_matches('/')
                .rsplit('/')
                .next()
                .unwrap_or_default();
            let mut source =
                self.new_source("git", mode, name.strip_suffix(".git").unwrap_or(name))?;
            source.git_url = input.url;
            source.git_ref = input.git_ref.unwrap_or_default();
            let owner = self.owner().await?;
            let service = self.clone();
            let checkpoint = source.clone();
            blocking(move || service.prepare(&service.dir(&checkpoint.id), &checkpoint)).await?;
            Ok((source, owner, input.token.unwrap_or_default()))
        }
        .await;
        let (mut source, owner, token) = match result {
            Ok(prepared) => prepared,
            Err(error) => {
                let _ = accepted.send(Err(error));
                return;
            }
        };
        let id = source.id.clone();
        let Some(reserved) = self.reservations.try_acquire(vec![id.clone()]) else {
            let _ = accepted.send(Err(Error::Conflict("来源标识已占用".into())));
            return;
        };
        let cancel = self.stop.child_token();
        let (done, waiting) = watch::channel(false);
        self.git_jobs.lock().expect("website Git jobs lock").insert(
            id.clone(),
            Job {
                done: waiting,
                cancel: cancel.clone(),
            },
        );
        let _ = accepted.send(Ok(source.clone()));
        let timeout = Duration::from_secs(
            limit("ELYSIAN_DEPLOY_TIMEOUT_SECONDS", 1200).min(i64::MAX as u64 / 1_000_000_000),
        );
        let docker = self.docker.service().expect("website service is available");
        let deadline = Instant::now() + timeout;
        let fetched = tokio::select! {
            biased;
            () = cancel.cancelled() => Err(Error::Closed),
            result = tokio::time::timeout_at(deadline, self.fetch(docker, &catalog, &owner, &mut source, &token)) => result.unwrap_or(Err(Error::Closed)),
        };
        let fetched = match fetched {
            Ok(container) => self
                .export(docker, &container, &source.id, &cancel, deadline)
                .await
                .map(|commit| source.commit = commit),
            Err(error) => Err(error),
        };
        cancel.cancel();
        let target = if source.fetch_container.is_empty() {
            name_for(&id)
        } else {
            source.fetch_container.clone()
        };
        let cleanup = docker.cleanup_website_fetch(&target, &id, &owner).await;
        if cleanup.is_ok() {
            source.fetch_container.clear();
        }
        let service = self.clone();
        let result = blocking(move || {
            let dir = service.dir(&source.id).join("content");
            let result = match fetched {
                Ok(()) => super::analysis::analyze(&dir, matches!(source.mode, Mode::Artifact))
                    .map_err(|error| error.to_string()),
                Err(_) => {
                    let _ = remove_tree(&dir);
                    Err(FAILURE.into())
                }
            };
            match result {
                Ok(report) => {
                    source.state = "ready".into();
                    source.report = Some(report);
                }
                Err(error) => {
                    source.state = "failed".into();
                    source.error = error;
                }
            }
            if cleanup.is_err() && source.fetch_container.is_empty() {
                // Keep an identity that can be inspected on restart if create was interrupted.
                source.fetch_container = target;
            }
            service.save(&source)
        })
        .await;
        if let Err(error) = result {
            eprintln!("网站 Git 来源状态保存失败：{error}");
        }
        drop(reserved);
        self.git_jobs
            .lock()
            .expect("website Git jobs lock")
            .remove(&id);
        done.send_replace(true);
    }

    async fn fetch(
        &self,
        docker: &Service,
        catalog: &super::super::RuntimeCatalog,
        owner: &str,
        source: &mut Source,
        token: &str,
    ) -> Result<String, Error> {
        let report = catalog.get().await.map_err(Error::Unavailable)?;
        let image = &report
            .catalog
            .go
            .first()
            .ok_or_else(|| Error::Unavailable("没有可用的官方 Git 获取环境（Go 构建镜像）".into()))?
            .image;
        docker
            .website_fetch_image(image)
            .await
            .map_err(Error::Engine)?;
        let name = name_for(&source.id);
        let seconds = limit("ELYSIAN_DEPLOY_TIMEOUT_SECONDS", 1200)
            .saturating_add(60)
            .to_string();
        let settings = json!({
            "Image": image, "User": "65532:65532", "WorkingDir": "/app",
            "Cmd": ["sleep", seconds],
            "Env": ["HOME=/tmp", "GIT_TERMINAL_PROMPT=0", "GIT_CONFIG_NOSYSTEM=1",
                "GIT_ASKPASS=sh /run/credentials/askpass", "GIT_ALLOW_PROTOCOL=https"],
            "Labels": {"elysian.managed":"true", "elysian.website.build":"true",
                "elysian.website.deployment-owner":owner, "elysian.website.source":source.id},
            "HostConfig": {
                "Memory": limit("ELYSIAN_DEPLOY_MEMORY_BYTES", 2 << 30),
                "NanoCpus": limit("ELYSIAN_DEPLOY_CPUS", 2).saturating_mul(1_000_000_000),
                "PidsLimit": 512, "CapDrop": ["ALL"], "SecurityOpt": ["no-new-privileges:true"],
                "RestartPolicy": {"Name":"no"},
                "LogConfig": {"Type":"json-file","Config":{"max-size":"10m","max-file":"1"}},
                "Tmpfs": {"/tmp":"rw,exec,nosuid,nodev,size=536870912,mode=1777",
                    "/run/credentials":"rw,noexec,nosuid,nodev,size=64k,mode=0700,uid=65532,gid=65532"}
            }
        });
        let id = docker
            .create_website_container(&name, &settings)
            .await
            .map_err(Error::Engine)?;
        source.fetch_container = id.clone();
        source.fetch_image.clone_from(image);
        let checkpoint = source.clone();
        let service = self.clone();
        blocking(move || service.save(&checkpoint)).await?;
        docker
            .website_fetch_put(&id, "/", tar_files(&[("app", None, 0o755)])?)
            .await
            .map_err(Error::Engine)?;
        docker
            .website_fetch_start(&id)
            .await
            .map_err(Error::Engine)?;
        docker
            .website_fetch_put(
                &id,
                "/run/credentials",
                tar_files(&[
                    ("token", Some(token.as_bytes()), 0o600),
                    ("askpass", Some(ASKPASS), 0o700),
                ])?,
            )
            .await
            .map_err(Error::Engine)?;
        let reference = if source.git_ref.is_empty() {
            "HEAD"
        } else {
            &source.git_ref
        };
        docker
            .website_fetch_exec(
                &id,
                &[
                    "sh",
                    "-c",
                    CHECKOUT,
                    "git-checkout",
                    &source.git_url,
                    reference,
                ],
            )
            .await
            .map_err(Error::Engine)?;
        Ok(id)
    }

    async fn export(
        &self,
        docker: &Service,
        id: &str,
        source_id: &str,
        cancel: &CancellationToken,
        deadline: Instant,
    ) -> Result<String, Error> {
        let content = self.dir(source_id).join("content");
        let limits = self.limits;
        let stopped = cancel.clone();
        let (reader, mut writer) = tokio::io::duplex(64 << 10);
        let bridge = SyncIoBridge::new(reader);
        let sink = blocking(move || {
            archive::extract_checkout(bridge, &content, limits, &stopped).map_err(internal)?;
            let path = content.join(".elysian-commit");
            let commit = fs::read_to_string(&path).map_err(internal)?;
            fs::remove_file(path).map_err(internal)?;
            let commit = commit.trim();
            if !matches!(commit.len(), 40 | 64)
                || !commit.bytes().all(|byte| byte.is_ascii_hexdigit())
            {
                return Err(internal("Git 提交标识无效"));
            }
            Ok(commit.into())
        });
        let source = async move {
            let stream = async {
                let mut stream = docker
                    .website_fetch_export(id)
                    .await
                    .map_err(Error::Engine)?;
                let mut remaining = limits
                    .expanded
                    .saturating_add(limits.entries.saturating_mul(1024));
                while let Some(bytes) = stream
                    .next_chunk()
                    .await
                    .map_err(|_| internal("Git 工作区导出中断"))?
                {
                    remaining = remaining
                        .checked_sub(bytes.len() as u64)
                        .ok_or_else(|| internal("Git 工作区导出超限"))?;
                    writer.write_all(&bytes).await.map_err(internal)?;
                }
                Ok(())
            };
            tokio::select! {
                biased;
                () = cancel.cancelled() => Err(Error::Closed),
                result = tokio::time::timeout_at(deadline, stream) => result.unwrap_or(Err(Error::Closed)),
            }
        };
        let (sent, received) = tokio::join!(source, sink);
        sent?;
        received
    }

    pub(in crate::websites) async fn owner(&self) -> Result<String, Error> {
        let service = self.clone();
        blocking(move || {
            let _locked = service
                .owner_lock
                .lock()
                .expect("website deployment owner lock");
            let owner_path = service.tasks.join("owner-id");
            let previous = match fs::read_to_string(&owner_path) {
                Ok(previous) => previous,
                Err(error) if error.kind() == io::ErrorKind::NotFound => String::new(),
                Err(error) => return Err(internal(error)),
            };
            if valid_id(previous.trim()) {
                return Ok(previous.trim().into());
            }
            let owner = uuid_v4().map_err(internal)?;
            atomic_write(&owner_path, owner.as_bytes()).map_err(internal)?;
            Ok(owner)
        })
        .await
    }

    pub(super) async fn recover_git(&self) -> Result<(), Error> {
        let service = self.clone();
        let sources = blocking(move || {
            let mut sources = Vec::new();
            for entry in read_dir(&service.root)
                .map_err(internal)?
                .into_iter()
                .flatten()
            {
                let entry = entry.map_err(internal)?;
                let name = entry.file_name();
                let Some(id) = name.to_str().filter(|id| valid_id(id)) else {
                    continue;
                };
                if entry.file_type().map_err(internal)?.is_dir()
                    && let Ok(source) = service.load(id)
                    && source.kind == "git"
                    && (!source.fetch_container.is_empty() || source.state == "interrupted")
                {
                    sources.push(source);
                }
            }
            Ok(sources)
        })
        .await?;
        if sources.is_empty() {
            return Ok(());
        }
        let owner = self.owner().await?;
        let docker = self.docker.service().ok_or(Error::Closed)?;
        for mut source in sources {
            let target = if source.fetch_container.is_empty() {
                name_for(&source.id)
            } else {
                source.fetch_container.clone()
            };
            if docker
                .cleanup_website_fetch(&target, &source.id, &owner)
                .await
                .is_ok()
            {
                source.fetch_container.clear();
            } else {
                source.fetch_container = target;
            }
            let service = self.clone();
            blocking(move || service.save(&source)).await?;
        }
        Ok(())
    }
}

fn validate(input: &Input) -> Result<(), Error> {
    let reference = input.git_ref.as_deref().unwrap_or_default();
    let token = input.token.as_deref().unwrap_or_default();
    if input.url.len() > 2048
        || reference.len() > 256
        || token.len() > 8192
        || reference.starts_with('-')
        || [reference, token]
            .iter()
            .any(|value| value.contains(['\0', '\n', '\r']))
    {
        return Err(Error::Invalid("Git 地址、引用或令牌无效".into()));
    }
    let authority = input
        .url
        .strip_prefix("https://")
        .and_then(|rest| rest.split(['/', '?', '#']).next());
    if authority.is_none_or(|host| host.is_empty() || host.contains('@'))
        || input
            .url
            .chars()
            .any(|ch| ch.is_ascii_control() || ch == '\\')
        || !reqwest::Url::parse(&input.url).is_ok_and(|url| {
            url.scheme() == "https"
                && url.host().is_some()
                && url.username().is_empty()
                && url.password().is_none()
                && url.query().is_none_or(str::is_empty)
                && url.fragment().is_none_or(str::is_empty)
        })
    {
        return Err(Error::Invalid("Git 仅支持不含凭据的 HTTPS 地址".into()));
    }
    Ok(())
}

fn name_for(id: &str) -> String {
    format!("elysian-website-source-{id}")
}

fn tar_files(files: &[(&str, Option<&[u8]>, u32)]) -> Result<Bytes, Error> {
    let mut archive = tar::Builder::new(Vec::new());
    for (name, body, mode) in files {
        let mut header = tar::Header::new_gnu();
        let entry = if body.is_some() {
            tar::EntryType::Regular
        } else {
            tar::EntryType::Directory
        };
        let body = body.unwrap_or_default();
        header.set_entry_type(entry);
        header.set_uid(65532);
        header.set_gid(65532);
        header.set_mode(*mode);
        header.set_size(body.len() as u64);
        archive
            .append_data(&mut header, name, body)
            .map_err(internal)?;
    }
    archive.into_inner().map(Bytes::from).map_err(internal)
}
