mod output;

use super::{
    BuildInput, Error, Result, Service,
    build_archive::{self, Archive, BuildClock},
    build_plan::BuildTarget,
    build_records::{active, unconfirmed, valid_id},
    lock_error, timestamp,
};
use crate::{docker::Docker, maintenance::Permit, random_id::uuid_v4, tools::Ticket};
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    future::Future,
    io,
    path::PathBuf,
    sync::{Arc, Mutex},
    time::{Duration, SystemTime},
};
use time::{OffsetDateTime, format_description::well_known::Rfc3339, macros::format_description};
use tokio::{
    sync::Semaphore,
    time::{Instant, sleep_until},
};
use tokio_util::{sync::CancellationToken, task::TaskTracker};

const WAITING: &str = "等待构建资源";
const INTERRUPTED: &str = "面板重启中断，未自动重新构建";
const UNKNOWN: &str = "构建停止结果未确认，资源保持占用";
const CANCELLED: &str = "构建已取消";

pub(super) struct Runner {
    live: Mutex<HashMap<String, CancellationToken>>,
    slots: Arc<Semaphore>,
    workers: TaskTracker,
    stop: CancellationToken,
    image_timeout: Duration,
    task_timeout: Duration,
    log_bytes: u64,
}

impl Runner {
    pub(super) fn new() -> Self {
        let positive = |name: &str, fallback| {
            std::env::var(name)
                .ok()
                .and_then(|value| {
                    let number: u64 = value.parse().ok()?;
                    (number > 0 && number <= i64::MAX as u64 && number.to_string() == value)
                        .then_some(number)
                })
                .unwrap_or(fallback)
        };
        let seconds = |name, default| {
            let value = Duration::from_secs(positive(name, default));
            if Instant::now().checked_add(value).is_some() {
                value
            } else {
                Duration::from_secs(default)
            }
        };
        Self {
            live: Mutex::default(),
            slots: Arc::new(Semaphore::new(
                positive("ELYSIAN_APP_BUILD_CONCURRENCY", 1).min(Semaphore::MAX_PERMITS as u64)
                    as usize,
            )),
            workers: TaskTracker::new(),
            stop: CancellationToken::new(),
            image_timeout: seconds("ELYSIAN_APP_BUILD_TIMEOUT_SECONDS", 1200),
            task_timeout: seconds("ELYSIAN_APP_BUILD_TASK_TIMEOUT_SECONDS", 3600),
            log_bytes: positive("ELYSIAN_APP_BUILD_LOG_BYTES", 2 << 20),
        }
    }
}

impl Service {
    pub(crate) async fn recover_builds(self: &Arc<Self>, logs: crate::logs::Logs) -> Result<()> {
        let service = self.clone();
        disk(move || {
            service.builds.visit(|mut row| {
                let id = row["id"].as_str().expect("validated record id").to_owned();
                if active(&row) || unconfirmed(&row) {
                    let uncertain = row["mayStillRun"] == true
                        || row["dispatchStatus"] == "dispatched"
                        || (row["dispatchStatus"]
                            .as_str()
                            .unwrap_or_default()
                            .is_empty()
                            && row["state"] != "queued");
                    row["state"] = json!("interrupted");
                    row["stage"] = json!(if uncertain { UNKNOWN } else { INTERRUPTED });
                    row["error"] = json!(if uncertain {
                        format!("{INTERRUPTED}；{UNKNOWN}")
                    } else {
                        INTERRUPTED.into()
                    });
                    if uncertain {
                        row["dispatchStatus"] = json!("dispatched");
                        row["mayStillRun"] = json!(true);
                    } else if row["dispatchStatus"]
                        .as_str()
                        .unwrap_or_default()
                        .is_empty()
                    {
                        row["dispatchStatus"] = json!("not-dispatched");
                    }
                    service.builds.save(&row)?;
                }
                service.builds.clear_archive(&id)
            })?;
            service.prune_builds()
        })
        .await?;

        let service = self.clone();
        self.runner.workers.spawn(async move {
            loop {
                tokio::select! {
                    _ = service.runner.stop.cancelled() => return,
                    _ = tokio::time::sleep(Duration::from_secs(3600)) => {}
                }
                let sibling = service.clone();
                if let Err(error) = disk(move || sibling.prune_builds()).await {
                    logs.runtime("error", "container-apps.builds", &error.to_string());
                }
            }
        });
        Ok(())
    }

    fn prune_builds(&self) -> Result<()> {
        let _guard = self.runner.live.lock().map_err(lock_error)?;
        let now = OffsetDateTime::now_utc();
        self.builds.visit(|row| {
            let created = row["createdAt"]
                .as_str()
                .and_then(|value| OffsetDateTime::parse(value, &Rfc3339).ok());
            if !unconfirmed(&row)
                && created.is_some_and(|created| now - created > Duration::from_secs(30 * 86400))
            {
                self.builds
                    .prune(row["id"].as_str().expect("validated record id"))?;
            }
            Ok(())
        })
    }

    pub(crate) async fn close_builds(&self) {
        if let Ok(_guard) = self.runner.live.lock() {
            self.runner.stop.cancel();
            self.runner.workers.close();
        }
        self.runner.workers.wait().await;
    }

    pub(crate) async fn submit_build(
        self: Arc<Self>,
        slug: String,
        input: BuildInput,
        docker: Docker,
        permit: Option<Permit>,
        approval: Option<(Ticket, CancellationToken)>,
    ) -> Result<Value> {
        let guard = self.lock(&slug).await?;
        let workspace = disk({
            let (service, slug) = (self.clone(), slug.clone());
            move || service.directory(&slug)
        })
        .await?;
        if !input.expected_digest.is_empty() {
            check_digest(
                workspace.clone(),
                input.expected_digest.clone(),
                BuildClock {
                    cancel: self.runner.stop.child_token(),
                    deadline: Instant::now() + self.runner.task_timeout,
                },
                "工作区内容已变化，请重新预览并审批",
            )
            .await?;
        }
        if !valid_id(&input.request_id) {
            return Err(Error::Invalid("请求标识无效".into()));
        }
        let (input, targets) = input.plan(workspace, slug.clone()).await?;
        let archived = serde_json::to_value(&input).map_err(io::Error::other)?;
        if let Some(existing) = disk({
            let (service, slug, archived) = (self.clone(), slug.clone(), archived.clone());
            move || {
                let _guard = service.runner.live.lock().map_err(lock_error)?;
                service.check_submission(&slug, &archived)
            }
        })
        .await?
        {
            return disk(move || {
                authorize(approval)?;
                Ok(existing)
            })
            .await;
        }
        for target in &targets {
            check_repository(&docker, &target.repository).await?;
        }
        disk(move || {
            let (_permit, _workspace) = (permit, guard);
            authorize(approval)?;
            let mut live = self.runner.live.lock().map_err(lock_error)?;
            if self.runner.stop.is_cancelled() {
                return Err(Error::Conflict("面板正在停止，暂不能提交构建".into()));
            }
            if let Some(existing) = self.check_submission(&slug, &archived)? {
                return Ok(existing);
            }
            let id = uuid_v4()?;
            let now = timestamp(SystemTime::now())?;
            let row = json!({
                "id": id, "slug": slug, "mode": input.mode(), "requestId": input.request_id,
                "state":"queued", "stage":WAITING, "createdAt":now, "updatedAt":now,
                "input":archived, "results":[], "dispatchStatus":"not-dispatched", "error":"",
            });
            self.builds.save(&row)?;
            let clock = BuildClock {
                cancel: self.runner.stop.child_token(),
                deadline: Instant::now() + self.runner.task_timeout,
            };
            live.insert(id.clone(), clock.cancel.clone());
            let service = self.clone();
            self.runner.workers.spawn(async move {
                service
                    .run_build(Job {
                        id,
                        slug,
                        input,
                        docker,
                        clock,
                    })
                    .await;
            });
            Ok(row)
        })
        .await
    }

    fn check_submission(&self, slug: &str, archived: &Value) -> Result<Option<Value>> {
        let mut existing = None;
        let mut unavailable = false;
        let mut same_workspace = false;
        self.builds.visit(|row| {
            if row["requestId"] == archived["requestId"] {
                existing = Some(row);
            } else if unconfirmed(&row) {
                unavailable |= !active(&row);
                same_workspace |= row["slug"] == slug;
            }
            Ok(())
        })?;
        if let Some(mut row) = existing {
            if row["input"] != *archived || row["slug"] != slug {
                return Err(Error::Invalid("请求标识已用于其他构建".into()));
            }
            if row["results"].as_array().is_some_and(Vec::is_empty) {
                row["results"] = Value::Null;
            }
            return Ok(Some(row));
        }
        if unavailable {
            return Err(Error::Conflict(UNKNOWN.into()));
        }
        if same_workspace {
            return Err(Error::Conflict("工作区已有进行中的构建任务".into()));
        }
        Ok(None)
    }

    pub(crate) fn cancel_build(&self, slug: &str, id: &str) -> Result<()> {
        self.directory(slug)?;
        let live = self.runner.live.lock().map_err(lock_error)?;
        let row = self.builds.get(slug, id)?;
        if !active(&row) {
            return Err(Error::Conflict("构建已结束，无法取消".into()));
        }
        if let Some(cancel) = live.get(id) {
            cancel.cancel();
        }
        Ok(())
    }

    pub(crate) fn cancel_agent_build(
        &self,
        reference: &crate::task_records::Reference,
    ) -> Result<()> {
        let live = self.runner.live.lock().map_err(lock_error)?;
        let row = self
            .find_agent_build(reference)?
            .ok_or_else(|| Error::Missing("镜像构建任务不存在".into()))?;
        let observed = super::build_reference(&row);
        if reference.id.is_empty()
            || reference.request_id.is_empty()
            || !super::build_matches(reference, &observed)
        {
            return Err(Error::Conflict("镜像构建任务身份不匹配".into()));
        }
        if let Some(cancel) = live.get(&observed.id) {
            cancel.cancel();
        }
        Ok(())
    }

    async fn run_build(self: Arc<Self>, job: Job) {
        let mut log = BuildLog {
            service: self.clone(),
            id: job.id.clone(),
            writable: true,
        };
        log.line(format!(
            "已提交构建任务：{}（requestId {}）",
            job.id, job.input.request_id
        ))
        .await;
        let slots = self.runner.slots.clone();
        let outcome = async {
            let _slot = self
                .wait(&job.clock, async move {
                    slots
                        .acquire_owned()
                        .await
                        .map_err(io::Error::other)
                        .map_err(Error::from)
                })
                .await?;
            self.update(&job, |row| {
                row["state"] = json!("building");
                Ok(())
            })
            .await?;
            self.execute(&job, &mut log).await
        }
        .await;
        let outcome = outcome.map_err(|error| self.cause(&job.clock).unwrap_or(error));
        let (state, stage, message) = match outcome {
            Ok(()) => ("succeeded", "构建成功", String::new()),
            Err(error) if job.clock.cancel.is_cancelled() => {
                ("cancelled", "已取消", error.to_string())
            }
            Err(error) => ("failed", "构建失败", error.to_string()),
        };
        let done = self
            .update(&job, move |row| {
                if row["mayStillRun"] == true {
                    row["state"] = json!("interrupted");
                    row["stage"] = json!(UNKNOWN);
                    row["error"] = json!(format!("{message}；{UNKNOWN}"));
                } else {
                    row["state"] = json!(state);
                    row["stage"] = json!(stage);
                    row["error"] = json!(message);
                }
                Ok(())
            })
            .await;
        match done {
            Ok(row) => {
                let label = if unconfirmed(&row) {
                    "任务停止未确认"
                } else {
                    "任务终态"
                };
                log.line(format!(
                    "{label}：{}：{}",
                    row["state"].as_str().unwrap_or_default(),
                    row["error"].as_str().unwrap_or_default()
                ))
                .await;
            }
            Err(error) => log.line(format!("构建终态写入失败：{error}")).await,
        }
        let _ = disk({
            let service = self.clone();
            move || {
                service
                    .runner
                    .live
                    .lock()
                    .map_err(lock_error)?
                    .remove(&job.id);
                service.builds.clear_archive(&job.id)
            }
        })
        .await;
    }

    async fn execute(self: &Arc<Self>, job: &Job, log: &mut BuildLog) -> Result<()> {
        let workspace = disk({
            let (service, slug) = (self.clone(), job.slug.clone());
            move || {
                service.directory(&slug).map_err(|error| match error {
                    Error::Missing(_) => io::Error::other("工作区已被删除，任务中止").into(),
                    other => other,
                })
            }
        })
        .await?;
        let (_, targets) = self
            .wait(
                &job.clock,
                job.input.clone().plan(workspace.clone(), job.slug.clone()),
            )
            .await?;
        let row = disk({
            let (service, slug, id) = (self.clone(), job.slug.clone(), job.id.clone());
            move || service.builds.get(&slug, &id)
        })
        .await?;
        let time = row["createdAt"]
            .as_str()
            .and_then(|value| OffsetDateTime::parse(value, &Rfc3339).ok())
            .ok_or_else(|| io::Error::other("构建时间无效"))?;
        let date = time
            .format(format_description!(
                "[year][month][day]-[hour][minute][second]"
            ))
            .map_err(io::Error::other)?;
        let tag = format!("{date}-{}", &job.id[..4]);
        for target in &targets {
            let result = self.build_target(job, &workspace, target, &tag, log).await;
            let (state, image, message) = match &result {
                Ok(image) => ("succeeded", image.clone(), String::new()),
                Err(error) => ("failed", String::new(), error.to_string()),
            };
            let summary = json!({"target":target.target,"repository":target.repository,
                "tag":tag,"imageId":image,"state":state,"error":message});
            self.update(job, move |row| {
                if let Some(results) = row["results"].as_array_mut() {
                    results.push(summary);
                } else {
                    row["results"] = json!([summary]);
                }
                Ok(())
            })
            .await?;
            let image = result?;
            log.line(format!(
                "目标 {} 构建成功：{}:{tag}（{image}）",
                target.target, target.repository
            ))
            .await;
        }
        self.stage(job, "清理旧镜像".into()).await?;
        for target in &targets {
            self.clean_tags(job, &target.repository, log).await;
        }
        Ok(())
    }

    async fn build_target(
        self: &Arc<Self>,
        job: &Job,
        workspace: &std::path::Path,
        target: &BuildTarget,
        tag: &str,
        log: &mut BuildLog,
    ) -> Result<String> {
        self.wait(
            &job.clock,
            check_repository(&job.docker, &target.repository),
        )
        .await?;
        let context = target.context.clone();
        let dockerfile = target.dockerfile.clone();
        let engine_file = std::path::Path::new(&dockerfile)
            .strip_prefix(&context)
            .unwrap_or_else(|_| std::path::Path::new(&dockerfile))
            .to_string_lossy()
            .into_owned();
        let (work, path, clock) = (
            workspace.to_owned(),
            self.builds.archive(&job.id),
            job.clock.clone(),
        );
        self.stage(job, "打包构建上下文".into()).await?;
        let archive =
            disk(move || Archive::create(&work, &context, &dockerfile, path, &clock)).await?;
        if !job.input.expected_digest.is_empty() {
            check_digest(
                workspace.to_owned(),
                job.input.expected_digest.clone(),
                job.clock.clone(),
                "工作区内容已变化，未派发未经审批的构建上下文",
            )
            .await?;
        }
        self.stage(job, "校验镜像来源".into()).await?;
        self.wait(&job.clock, target.validate_snapshot(&archive.dockerfile))
            .await?;
        let query = build_query(job, target, tag, &engine_file);
        let reference = format!("{}:{tag}", target.repository);
        let tar = tokio::fs::File::from_std(archive.file.try_clone()?);
        let target_stage = format!("构建镜像 {}", target.repository);
        let service = self.clone();
        if let Some(error) = self.cause(&job.clock) {
            return Err(error);
        }
        self.update(job, move |row| {
            service.builds.visit(|other| {
                if other["id"] != row["id"] && !active(&other) && unconfirmed(&other) {
                    return Err(Error::Conflict(UNKNOWN.into()));
                }
                Ok(())
            })?;
            row["stage"] = json!(target_stage);
            row["dispatchStatus"] = json!("dispatched");
            row["mayStillRun"] = json!(true);
            Ok(())
        })
        .await?;
        let image_deadline = Instant::now() + self.runner.image_timeout;
        let engine = engine(&job.docker)?;
        let completed = self
            .wait(&job.clock, async {
                tokio::time::timeout_at(image_deadline, async {
                    let mut stream = engine
                        .start_workspace_build(&query, tar, archive.length)
                        .await
                        .map_err(|error| io::Error::other(format!("构建请求失败：{error}")))?;
                    let mut output = output::Output::default();
                    while let Some(chunk) = stream
                        .next_chunk()
                        .await
                        .map_err(|error| io::Error::other(format!("构建请求失败：{error:?}")))?
                    {
                        for line in output.consume(&chunk) {
                            log.line(line).await;
                        }
                    }
                    Ok::<_, Error>(output.failure(stream.status))
                })
                .await
                .map_err(|_| timeout_error("构建超时", self.runner.image_timeout))?
            })
            .await?;
        self.update(job, |row| {
            row["dispatchStatus"] = json!("finished");
            row.as_object_mut()
                .expect("record object")
                .remove("mayStillRun");
            Ok(())
        })
        .await?;
        if let Some(message) = completed {
            return Err(io::Error::other(message).into());
        }
        self.wait(&job.clock, async {
            tokio::time::timeout_at(image_deadline, engine.workspace_build_image(&reference))
                .await
                .map_err(|_| timeout_error("构建超时", self.runner.image_timeout))?
                .map_err(Error::from)
        })
        .await
    }

    async fn clean_tags(&self, job: &Job, repository: &str, log: &mut BuildLog) {
        let Ok(engine) = engine(&job.docker) else {
            return;
        };
        let images = match self
            .wait(&job.clock, async {
                Ok(engine.build_repository_images(repository).await?)
            })
            .await
        {
            Ok(images) => images,
            Err(error) => {
                log.line(format!("清理旧镜像失败：{repository}：{error}"))
                    .await;
                return;
            }
        };
        let prefix = format!("{repository}:");
        let mut tags: Vec<_> = images
            .iter()
            .filter(|image| image["Labels"]["elysian.managed"] == "true")
            .filter_map(|image| image["RepoTags"].as_array())
            .flatten()
            .filter_map(Value::as_str)
            .filter(|tag| {
                tag.strip_prefix(&prefix).is_some_and(|tag| {
                    !tag.is_empty()
                        && tag != "latest"
                        && tag.bytes().all(|byte| {
                            byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-' | b'.')
                        })
                })
            })
            .collect();
        tags.sort_unstable();
        tags.dedup();
        let remove = tags.len().saturating_sub(2);
        for tag in tags.into_iter().take(remove) {
            if let Err(error) = self
                .wait(&job.clock, async {
                    Ok(engine.delete_workspace_build_tag(tag).await?)
                })
                .await
            {
                log.line(format!("清理旧镜像失败：{tag}：{error}")).await;
            }
        }
    }

    async fn stage(self: &Arc<Self>, job: &Job, stage: String) -> Result<()> {
        self.update(job, move |row| {
            row["stage"] = json!(stage);
            Ok(())
        })
        .await
        .map(|_| ())
    }

    async fn update(
        self: &Arc<Self>,
        job: &Job,
        change: impl FnOnce(&mut Value) -> Result<()> + Send + 'static,
    ) -> Result<Value> {
        let (service, slug, id) = (self.clone(), job.slug.clone(), job.id.clone());
        disk(move || {
            let _guard = service.runner.live.lock().map_err(lock_error)?;
            let mut row = service.builds.get(&slug, &id)?;
            if !active(&row) {
                return Err(Error::Conflict("构建任务已结束".into()));
            }
            change(&mut row)?;
            row["updatedAt"] = json!(timestamp(SystemTime::now())?);
            service.builds.save(&row)?;
            Ok(row)
        })
        .await
    }

    fn cause(&self, clock: &BuildClock) -> Option<Error> {
        if clock.cancel.is_cancelled() {
            return Some(io::Error::other(CANCELLED).into());
        }
        (Instant::now() >= clock.deadline)
            .then(|| timeout_error("构建任务超时", self.runner.task_timeout))
    }

    async fn wait<T>(
        &self,
        clock: &BuildClock,
        operation: impl Future<Output = Result<T>> + Send,
    ) -> Result<T> {
        tokio::select! {
            biased;
            _ = clock.cancel.cancelled() => Err(io::Error::other(CANCELLED).into()),
            _ = sleep_until(clock.deadline) => Err(timeout_error("构建任务超时", self.runner.task_timeout)),
            result = operation => result,
        }
    }
}

struct Job {
    id: String,
    slug: String,
    input: BuildInput,
    docker: Docker,
    clock: BuildClock,
}

struct BuildLog {
    service: Arc<Service>,
    id: String,
    writable: bool,
}

impl BuildLog {
    async fn line(&mut self, line: impl AsRef<[u8]>) {
        if self.writable {
            let (service, id) = (self.service.clone(), self.id.clone());
            let bytes = line.as_ref().to_vec();
            self.writable = disk(move || {
                Ok(service
                    .builds
                    .append(&id, &bytes, service.runner.log_bytes)?)
            })
            .await
            .unwrap_or(false);
        }
    }
}

async fn disk<T: Send + 'static>(work: impl FnOnce() -> Result<T> + Send + 'static) -> Result<T> {
    tokio::task::spawn_blocking(work)
        .await
        .map_err(io::Error::other)?
}

fn authorize(approval: Option<(Ticket, CancellationToken)>) -> Result<()> {
    if let Some((ticket, cancel)) = approval {
        ticket.consume_backend(&cancel).map_err(Error::Conflict)?;
    }
    Ok(())
}

fn engine(docker: &Docker) -> Result<&crate::docker::Service> {
    docker
        .service()
        .ok_or_else(|| io::Error::other("Docker 服务未就绪").into())
}

async fn check_repository(docker: &Docker, repository: &str) -> Result<()> {
    if engine(docker)?
        .build_repository_occupied(repository)
        .await?
    {
        return Err(Error::Conflict(format!(
            "镜像 {repository} 已被非面板构建的镜像占用，请换一个目标名或先删除该镜像"
        )));
    }
    Ok(())
}

async fn check_digest(
    workspace: PathBuf,
    expected: String,
    clock: BuildClock,
    message: &'static str,
) -> Result<()> {
    disk(move || {
        if build_archive::digest(&workspace, &clock)? != expected {
            return Err(Error::Conflict(message.into()));
        }
        Ok(())
    })
    .await
}

fn timeout_error(message: &str, duration: Duration) -> Error {
    let seconds = duration.as_secs();
    let display = if seconds >= 60 && seconds.is_multiple_of(60) {
        format!("{} 分钟", seconds / 60)
    } else {
        format!("{seconds} 秒")
    };
    io::Error::new(io::ErrorKind::TimedOut, format!("{message}（{display}）")).into()
}

fn build_query(job: &Job, target: &BuildTarget, tag: &str, dockerfile: &str) -> String {
    let mut query = form_urlencoded::Serializer::new(String::new());
    query
        .append_pair("version", "1")
        .append_pair("dockerfile", dockerfile)
        .append_pair("t", &format!("{}:{tag}", target.repository))
        .append_pair("t", &format!("{}:latest", target.repository))
        .append_pair("rm", "true")
        .append_pair("q", "false")
        .append_pair("memory", "2147483648")
        .append_pair("cpuquota", "200000")
        .append_pair("cpuperiod", "100000")
        .append_pair(
            "labels",
            &json!({"elysian.managed":"true", "elysian.build.slug":job.slug,
            "elysian.build.task":job.id})
            .to_string(),
        );
    if !target.args.is_empty() {
        query.append_pair("buildargs", &json!(target.args).to_string());
    }
    if !target.stage.is_empty() {
        query.append_pair("target", &target.stage);
    }
    query.finish()
}
