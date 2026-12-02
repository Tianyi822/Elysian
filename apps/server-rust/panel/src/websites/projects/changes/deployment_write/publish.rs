use super::{
    ALL_PROJECTS, Error, HTML_IMAGE, Input, Source, Task, Websites, artifact, blocking,
    check_cancel, conflict, failed, invalid, io_failure, registry, timestamp, uuid_v4,
};
use crate::websites::{
    projects::changes::{
        check_domain,
        containers::{is_running, kind, new_name, release_record},
    },
    sources::analysis::Candidate,
};
use serde_json::json;
use std::{
    fs, io,
    path::{Path, PathBuf},
    time::Duration,
};
use tokio_util::sync::CancellationToken;

impl Websites {
    pub(super) async fn publish_artifact(
        &self,
        task: &Task,
        source: &Source,
        c: &Candidate,
        input: Input,
        (app, artifact): (&Path, &str),
        cancel: &CancellationToken,
    ) -> Result<(), Error> {
        let image = task.text("runtimeImage");
        self.ensure_publish_images(image, cancel).await?;
        let _create_key = if task.project_id().is_empty() {
            Some(
                self.project_writes
                    .try_acquire(vec![ALL_PROJECTS.into()])
                    .ok_or_else(|| conflict("网站项目正在创建，请重试部署"))?,
            )
        } else {
            None
        };
        let _proxy = self.proxy_writes.lock().await;
        check_cancel(cancel)?;
        let rows = self.read_registry().await?;
        let previous = if task.project_id().is_empty() {
            None
        } else {
            Some(super::super::find(&rows, task.project_id())?.clone())
        };
        let mut row = if let Some(previous) = &previous {
            if previous.kind != c.kind {
                return Err(invalid("重新部署的项目类型必须与原项目一致"));
            }
            previous.clone()
        } else {
            if rows.iter().any(|row| row.name == input.name) {
                return Err(conflict("项目名称已存在"));
            }
            let port = u16::try_from(input.port).map_err(|_| invalid("端口无效"))?;
            self.check_port(port, &rows).await?;
            let domain = (input.access.mode == "domain").then_some(input.access.domain);
            check_domain(&rows, "", domain.as_deref())?;
            let root_dir = self.ensure_directory(input.name.clone()).await?;
            registry::Record {
                id: uuid_v4().map_err(io_failure)?,
                kind: c.kind.clone(),
                name: input.name,
                port: input.port,
                root_dir,
                domain,
                access_mode: input.access.mode,
                certificate: super::decode(task.value("stagedCertificate").clone())?,
                category: "development".into(),
                created_at: timestamp(),
                ..Default::default()
            }
        };
        let previous_running = match &previous {
            Some(previous) => self
                .inspect_registered(previous, false)
                .await?
                .as_ref()
                .is_some_and(is_running),
            None => false,
        };
        let project_id = row.id.clone();
        let _new_project = if previous.is_none() {
            Some(
                self.project_writes
                    .try_acquire(vec![project_id])
                    .ok_or_else(|| conflict("项目正在执行其他操作"))?,
            )
        } else {
            None
        };
        let config = input.config;
        let destination = Path::new(&row.root_dir)
            .join(".releases")
            .join(task.id())
            .join("app");
        let new_release = registry::Release {
            id: task.id().into(),
            created_at: timestamp(),
            source_id: task.source_id().into(),
            commit: source.commit.clone(),
            directory: path_text(&destination)?,
            target: config.target,
            build_image: task.text("buildImage").into(),
            runtime_image: image.into(),
            build_version: config.build_version,
            runtime_version: config.runtime_version,
            command: config.command,
            ..Default::default()
        };
        row.previous_release = previous.as_ref().map(previous_release).transpose()?;
        row.build_runtime_version = new_release.build_version.clone();
        row.deployment_target = new_release.target.clone();
        row.runtime_version = if row.deployment_target == "static" {
            None
        } else {
            Some(new_release.runtime_version.clone())
        };
        row.image_ref = Some(new_release.runtime_image.clone());
        row.deploy_command = Some(new_release.command.clone());
        row.note = input.note;
        row.git_url = (!source.git_url.is_empty()).then(|| source.git_url.clone());
        row.enabled = true;
        row.current_release = Some(new_release);
        row.container_id = None;
        row.container_name = Some(new_name()?);
        self.checkpoint(task.id(), &row, previous.as_ref(), previous_running)
            .await?;
        let prepared = {
            let task_root = PathBuf::from(row.root_dir.clone());
            let (app, artifact, kind, cancel) = (
                app.to_owned(),
                artifact.to_owned(),
                c.kind.clone(),
                cancel.clone(),
            );
            blocking(move || {
                let version = prepare_version(&task_root, &destination)?;
                artifact::copy_release(&app, &artifact, &destination, &kind, &cancel)?;
                fs::File::open(version)
                    .and_then(|dir| dir.sync_all())
                    .map_err(io_failure)
            })
            .await
        };
        if let Err(cause) = prepared {
            return Err(self.restore_after_failure(task.id(), cause).await);
        }
        let published = self
            .switch_release(task.id(), row, previous.as_ref(), &rows, cancel, false)
            .await?;
        if published.access_mode == "direct" {
            let opening = self.open_port(&published).await;
            if let Ok(value) = serde_json::to_value(opening) {
                self.deployment_log(
                    task.id(),
                    &format!(
                        "直连端口同步状态：{}",
                        value["state"].as_str().unwrap_or("unknown")
                    ),
                )
                .await;
            }
        }
        if let Some(previous) = previous.as_ref()
            && let Some(retired) = previous.previous_release.as_ref()
        {
            self.retire_release(task.id(), previous, retired).await;
        }
        Ok(())
    }

    pub(super) async fn publish_rollback(
        &self,
        task: &Task,
        cancel: &CancellationToken,
    ) -> Result<(), Error> {
        let read = self.record(task.project_id()).await?;
        let image = read
            .previous_release
            .as_ref()
            .ok_or_else(|| invalid("没有上一成功版本可回滚"))?
            .runtime_image
            .clone();
        self.ensure_publish_images(&image, cancel).await?;
        let _proxy = self.proxy_writes.lock().await;
        let rows = self.read_registry().await?;
        let prior = super::super::find(&rows, task.project_id())?;
        let old = prior
            .previous_release
            .as_ref()
            .filter(|release| {
                !release.id.is_empty()
                    && release.id == task.text("rollbackReleaseId")
                    && release.runtime_image == image
            })
            .ok_or_else(|| invalid("上一成功版本已变化，请重新读取"))?;
        verify_release_directory(&prior.root_dir, &old.directory).await?;
        let running = self
            .inspect_registered(prior, false)
            .await?
            .as_ref()
            .is_some_and(is_running);
        let mut next = release_record(prior, old);
        next.previous_release = prior.current_release.clone();
        next.build_runtime_version = old.build_version.clone();
        next.container_id = None;
        next.container_name = Some(new_name()?);
        self.checkpoint(task.id(), &next, Some(prior), running)
            .await?;
        self.switch_release(task.id(), next, Some(prior), &rows, cancel, true)
            .await?;
        if old.container_id != prior.container_id.as_deref().unwrap_or_default() {
            // Rollback now mounts this same directory in its replacement container.
            if let Err(error) = self.remove_managed(&release_record(prior, old)).await {
                self.deployment_log(task.id(), &format!("旧版本容器清理需要处理：{error}"))
                    .await;
            }
        }
        Ok(())
    }

    async fn ensure_publish_images(
        &self,
        image: &str,
        cancel: &CancellationToken,
    ) -> Result<(), Error> {
        let pull = async {
            self.engine()
                .website_fetch_image(image)
                .await
                .map_err(Error::Engine)?;
            if image != HTML_IMAGE {
                self.engine()
                    .website_fetch_image(HTML_IMAGE)
                    .await
                    .map_err(Error::Engine)?;
            }
            Ok(())
        };
        tokio::select! {
            biased;
            () = cancel.cancelled() => check_cancel(cancel),
            result = pull => result,
        }
    }

    async fn checkpoint(
        &self,
        id: &str,
        row: &registry::Record,
        previous: Option<&registry::Record>,
        running: bool,
    ) -> Result<(), Error> {
        let row = row.clone();
        let previous = previous.cloned();
        self.update_deployment(id, move |task| {
            task.set("state", "publishing");
            task.set("stage", "切换容器并检查内部端口");
            task.set("projectId", &row.id);
            task.set("pending", row);
            if let Some(previous) = previous {
                task.set("previous", previous);
            }
            task.set("previousRunning", running);
        })
        .await
    }

    async fn switch_release(
        &self,
        id: &str,
        mut row: registry::Record,
        previous: Option<&registry::Record>,
        rows: &[registry::Record],
        cancel: &CancellationToken,
        rollback: bool,
    ) -> Result<registry::Record, Error> {
        if let Err(error) = check_cancel(cancel) {
            return Err(self.restore_after_failure(id, error).await);
        }
        let name = row.container_name.clone().expect("checkpointed name");
        // A create transport failure can be ambiguous. Keep the name in the checkpoint for recovery.
        self.create_named_container(&mut row, name).await?;
        if let Some(release) = &mut row.current_release {
            release.container_id = row.container_id.clone().expect("candidate id");
            release.container_name = row.container_name.clone().expect("candidate name");
            if row.deployment_target == "static" {
                release.runtime_version.clear();
            }
        }
        let saved = row.clone();
        let business = async {
            self.update_deployment(id, move |task| task.set("pending", saved))
                .await?;
            self.inspect_registered(&row, false).await?;
            check_cancel(cancel)?;
            if let Some(old) = previous.and_then(|row| row.container_id.as_deref()) {
                self.engine()
                    .set_website_container_running(old, false)
                    .await
                    .map_err(Error::Engine)?;
            }
            check_cancel(cancel)?;
            let next = row.container_id.as_deref().expect("created id");
            self.engine()
                .set_website_container_running(next, true)
                .await
                .map_err(Error::Engine)?;
            if !self
                .inspect_registered(&row, false)
                .await?
                .as_ref()
                .is_some_and(is_running)
            {
                return Err(failed("新站点容器启动结果未确认"));
            }
            self.probe_release(id, &row, cancel).await?;
            check_cancel(cancel)?;
            self.save(&row.id, Some(row.clone())).await?;
            if row.domain.is_some() {
                let mut projected = rows
                    .iter()
                    .filter(|item| item.id != row.id)
                    .cloned()
                    .collect::<Vec<_>>();
                projected.push(row.clone());
                self.apply_proxy(rows, projected, false).await?;
            }
            Ok::<(), Error>(())
        }
        .await;
        if let Err(error) = business {
            return Err(self.restore_after_failure(id, error).await);
        }
        let release = row.current_release.clone();
        // If this write is ambiguous, startup follows the durable checkpoint or the completed receipt.
        self.update_deployment(id, move |task| {
            task.set("release", release);
            task.clear("pending");
            task.clear("previous");
            task.set("state", "succeeded");
            task.set(
                "stage",
                if rollback {
                    "已回滚"
                } else {
                    "发布成功"
                },
            );
        })
        .await?;
        Ok(row)
    }

    async fn restore_after_failure(&self, id: &str, error: Error) -> Error {
        let recovery = async {
            let ledger = self.deployments.clone();
            let key = id.to_owned();
            let task = blocking(move || ledger.get(&key)).await?;
            self.restore_deployment_locked(&task).await?;
            self.update_deployment(id, |task| {
                task.clear("pending");
                task.clear("previous");
            })
            .await
        };
        match tokio::time::timeout(Duration::from_secs(60), recovery).await {
            Ok(Ok(())) => error,
            Ok(Err(cause)) => failed(format!("{error}；恢复上一版本失败，需要处理：{cause}")),
            Err(_) => failed(format!("{error}；恢复上一版本结果未确认")),
        }
    }

    async fn probe_release(
        &self,
        task: &str,
        row: &registry::Record,
        cancel: &CancellationToken,
    ) -> Result<(), Error> {
        let owner = self.sources.owner().await?;
        let port = if kind(row) == "html" { 80 } else { row.port };
        let next = row.container_id.as_deref().expect("created id");
        let name = format!("elysian-website-deploy-{task}-probe");
        let script = format!(
            r#"addr=$(ip -4 -o addr show dev eth0 | awk '{{print $4}}' | cut -d/ -f1); for i in $(seq 1 60); do if [ -n "$addr" ] && nc -w 1 "$addr" {port} </dev/null; then exit 0; fi; sleep 1; done; exit 1"#
        );
        let body = json!({
            "Image": HTML_IMAGE, "User": "65532:65532",
            "Cmd": ["sh", "-c", &script], "Entrypoint": [],
            "Labels": {
                "elysian.managed": "true", "elysian.website.probe": "true",
                "elysian.website.deployment-owner": owner, "elysian.website.deployment-job": task,
            },
            "HostConfig": {
                "NetworkMode": format!("container:{next}"), "CapDrop": ["ALL"],
                "SecurityOpt": ["no-new-privileges:true"], "Memory": 64 << 20, "PidsLimit": 64,
            }
        });
        let checkpoint = name.clone();
        self.update_deployment(task, move |task| task.set("auxContainers", [checkpoint]))
            .await?;
        let probe = self
            .engine()
            .create_website_container(&name, &body)
            .await
            .map_err(Error::Engine)?;
        let operation = async {
            self.engine()
                .set_website_container_running(&probe, true)
                .await?;
            self.engine().wait_website_container(&probe).await
        };
        let status = tokio::select! {
            biased;
            () = cancel.cancelled() => Err(failed("部署已停止或超过执行时限")),
            result = tokio::time::timeout(Duration::from_secs(75), operation) => match result {
                Ok(Ok(0)) => Ok(()),
                Ok(Ok(code)) => Err(failed(format!("内部端口 {port} 未就绪（退出码 {code}）"))),
                Ok(Err(error)) => Err(Error::Engine(error)),
                Err(_) => Err(failed(format!("内部端口 {port} 就绪检查超时"))),
            },
        };
        self.engine()
            .cleanup_website_build(&name, &owner)
            .await
            .map_err(Error::Engine)?;
        self.update_deployment(task, |task| task.clear("auxContainers"))
            .await?;
        status
    }

    async fn retire_release(
        &self,
        task: &str,
        row: &registry::Record,
        retired: &registry::Release,
    ) {
        let old = release_record(row, retired);
        let current = row.current_release.as_ref();
        if current.is_some_and(|release| {
            release.container_id == retired.container_id || release.directory == retired.directory
        }) {
            return;
        }
        let result = async {
            self.remove_managed(&old).await?;
            if let Some(version) = managed_version_dir(&row.root_dir, &retired.directory) {
                self.remove_directory(path_text(version)?).await?;
            }
            Ok::<(), Error>(())
        }
        .await;
        if let Err(error) = result {
            self.deployment_log(task, &format!("旧版本容器清理需要处理：{error}"))
                .await;
        }
    }
}

fn previous_release(row: &registry::Record) -> Result<registry::Release, Error> {
    if let Some(release) = &row.current_release {
        return Ok(release.clone());
    }
    Ok(registry::Release {
        id: uuid_v4().map_err(io_failure)?,
        created_at: row.created_at.clone(),
        directory: row.root_dir.clone(),
        target: if kind(row) == "html" {
            "static".into()
        } else {
            "service".into()
        },
        runtime_image: row.image_ref.clone().unwrap_or_default(),
        runtime_version: row.runtime_version.clone().unwrap_or_default(),
        command: row.deploy_command.clone().unwrap_or_default(),
        container_id: row.container_id.clone().unwrap_or_default(),
        container_name: row.container_name.clone().unwrap_or_default(),
        ..Default::default()
    })
}

fn path_text(path: &Path) -> Result<String, Error> {
    path.to_str()
        .map(str::to_owned)
        .ok_or_else(|| invalid("发布目录无效"))
}

fn prepare_version<'a>(root: &Path, app: &'a Path) -> Result<&'a Path, Error> {
    let root = root.canonicalize().map_err(io_failure).and_then(|actual| {
        if actual == root {
            Ok(actual)
        } else {
            Err(invalid("项目根目录身份已改变，无法发布"))
        }
    })?;
    let releases = root.join(".releases");
    match fs::create_dir(&releases) {
        Ok(()) => {}
        Err(cause)
            if cause.kind() == io::ErrorKind::AlreadyExists
                && fs::symlink_metadata(&releases).is_ok_and(|metadata| metadata.is_dir()) => {}
        Err(cause) => return Err(io_failure(cause)),
    }
    let version = app.parent().expect("app has a version directory");
    fs::create_dir(version).map_err(io_failure)?;
    Ok(version)
}

fn managed_version_dir<'a>(root: &str, directory: &'a str) -> Option<&'a Path> {
    let root = Path::new(root);
    let app = Path::new(directory);
    let version = app.parent()?;
    if app.file_name()? == "app"
        && version.parent()? == root.join(".releases")
        && version.file_name()?.to_str().is_some_and(super::valid_id)
    {
        Some(version)
    } else {
        None
    }
}

async fn verify_release_directory(root: &str, directory: &str) -> Result<(), Error> {
    if directory != root && managed_version_dir(root, directory).is_none() {
        return Err(invalid("上一版本目录无效"));
    }
    let actual = tokio::fs::canonicalize(directory)
        .await
        .map_err(io_failure)?;
    if actual != Path::new(directory)
        || !tokio::fs::metadata(directory)
            .await
            .map_err(io_failure)?
            .is_dir()
    {
        return Err(invalid("上一版本目录身份已改变"));
    }
    Ok(())
}
