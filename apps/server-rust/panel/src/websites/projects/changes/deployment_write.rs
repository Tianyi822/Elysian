mod artifact;
mod build;
mod publish;

use super::{
    ALL_PROJECTS, Error, HTML_IMAGE, Websites, blocking, conflict, failed, inputs, invalid,
    io_failure, registry,
};
use crate::{
    maintenance::Permit,
    random_id::uuid_v4,
    tools::Ticket,
    websites::{
        Source, SourceMode,
        deployments::{
            Task,
            request::{self, Config, Input},
            timestamp,
        },
        sources::{self, analysis::Candidate, valid_id},
    },
};
use serde_json::{Value, json};
use std::time::Duration;
use tokio::sync::{oneshot, watch};
use tokio_util::sync::CancellationToken;

pub(crate) enum DeploymentMutation {
    Submit(Value),
    Resume(String, Value),
    Rollback(String),
}

pub(in crate::websites) enum AgentDeployment {
    Submit(Box<Input>),
    Rollback {
        project_id: String,
        request_id: String,
        release_id: String,
    },
}

enum DeploymentRequest {
    Web(DeploymentMutation),
    Agent(AgentDeployment, CancellationToken),
}

impl Websites {
    pub(crate) async fn start_deployment(
        &self,
        mutation: DeploymentMutation,
        permit: Option<Permit>,
    ) -> Result<Value, Error> {
        self.run_deployment_request(DeploymentRequest::Web(mutation), permit)
            .await
    }

    pub(in crate::websites) async fn start_agent_deployment(
        &self,
        mutation: AgentDeployment,
        ticket: Ticket,
        cancel: CancellationToken,
    ) -> Result<Value, Error> {
        self.run_deployment_request(DeploymentRequest::Agent(mutation, cancel), ticket)
            .await
    }

    async fn run_deployment_request(
        &self,
        request: DeploymentRequest,
        permit: impl Send + 'static,
    ) -> Result<Value, Error> {
        let service = self.clone();
        let (accepted, result) = oneshot::channel();
        {
            let tasks = self.tasks.lock().expect("website tasks lock");
            if tasks.is_closed() {
                return Err(Error::Closed);
            }
            tasks.spawn(async move {
                let _permit = permit;
                let admission = service.deployment_admissions.lock().await;
                let job = match request {
                    DeploymentRequest::Web(DeploymentMutation::Submit(body)) => {
                        match decode(body) {
                            Ok(input) => service.submit_deployment(input).await,
                            Err(error) => Err(error),
                        }
                    }
                    DeploymentRequest::Web(DeploymentMutation::Resume(id, body)) => {
                        service.resume_deployment(id, body).await
                    }
                    DeploymentRequest::Web(DeploymentMutation::Rollback(id)) => {
                        service.queue_rollback(&id, None).await
                    }
                    DeploymentRequest::Agent(_, cancel) if cancel.is_cancelled() => {
                        Err(invalid("调用已取消"))
                    }
                    DeploymentRequest::Agent(AgentDeployment::Submit(input), _) => {
                        service.submit_deployment(*input).await
                    }
                    DeploymentRequest::Agent(
                        AgentDeployment::Rollback {
                            project_id,
                            request_id,
                            release_id,
                        },
                        _,
                    ) => {
                        service
                            .queue_rollback(&project_id, Some((&request_id, &release_id)))
                            .await
                    }
                };
                match job {
                    Ok((task, true)) => {
                        let id = task.id().to_owned();
                        let cancel = service.sources.cancellation();
                        let (done, finished) = watch::channel(false);
                        service
                            .deployment_jobs
                            .lock()
                            .expect("deployment jobs lock")
                            .insert(
                                id.clone(),
                                crate::websites::projects::DeploymentJob {
                                    cancel: cancel.clone(),
                                    finished,
                                },
                            );
                        drop(admission);
                        let _ = accepted.send(Ok(task.into_value()));
                        service.run_deployment(&id, &cancel).await;
                        service
                            .deployment_jobs
                            .lock()
                            .expect("deployment jobs lock")
                            .remove(&id);
                        done.send_replace(true);
                    }
                    Ok((task, false)) => {
                        let _ = accepted.send(Ok(task.into_value()));
                    }
                    Err(error) => {
                        let _ = accepted.send(Err(error));
                    }
                }
            });
        }
        result.await.map_err(|_| failed("部署任务未启动"))?
    }

    async fn submit_deployment(&self, mut input: Input) -> Result<(Task, bool), Error> {
        if !valid_id(&input.request_id) {
            return Err(invalid("请求标识无效"));
        }
        let hash = request::digest(&input)?;
        let ledger = self.deployments.clone();
        let id = input.request_id.clone();
        let digest = hash.clone();
        if let Some(task) = blocking(move || ledger.retry(&id, &digest)).await? {
            return Ok((task, false));
        }
        inputs::validate_name(input.name.trim())?;
        let port = u16::try_from(input.port)
            .ok()
            .filter(|port| *port != 0)
            .ok_or_else(|| invalid("项目名称或端口无效"))?;
        let source_id = input.source_id.clone();
        let _source = self.sources.reserve(&source_id)?;
        let source = self.sources.get(source_id).await?;
        let (candidate, build, runtime) = self.deployment_config(&source, &input.config).await?;
        if input.config.tool_version.is_empty() {
            input.config.tool_version = tool_default(candidate).to_owned();
        }
        if !matches!(input.access.mode.as_str(), "direct" | "domain") {
            return Err(invalid("访问方式无效"));
        }
        let key = if input.project_id.is_empty() {
            ALL_PROJECTS
        } else {
            &input.project_id
        };
        let _project = self
            .project_writes
            .try_acquire(vec![key.into()])
            .ok_or_else(|| conflict("项目正在执行其他操作"))?;
        let certificate = if input.project_id.is_empty() {
            let access = inputs::access(&json!({
                "mode": input.access.mode, "domain": input.access.domain,
                "certificatePem": input.access.certificate_pem, "privateKeyPem": input.access.private_key_pem,
            }))?;
            let rows = self.read_registry().await?;
            if rows.iter().any(|row| row.name == input.name) {
                return Err(conflict("项目名称已存在"));
            }
            super::check_domain(&rows, "", access.domain.as_deref())?;
            self.check_port(port, &rows).await?;
            input.access.domain = access.domain.unwrap_or_default();
            if access.mode == "domain" {
                let material = access
                    .material
                    .ok_or_else(|| invalid("域名访问需要公开 CA 证书链与私钥"))?;
                crate::caddy::current_config(&self.socket)
                    .await
                    .map_err(|cause| failed(cause.detail()))?;
                Some(
                    self.stage_certificate(input.access.domain.clone(), material)
                        .await?,
                )
            } else {
                None
            }
        } else {
            let row = self.record(&input.project_id).await?;
            if row.name != input.name || row.port != input.port {
                return Err(invalid(
                    "重新部署保持项目名称与端口，请通过访问设置修改配置",
                ));
            }
            if row.kind != candidate.kind {
                return Err(invalid("重新部署的项目类型必须与原项目一致"));
            }
            input.access.mode = row.access_mode;
            input.access.domain = row.domain.unwrap_or_default();
            row.certificate
        };
        input.access.certificate_pem = None;
        input.access.private_key_pem = None;
        let test = if matches!(source.mode, SourceMode::Artifact) || input.config.skip_tests {
            "skipped"
        } else if candidate.test_steps.is_empty() && input.config.test_steps.is_none() {
            "absent"
        } else {
            "pending"
        };
        let stage = "等待构建资源";
        let task = new_task(
            &input,
            &hash,
            stage,
            test,
            &build,
            &runtime,
            certificate.as_ref(),
        )?;
        let ledger = self.deployments.clone();
        // A newly staged certificate is referenced by this receipt, any publication checkpoint,
        // or the installed registry. Keep it when a durable write may have completed.
        blocking(move || ledger.accept(task)).await
    }

    async fn resume_deployment(&self, id: String, body: Value) -> Result<(Task, bool), Error> {
        let ledger = self.deployments.clone();
        let key = id.clone();
        let task = blocking(move || ledger.get(&key)).await?;
        if task.state() != "awaiting-config" {
            return Err(conflict("任务没有等待补充配置"));
        }
        let job = self
            .deployment_jobs
            .lock()
            .expect("deployment jobs lock")
            .get(&id)
            .cloned();
        if let Some(mut job) = job {
            let _ = job.finished.wait_for(|done| *done).await;
        }
        let config: Config = decode(body)?;
        let previous: Config = decode(task.value("config").clone())?;
        if config.candidate_id != previous.candidate_id
            || config.build_version != previous.build_version
            || config.runtime_version != previous.runtime_version
            || config.target != previous.target
        {
            return Err(invalid("构建已完成，仅可补充入口、产物和启动命令"));
        }
        let _source = self.sources.reserve(task.source_id())?;
        let source = self.sources.get(task.source_id().to_owned()).await?;
        self.deployment_config(&source, &config).await?;
        let ledger = self.deployments.clone();
        Ok((blocking(move || ledger.resume(&id, config)).await?, true))
    }

    async fn queue_rollback(
        &self,
        id: &str,
        requested: Option<(&str, &str)>,
    ) -> Result<(Task, bool), Error> {
        let (request_id, release_id) = requested.unwrap_or_default();
        let digest = if requested.is_some() {
            if !valid_id(request_id) || !valid_id(release_id) {
                return Err(invalid("回滚需要固定请求标识和上一版本标识"));
            }
            let digest = request::digest(&["rollback", id, request_id, release_id])?;
            let ledger = self.deployments.clone();
            let (key, expected) = (request_id.to_owned(), digest.clone());
            if let Some(task) = blocking(move || ledger.retry(&key, &expected)).await? {
                return Ok((task, false));
            }
            digest
        } else {
            String::new()
        };
        let _reservation = self.reserve_project(id).await?;
        let row = self.record(id).await?;
        let release = row
            .previous_release
            .as_ref()
            .ok_or_else(|| invalid("没有上一成功版本可回滚"))?;
        if requested.is_some() && release.id != release_id {
            return Err(invalid("上一成功版本已变化，请重新读取并审批"));
        }
        let input = Input {
            source_id: release.source_id.clone(),
            project_id: row.id,
            request_id: request_id.into(),
            name: row.name,
            port: row.port,
            config: Config {
                candidate_id: "rollback".into(),
                target: release.target.clone(),
                command: release.command.clone(),
                runtime_version: release.runtime_version.clone(),
                build_version: release.build_version.clone(),
                skip_tests: true,
                ..Config::default()
            },
            ..Input::default()
        };
        let mut task = new_task(&input, &digest, "等待回滚", "skipped", "", "", None)?;
        task.set(
            "input",
            Input {
                project_id: input.project_id,
                request_id: input.request_id,
                ..Input::default()
            },
        );
        task.set("rollbackReleaseId", &release.id);
        let ledger = self.deployments.clone();
        blocking(move || ledger.accept(task)).await
    }

    pub(crate) async fn cancel_deployment(&self, id: String) -> Result<(), Error> {
        let token = self
            .deployment_jobs
            .lock()
            .expect("deployment jobs lock")
            .get(&id)
            .cloned();
        let ledger = self.deployments.clone();
        if let Some(job) = token {
            job.cancel.cancel();
            let task_id = id.clone();
            blocking(move || {
                ledger.update(&task_id, |task| {
                    if task.active() && task.state() != "unknown" {
                        task.set("stage", "正在取消并清理资源");
                        true
                    } else {
                        false
                    }
                })
            })
            .await?;
        }
        let ledger = self.deployments.clone();
        blocking(move || ledger.cancel_waiting(&id)).await
    }

    async fn run_deployment(&self, id: &str, cancel: &CancellationToken) {
        let clock = cancel.child_token();
        let timeout = Duration::from_secs(
            sources::limit("ELYSIAN_DEPLOY_TIMEOUT_SECONDS", 1200)
                .min(i64::MAX as u64 / 1_000_000_000),
        );
        let timer = clock.clone();
        let deadline = tokio::spawn(async move {
            tokio::time::sleep(timeout).await;
            timer.cancel();
        });
        let outcome = self.execute_deployment(id, &clock).await;
        deadline.abort();
        let ledger = self.deployments.clone();
        let id = id.to_owned();
        let cancelled = cancel.is_cancelled();
        if let Err(error) = blocking(move || {
            if let Err(cause) = outcome {
                if let Err(error) =
                    ledger.append_log(&id, format!("任务停止：{cause}\n").as_bytes())
                {
                    eprintln!("网站部署日志写入失败：{error}");
                }
                ledger.update(&id, |task| {
                    if !task.active() {
                        return false;
                    }
                    let (state, stage) = if task.unsettled() {
                        ("unknown", "清理或恢复结果未确认")
                    } else if cancelled {
                        ("cancelled", "已取消")
                    } else {
                        ("failed", "部署失败")
                    };
                    task.set("state", state);
                    task.set("stage", stage);
                    task.set("error", cause.to_string());
                    if task.text("testResult") == "pending" {
                        task.set("testResult", "failed");
                    }
                    true
                })?;
            }
            if ledger.get(&id)?.state() != "awaiting-config" {
                ledger.remove_work(&id)?;
            }
            Ok(())
        })
        .await
        {
            eprintln!("部署任务终态写入失败：{error}");
        }
    }

    async fn execute_deployment(&self, id: &str, cancel: &CancellationToken) -> Result<(), Error> {
        let slot = tokio::select! {
            biased;
            () = cancel.cancelled() => return Err(failed("部署已停止")),
            slot = self.deployment_workers.acquire() => slot.map_err(|_| Error::Closed)?,
        };
        let _slot = slot;
        let ledger = self.deployments.clone();
        let key = id.to_owned();
        let task = blocking(move || ledger.get(&key)).await?;
        let key = if task.project_id().is_empty() {
            format!("deployment-name:{}", task.text("name"))
        } else {
            task.project_id().to_owned()
        };
        let _project = self
            .project_writes
            .try_acquire(vec![key])
            .ok_or_else(|| conflict("项目正在执行其他操作"))?;
        if !task.value("rollbackReleaseId").is_null() {
            return self.publish_rollback(&task, cancel).await;
        }
        let source = self.sources.get(task.source_id().to_owned()).await?;
        let input: Input = decode(task.value("input").clone())?;
        let candidate = candidate(&source, &input.config)?;
        let prepared = self
            .prepare_artifact(&task, &source, candidate, &input.config, cancel)
            .await?;
        if let Some((app, artifact)) = prepared {
            self.publish_artifact(&task, &source, candidate, input, (&app, &artifact), cancel)
                .await?;
        }
        Ok(())
    }

    pub(super) async fn update_deployment(
        &self,
        id: &str,
        edit: impl FnOnce(&mut Task) + Send + 'static,
    ) -> Result<(), Error> {
        let ledger = self.deployments.clone();
        let id = id.to_owned();
        blocking(move || {
            ledger.update(&id, |task| {
                edit(task);
                true
            })
        })
        .await
    }

    async fn deployment_config<'a>(
        &self,
        source: &'a Source,
        config: &Config,
    ) -> Result<(&'a Candidate, String, String), Error> {
        let candidate = candidate(source, config)?;
        let is_source = matches!(source.mode, SourceMode::Source);
        validate_config(candidate, config, is_source)?;
        if candidate.kind == "html" || (config.target == "static" && !is_source) {
            return Ok((candidate, String::new(), HTML_IMAGE.into()));
        }
        let report = self.runtimes.get().await.map_err(Error::Unavailable)?;
        let catalog = &report.catalog;
        let entries = match candidate.kind.as_str() {
            "java" => &catalog.java,
            "node" => &catalog.node,
            "go" => &catalog.go,
            "python" => &catalog.python,
            _ => return Err(invalid("项目类型无效")),
        };
        let find = |version: &str| {
            entries
                .iter()
                .find(|entry| entry.version == version)
                .map(|entry| entry.image.clone())
        };
        let runtime = if config.target == "static" {
            HTML_IMAGE.into()
        } else {
            find(&config.runtime_version)
                .ok_or_else(|| invalid("运行时版本不在正式目录中，请刷新"))?
        };
        let mut build = if is_source {
            find(&config.build_version).ok_or_else(|| invalid("构建版本不在正式目录中，请刷新"))?
        } else {
            String::new()
        };
        if is_source && candidate.kind == "java" {
            build = build.replacen("-jre", "-jdk", 1);
        }
        Ok((candidate, build, runtime))
    }
}

fn decode<T: serde::de::DeserializeOwned>(value: Value) -> Result<T, Error> {
    serde_json::from_value(value).map_err(|_| invalid("部署请求格式无效"))
}

fn new_task(
    input: &Input,
    digest: &str,
    stage: &str,
    test: &str,
    build: &str,
    runtime: &str,
    certificate: Option<&registry::Certificate>,
) -> Result<Task, Error> {
    let now = timestamp();
    let mut task = Task::new(json!({
        "id": uuid_v4().map_err(io_failure)?, "sourceId":input.source_id, "name":input.name, "port":input.port,
        "state":"queued", "stage":stage, "createdAt":now, "updatedAt":now,
        "input":input, "config":input.config, "testResult":test, "previousRunning":false,
    }));
    for (key, value) in [
        ("requestDigest", digest),
        ("projectId", &input.project_id),
        ("buildImage", build),
        ("runtimeImage", runtime),
    ] {
        if !value.is_empty() {
            task.set(key, value);
        }
    }
    if let Some(certificate) = certificate {
        task.set("stagedCertificate", certificate);
    }
    Ok(task)
}

fn candidate<'a>(source: &'a Source, config: &Config) -> Result<&'a Candidate, Error> {
    if source.state != "ready" {
        return Err(invalid("来源尚未准备完成"));
    }
    source
        .report
        .as_ref()
        .and_then(|report| {
            report
                .candidates
                .iter()
                .find(|item| item.id == config.candidate_id)
        })
        .ok_or_else(|| invalid("请选择识别出的项目目录和构建工具"))
}

fn tool_default(c: &Candidate) -> &str {
    if !c.tool_version.is_empty() {
        return &c.tool_version;
    }
    match c.tool.as_str() {
        "maven" => "3.9.11",
        "gradle" => "8.14.3",
        "pnpm" => "10.17.1",
        "yarn" => "1.22.22",
        "bun" => "1.2.22",
        "uv" => "0.8.22",
        "poetry" => "2.2.1",
        _ => "",
    }
}

fn validate_config(c: &Candidate, cfg: &Config, source: bool) -> Result<(), Error> {
    if source && c.wrapper && matches!(c.tool.as_str(), "maven" | "gradle") {
        let parts = c.tool_version.split('.').collect::<Vec<_>>();
        if !(2..=3).contains(&parts.len())
            || !parts
                .iter()
                .all(|part| crate::websites::versions::digits(part))
        {
            return Err(invalid(
                "Wrapper 未声明可识别的精确工具版本，请修正 Wrapper distributionUrl",
            ));
        }
    }
    if !matches!(cfg.target.as_str(), "service" | "static") {
        return Err(invalid("请选择服务或静态站点部署目标"));
    }
    if cfg.target == "static" && !matches!(c.kind.as_str(), "html" | "node") {
        return Err(invalid("静态部署目标仅支持 HTML 或 Node 项目"));
    }
    if cfg.target == "service" && !(source && c.kind == "java" && cfg.command.is_empty()) {
        inputs::argv(&c.kind, Some(&cfg.command))?;
    }
    if cfg.entry.is_empty() && c.entries.len() > 1 {
        return Err(invalid("项目包含多个入口，请选择主类或 main 包"));
    }
    if c.tool == "javac" && cfg.entry.is_empty() && c.entries.len() != 1 {
        return Err(invalid("普通 Java 项目需要指定主类"));
    }
    if c.kind == "java"
        && !cfg
            .entry
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"_.$".contains(&b))
    {
        return Err(invalid("Java 主类名称无效"));
    }
    if c.kind == "go" && !cfg.entry.is_empty() {
        artifact::relative(&cfg.entry)?;
    }
    for steps in [&cfg.test_steps, &cfg.build_steps].into_iter().flatten() {
        if steps.len() > 20 {
            return Err(invalid("自定义步骤最多 20 条"));
        }
        if steps
            .iter()
            .any(|step| step.len() > 8192 || step.contains('\0'))
        {
            return Err(invalid("自定义步骤无效"));
        }
    }
    if let Some(warning) = c.warnings.iter().find(|warning| warning.contains("WAR")) {
        return Err(invalid(warning.clone()));
    }
    if c.kind == "html" && (cfg.test_steps.is_some() || cfg.build_steps.is_some()) {
        return Err(invalid(
            "HTML 静态目录只执行校验；自定义构建请使用 Node 项目",
        ));
    }
    let build = request::major(&cfg.build_version);
    let runtime = request::major(&cfg.runtime_version);
    let required = request::major(&c.required_version);
    if c.kind == "java" {
        if !source && runtime < required {
            return Err(invalid("JAR 字节码要求更高的运行 JRE，请调整版本"));
        }
        if source
            && cfg.target == "service"
            && runtime < if required == 0 { build } else { required }
        {
            return Err(invalid(
                "Java 运行 JRE 版本低于项目目标版本，请调整 JDK / JRE 或构建配置",
            ));
        }
        if source && required > build {
            return Err(invalid(format!(
                "项目要求 Java {required}，构建 JDK 版本不兼容"
            )));
        }
    }
    if source && c.tool == "gradle" {
        let version = if cfg.tool_version.is_empty() {
            tool_default(c)
        } else {
            &cfg.tool_version
        };
        if build < 17 && request::major(version) >= 9 {
            return Err(invalid("Gradle 9 需要 Java 17 或以上构建 JDK"));
        }
        let minimum = match build {
            17 => "7.3.0",
            18 => "7.5.0",
            19 => "7.6.0",
            20 => "8.3.0",
            21 => "8.5.0",
            22 => "8.8.0",
            23 => "8.10.0",
            24 => "8.14.0",
            25 => "9.1.0",
            26 => "9.4.0",
            27 => "9.8.0",
            _ => "",
        };
        if request::version_parts(version) < request::version_parts(minimum) {
            return Err(invalid(format!(
                "Gradle {version} 与所选构建 JDK 不兼容，需要 Gradle {minimum} 或调整 JDK"
            )));
        }
    }
    if !c.required_version.is_empty() {
        if c.kind == "node"
            && cfg.target == "service"
            && !request::satisfies(&cfg.runtime_version, &c.required_version)
        {
            return Err(invalid("运行时版本不满足项目声明的 Node 版本要求，请调整"));
        }
        if source
            && matches!(c.kind.as_str(), "node" | "python")
            && !request::satisfies(&cfg.build_version, &c.required_version)
        {
            return Err(invalid("构建版本不满足项目声明的版本要求，请调整"));
        }
        if source
            && c.kind == "go"
            && request::version_parts(&cfg.build_version)
                < request::version_parts(&c.required_version)
        {
            return Err(invalid("Go 构建版本低于 go.mod 声明版本"));
        }
    }
    if source
        && c.kind == "python"
        && cfg.target == "service"
        && cfg.runtime_version != cfg.build_version
    {
        return Err(invalid(
            "Python 独立依赖环境要求构建与运行版本一致，请调整版本",
        ));
    }
    Ok(())
}

fn check_cancel(cancel: &CancellationToken) -> Result<(), Error> {
    if cancel.is_cancelled() {
        Err(failed("部署已停止或超过执行时限"))
    } else {
        Ok(())
    }
}
