use super::{
    RuntimeCatalog,
    deployments::Ledger,
    proxy, registry,
    sources::{self, Sources},
};
use crate::{
    caddy,
    docker::{ContainerMutation, Docker, LifecycleFailure},
    maintenance::Permit,
    task_records::{Reservation, Reservations},
};
use rustls_pki_types::{CertificateDer, pem::PemObject};
use serde::Serialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    collections::HashSet,
    fmt::Write,
    future::Future,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};
use tokio::sync::{Mutex as AsyncMutex, Semaphore, watch};
use tokio_util::{sync::CancellationToken, task::TaskTracker};

mod agent;
mod changes;
mod inputs;
pub(crate) use agent::{
    AgentRead, AgentWrite, ReadInput, WriteInput, website_task_binding, website_task_matches,
};
pub(crate) use changes::{DeploymentMutation, Mutation};

#[derive(Clone)]
pub(crate) struct Websites {
    registry: PathBuf,
    certificates: PathBuf,
    socket: PathBuf,
    docker: Docker,
    firewall: Option<crate::firewall::Service>,
    project_writes: Arc<Reservations>,
    registry_writes: Arc<Mutex<()>>,
    proxy_writes: Arc<tokio::sync::Mutex<()>>,
    tasks: Arc<Mutex<TaskTracker>>,
    pub(crate) runtimes: RuntimeCatalog,
    pub(crate) sources: Sources,
    deployments: Ledger,
    deployment_admissions: Arc<AsyncMutex<()>>,
    deployment_jobs: Arc<Mutex<std::collections::HashMap<String, DeploymentJob>>>,
    deployment_workers: Arc<Semaphore>,
}

#[derive(Clone)]
struct DeploymentJob {
    cancel: CancellationToken,
    finished: watch::Receiver<bool>,
}

#[derive(Serialize)]
pub(crate) struct List {
    projects: Vec<Value>,
    proxy: Proxy,
}

#[derive(Serialize)]
struct Proxy {
    state: &'static str,
    detail: Option<String>,
}

#[derive(Serialize)]
pub(crate) struct Reconciled {
    proxy: Proxy,
    applied: bool,
}

pub(crate) enum Error {
    InvalidContainerId,
    InvalidCertificateReference,
    NotFound(String),
    NoContainer,
    MissingContainer,
    SourceNotFound,
    DeploymentNotFound,
    TooLarge(String),
    Invalid(String),
    Conflict(String),
    Unavailable(String),
    Closed,
    Engine(crate::docker::Error),
    Failed(String),
}

impl std::fmt::Display for Error {
    fn fmt(&self, out: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::InvalidContainerId => out.write_str("容器 ID 无效"),
            Self::InvalidCertificateReference => out.write_str("证书引用无效"),
            Self::NotFound(id) => write!(out, "未找到项目 {id}"),
            Self::NoContainer => out.write_str("站点没有容器"),
            Self::DeploymentNotFound => out.write_str("部署任务不存在"),
            Self::SourceNotFound => out.write_str("来源不存在或已过期"),
            Self::MissingContainer => out.write_str("站点容器已不存在"),
            Self::Closed => out.write_str("网站操作服务已停止"),
            Self::TooLarge(detail)
            | Self::Invalid(detail)
            | Self::Conflict(detail)
            | Self::Unavailable(detail)
            | Self::Failed(detail) => out.write_str(detail),
            Self::Engine(cause) => write!(out, "{cause}"),
        }
    }
}

impl Websites {
    pub(crate) fn new(
        root: &Path,
        socket: PathBuf,
        docker: Docker,
        firewall: Option<crate::firewall::Service>,
    ) -> Self {
        let sources = Sources::new(root, docker.clone());
        Self {
            registry: root.join("config/websites.json"),
            certificates: root.join("config/website-certificates"),
            socket,
            docker,
            firewall,
            project_writes: Arc::default(),
            registry_writes: Arc::default(),
            proxy_writes: Arc::default(),
            tasks: Arc::default(),
            runtimes: RuntimeCatalog::new(root),
            sources,
            deployments: Ledger::new(root),
            deployment_admissions: Arc::default(),
            deployment_jobs: Arc::default(),
            deployment_workers: Arc::new(Semaphore::new(
                sources::limit("ELYSIAN_DEPLOY_CONCURRENCY", 1).min(64) as usize,
            )),
        }
    }

    pub(crate) fn available(&self) -> bool {
        self.docker.service().is_some()
    }

    pub(crate) async fn track_write<T: Send + 'static>(
        &self,
        permit: Option<Permit>,
        operation: impl Future<Output = Result<T, Error>> + Send + 'static,
    ) -> Result<T, Error> {
        let task = {
            let tasks = self.tasks.lock().expect("website tasks lock");
            if tasks.is_closed() {
                return Err(Error::Closed);
            }
            tasks.spawn(async move {
                let _permit = permit;
                operation.await
            })
        };
        task.await
            .map_err(|_| Error::Failed("网站操作任务执行失败".into()))?
    }

    pub(crate) async fn submit_git(
        &self,
        input: super::GitSourceInput,
        permit: Option<Permit>,
    ) -> Result<super::Source, Error> {
        let (accepted, result) = tokio::sync::oneshot::channel();
        {
            let tasks = self.tasks.lock().expect("website tasks lock");
            if tasks.is_closed() {
                return Err(Error::Closed);
            }
            let sources = self.sources.clone();
            let runtimes = self.runtimes.clone();
            tasks.spawn(async move {
                let _permit = permit;
                sources.git(input, runtimes, accepted).await;
            });
        }
        result
            .await
            .map_err(|_| Error::Failed("Git 来源准备任务未启动".into()))?
    }

    pub(crate) async fn recover_sources(&self) -> Result<(), Error> {
        let sources = self.sources.clone();
        let deployments = self.deployments.clone();
        self.tasks
            .lock()
            .expect("website tasks lock")
            .spawn(async move { sources.cleanup_loop(deployments).await });
        let tasks = self.recover_deployments().await;
        let sources = self.sources.recover().await;
        tasks.and(sources)
    }

    pub(crate) async fn close(&self) {
        self.sources.shutdown();
        let tasks = {
            let tasks = self.tasks.lock().expect("website tasks lock");
            tasks.close();
            tasks.clone()
        };
        tokio::join!(tasks.wait(), self.runtimes.close());
    }

    async fn read_registry(&self) -> Result<Vec<registry::Record>, Error> {
        let path = self.registry.clone();
        tokio::task::spawn_blocking(move || registry::list(&path))
            .await
            .map_err(|_| Error::Failed("无法读取网站登记".into()))?
            .map_err(|error| Error::Failed(error.to_string()))
    }

    async fn record(&self, id: &str) -> Result<registry::Record, Error> {
        self.read_registry()
            .await?
            .into_iter()
            .find(|row| row.id == id)
            .ok_or_else(|| Error::NotFound(id.into()))
    }

    pub(crate) async fn logs(&self, id: &str) -> Result<Vec<String>, Error> {
        let row = self.record(id).await?;
        let container = row.container_id.as_deref().ok_or(Error::NoContainer)?;
        if !container_id(container) {
            return Err(Error::InvalidContainerId);
        }
        let docker = self.docker.service().expect("website service is available");
        let body = docker
            .container_log_tail(container)
            .await
            .map_err(|error| Error::Failed(error.to_string()))?;
        Ok(log_lines(&body))
    }

    pub(crate) async fn set_running(&self, id: &str, running: bool) -> Result<Value, Error> {
        let operation = if running {
            ContainerMutation::Start
        } else {
            ContainerMutation::Stop
        };
        self.change_container_state(id, None, operation, &mut false, async || Ok(()))
            .await
    }

    pub(crate) async fn agent_container_registered(&self, id: &str) -> Result<bool, Error> {
        Ok(self
            .read_registry()
            .await?
            .iter()
            .any(|row| row.container_id.as_deref() == Some(id)))
    }

    pub(crate) async fn agent_container_power(
        &self,
        container: &str,
        operation: ContainerMutation,
        authorize: impl AsyncFnOnce() -> Result<(), String>,
    ) -> Result<bool, LifecycleFailure> {
        let rows = self
            .read_registry()
            .await
            .map_err(|error| LifecycleFailure::new(error, false))?;
        let mut matches = rows
            .iter()
            .filter(|row| row.container_id.as_deref() == Some(container));
        let Some(row) = matches.next() else {
            return Ok(false);
        };
        if matches.next().is_some() {
            return Err(LifecycleFailure::new(
                "容器被多个网站登记引用，不能执行容器级操作",
                false,
            ));
        }
        if operation == ContainerMutation::Delete {
            return Err(LifecycleFailure::new("网站容器须在网站页处理", false));
        }
        let mut dispatched = false;
        self.change_container_state(
            &row.id,
            Some(container),
            operation,
            &mut dispatched,
            authorize,
        )
        .await
        .map_err(|error| LifecycleFailure::new(error, dispatched))?;
        Ok(true)
    }

    async fn change_container_state(
        &self,
        id: &str,
        expected: Option<&str>,
        operation: ContainerMutation,
        dispatched: &mut bool,
        authorize: impl AsyncFnOnce() -> Result<(), String>,
    ) -> Result<Value, Error> {
        let _write = self.reserve_project(id).await?;
        let row = self.record(id).await?;
        let container = row.container_id.as_deref().ok_or(Error::NoContainer)?;
        if expected.is_some_and(|expected| expected != container) {
            return Err(Error::Conflict(
                "网站登记的容器已变化，请回读实际状态".into(),
            ));
        }
        if !container_id(container) {
            return Err(Error::InvalidContainerId);
        }
        let docker = self.docker.service().expect("website service is available");
        let _container_guard = if expected.is_some() {
            Some(
                docker
                    .guard_container_mutation(
                        container,
                        row.container_name.as_deref().unwrap_or_default(),
                    )
                    .await
                    .map_err(Error::Engine)?,
            )
        } else {
            None
        };
        let before = docker
            .inspect_container(container)
            .await
            .map_err(Error::Engine)?
            .ok_or(Error::MissingContainer)?;
        verify_container(&row, &before, docker.self_id())?;
        authorize().await.map_err(Error::Conflict)?;
        *dispatched = true;
        if operation == ContainerMutation::Restart {
            docker
                .set_website_container_running(container, false)
                .await
                .map_err(Error::Engine)?;
            let stopped = docker
                .inspect_container(container)
                .await
                .map_err(Error::Engine)?
                .ok_or(Error::MissingContainer)?;
            verify_container(&row, &stopped, docker.self_id())?;
            if stopped["State"]["Running"].as_bool() != Some(false) {
                return Err(Error::Failed(
                    "站点容器停止结果未确认，请回读实际状态".into(),
                ));
            }
        }
        let running = operation != ContainerMutation::Stop;
        docker
            .set_website_container_running(container, running)
            .await
            .map_err(Error::Engine)?;

        let config = caddy::current_config(&self.socket)
            .await
            .unwrap_or(Value::Null);
        let after = docker
            .inspect_container(container)
            .await
            .map_err(Error::Engine)?
            .ok_or(Error::MissingContainer)?;
        verify_container(&row, &after, docker.self_id())?;
        if after["State"]["Running"].as_bool() != Some(running) {
            return Err(Error::Failed(
                "站点容器启停结果未确认，请回读实际状态".into(),
            ));
        }
        Ok(project(
            &row,
            running,
            container_pid(&after),
            route_applied(&row, managed_routes(&config).unwrap_or_default()),
            &fingerprints(&config),
        ))
    }

    async fn reserve_project(&self, id: &str) -> Result<Reservation<'_>, Error> {
        let reservation = self
            .project_writes
            .try_acquire(vec![id.into()])
            .ok_or_else(|| Error::Conflict("项目正在执行其他操作".into()))?;
        self.check_deployment(id).await?;
        Ok(reservation)
    }

    pub(crate) async fn reconcile_proxy(&self) -> Result<Reconciled, Error> {
        let _write = self.proxy_writes.lock().await;
        let rows = self.read_registry().await?;
        let directory = self.certificates.clone();
        let admin_listen = format!("unix/{}", self.socket.display());
        let listen = admin_listen.clone();
        let (rows, config) = tokio::task::spawn_blocking(move || {
            let config = proxy::build(&rows, &directory, &listen)?;
            Ok((rows, config))
        })
        .await
        .map_err(|_| Error::Failed("无法读取网站证书".into()))??;
        let current = match caddy::current_config(&self.socket).await {
            Ok(config) => config,
            Err(cause) => {
                return Ok(Reconciled {
                    proxy: Proxy {
                        state: "unavailable",
                        detail: Some(cause.detail()),
                    },
                    applied: false,
                });
            }
        };
        let expected = rows.iter().filter_map(proxy::domain).collect();
        if proxy::is_foreign(&current, &expected, &admin_listen) {
            return Err(Error::Conflict(
                "宿主 Caddy 存在面板外的配置，拒绝覆盖".into(),
            ));
        }
        caddy::load(&self.socket, &config).await.map_err(|cause| {
            Error::Failed(format!("反向代理配置下发被拒绝：{}", cause.detail()))
        })?;
        let detail = caddy::current_config(&self.socket)
            .await
            .ok()
            .and_then(|current| {
                missing_route_detail(&rows, managed_routes(&current).unwrap_or_default())
            });
        Ok(Reconciled {
            applied: detail.is_none(),
            proxy: Proxy {
                state: "active",
                detail,
            },
        })
    }

    pub(crate) async fn list(&self) -> Result<List, Error> {
        let docker = self.docker.service().expect("website service is available");
        let rows = self.read_registry().await?;
        let config = caddy::current_config(&self.socket).await;
        let fingerprints = config.as_ref().ok().map(fingerprints).unwrap_or_default();
        let routes = config
            .as_ref()
            .ok()
            .and_then(managed_routes)
            .unwrap_or_default();
        let mut projects = Vec::with_capacity(rows.len());
        for row in &rows {
            let mut running = false;
            let mut pid = None;
            if let Some(id) = &row.container_id {
                if !container_id(id) {
                    return Err(Error::InvalidContainerId);
                }
                let info = docker
                    .inspect_container(id)
                    .await
                    .map_err(|error| Error::Failed(error.to_string()))?;
                if let Some(info) = info {
                    running = info["State"]["Running"].as_bool().unwrap_or(false);
                    pid = container_pid(&info);
                }
            }
            projects.push(project(
                row,
                running,
                pid,
                route_applied(row, routes),
                &fingerprints,
            ));
        }
        let proxy = match config {
            Ok(_) => Proxy {
                state: "active",
                detail: missing_route_detail(&rows, routes),
            },
            Err(error) => Proxy {
                state: "unavailable",
                detail: Some(error.detail()),
            },
        };
        Ok(List { projects, proxy })
    }
}

async fn blocking<T: Send + 'static>(
    operation: impl FnOnce() -> Result<T, Error> + Send + 'static,
) -> Result<T, Error> {
    tokio::task::spawn_blocking(operation)
        .await
        .map_err(|_| Error::Failed("网站文件操作未完成".into()))?
}

fn container_pid(info: &Value) -> Option<i64> {
    info["State"]["Pid"]
        .as_f64()
        .filter(|pid| *pid > 0.0)
        .map(|pid| pid as i64)
}

fn verify_container(row: &registry::Record, info: &Value, self_id: &str) -> Result<(), Error> {
    let id = row.container_id.as_deref().expect("configured container");
    let name = row.container_name.as_deref().unwrap_or_default();
    let image = row.image_ref.as_deref().unwrap_or_default();
    let kind = if row.deployment_target == "static" {
        "html"
    } else {
        &row.kind
    };
    let (version, destination) = if kind == "html" {
        ("html", "/usr/share/nginx/html")
    } else {
        (row.runtime_version.as_deref().unwrap_or("html"), "/app")
    };
    let config = &info["Config"];
    let labels = &config["Labels"];
    if self_id.starts_with(id)
        || info["Name"]
            .as_str()
            .and_then(|name| name.strip_prefix('/'))
            != Some(name)
        || config["Image"] != image
        || labels["elysian.managed"] != "true"
        || labels["elysian.website"] != "true"
        || labels["elysian.website.project"] != row.id
        || labels["elysian.website.kind"] != kind
        || labels["elysian.website.version"] != version
    {
        return Err(Error::Failed("站点容器身份核对失败".into()));
    }
    let source = row
        .current_release
        .as_ref()
        .map_or(row.root_dir.as_str(), |release| &release.directory);
    if !info["Mounts"]
        .as_array()
        .into_iter()
        .flatten()
        .any(|mount| {
            mount["Type"] == "bind"
                && mount["Source"] == source
                && mount["Destination"] == destination
        })
    {
        return Err(Error::Failed("站点容器挂载身份核对失败".into()));
    }
    Ok(())
}

fn route_applied(row: &registry::Record, routes: &[Value]) -> bool {
    proxy::domain(row).is_some_and(|domain| site_applied(routes, domain, row.port))
}

fn missing_route_detail(rows: &[registry::Record], routes: &[Value]) -> Option<String> {
    let expected: HashSet<_> = rows.iter().filter_map(proxy::domain).collect();
    let applied: HashSet<_> = rows
        .iter()
        .filter(|row| route_applied(row, routes))
        .filter_map(proxy::domain)
        .collect();
    let count = expected.difference(&applied).count();
    (count > 0).then(|| format!("{count} 个站点的路由未下发"))
}

fn log_lines(mut body: &[u8]) -> Vec<String> {
    let mut stripped = Vec::with_capacity(body.len());
    while let Some((header, rest)) = body.split_first_chunk::<8>() {
        let size = u32::from_be_bytes(header[4..].try_into().unwrap()) as usize;
        let Some((payload, next)) = rest.split_at_checked(size) else {
            break;
        };
        stripped.extend_from_slice(payload);
        body = next;
    }
    stripped.extend_from_slice(body);
    elysian_go_compat::repair_utf8(&stripped)
        .split('\n')
        .filter(|line| !line.is_empty())
        .map(str::to_owned)
        .collect()
}

fn project(
    row: &registry::Record,
    running: bool,
    pid: Option<i64>,
    route_applied: bool,
    fingerprints: &HashSet<String>,
) -> Value {
    let certificate = row.certificate.as_ref().map(|cert| {
        json!({
            "issuer": cert.issuer,
            "notAfter": cert.not_after,
            "fingerprint256": cert.fingerprint256,
            "applied": fingerprints.contains(&cert.fingerprint256),
        })
    });
    let mut project = json!({
        "id":row.id, "kind":row.kind, "name":row.name, "pid":pid,
        "containerId":row.container_id, "port":row.port, "runtimeVersion":row.runtime_version,
        "rootDir":row.root_dir, "runState":if running { "running" } else { "stopped" },
        "accessMode":row.access_mode, "domain":row.domain, "routeApplied":route_applied,
        "expiryAt":row.expiry_at, "note":row.note, "certificate":certificate, "category":row.category,
        "deployCommand":row.deploy_command, "gitUrl":row.git_url,
        "traffic":{"todayMb":0,"totalGb":0},
    });
    if let Some(release) = &row.current_release {
        let mut release = json!(release);
        release["containerId"] = json!(row.container_id.as_deref().unwrap_or_default());
        release["containerName"] = json!(row.container_name.as_deref().unwrap_or_default());
        release["command"] = json!(row.deploy_command.as_deref().unwrap_or_default());
        project["currentRelease"] = release;
    }
    if let Some(release) = &row.previous_release {
        project["previousRelease"] = json!(release);
    }
    if !row.build_runtime_version.is_empty() {
        project["buildRuntimeVersion"] = json!(row.build_runtime_version);
    }
    if !row.deployment_target.is_empty() {
        project["deploymentTarget"] = json!(row.deployment_target);
    }
    project
}

fn container_id(id: &str) -> bool {
    id.len() == 64
        && id
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

fn managed_routes(config: &Value) -> Option<&[Value]> {
    let server = &config["apps"]["http"]["servers"]["elysian"];
    let listeners = server["listen"].as_array()?;
    if !listeners.iter().any(|item| item == ":443") || listeners.iter().any(|item| item == ":80") {
        return None;
    }
    server["routes"].as_array().map(Vec::as_slice)
}

fn site_applied(routes: &[Value], domain: &str, port: i64) -> bool {
    let mut matches = routes.iter().flat_map(|route| {
        route["match"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(move |matcher| {
                let hosts = matcher["host"].as_array()?;
                hosts
                    .iter()
                    .any(|host| host == domain)
                    .then_some((route, hosts))
            })
    });
    let Some((route, hosts)) = matches.next() else {
        return false;
    };
    if matches.next().is_some() || hosts.len() != 1 || route["match"].as_array().unwrap().len() != 1
    {
        return false;
    }
    let Some([handle]) = route["handle"].as_array().map(Vec::as_slice) else {
        return false;
    };
    let Some([upstream]) = handle["upstreams"].as_array().map(Vec::as_slice) else {
        return false;
    };
    handle["handler"] == "reverse_proxy" && upstream["dial"] == format!("127.0.0.1:{port}")
}

fn fingerprints(config: &Value) -> HashSet<String> {
    config["apps"]["tls"]["certificates"]["load_pem"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|row| fingerprint(row["certificate"].as_str()?))
        .collect()
}

pub(super) fn fingerprint(pem: &str) -> Option<String> {
    const BEGIN: &str = "-----BEGIN CERTIFICATE-----";
    const END: &str = "-----END CERTIFICATE-----";
    let start = pem.find(BEGIN)?;
    let leaf = &pem[start..];
    let end = leaf.find(END)? + END.len();
    let der = CertificateDer::from_pem_slice(&leaf.as_bytes()[..end]).ok()?;
    webpki::anchor_from_trusted_cert(&der).ok()?;
    let mut value = String::with_capacity(95);
    for (index, byte) in Sha256::digest(der.as_ref()).iter().enumerate() {
        if index != 0 {
            value.push(':');
        }
        write!(&mut value, "{byte:02X}").expect("formatting certificate fingerprint");
    }
    Some(value)
}
