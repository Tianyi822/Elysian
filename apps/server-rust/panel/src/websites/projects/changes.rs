use super::{Error, Websites, blocking, inputs, project, registry, verify_container};
use crate::{
    caddy, docker,
    firewall::PortOpening,
    websites::{certificates, proxy},
};
use serde_json::{Value, json};
use std::{
    collections::HashSet,
    fs, io,
    os::unix::fs::DirBuilderExt,
    path::{Path, PathBuf},
};
use time::{OffsetDateTime, macros::format_description};

mod containers;
mod deploy_recovery;
mod deployment_write;
use containers::{changed_certificate, is_running, kind, release_record};
pub(super) use deployment_write::AgentDeployment;
pub(crate) use deployment_write::DeploymentMutation;

const ALL_PROJECTS: &str = "create";
const HTML_IMAGE: &str = "nginx:1.30.4-alpine3.24";

pub(crate) enum Mutation {
    Create,
    Update(String),
    Access(String),
    Delete(String),
}

impl Websites {
    pub(crate) async fn mutate(&self, mutation: Mutation, body: Value) -> Result<Value, Error> {
        match mutation {
            Mutation::Create => self.create(inputs::create(&body)?).await,
            Mutation::Update(id) => self.update(&id, inputs::update(&body)?).await,
            Mutation::Access(id) => self.set_access(&id, inputs::access(&body)?).await,
            Mutation::Delete(id) => {
                if body["confirm"] != "DELETE_WEBSITE_AND_DATA" {
                    return Err(invalid("必须确认删除站点及数据"));
                }
                self.remove(&id).await?;
                Ok(json!({"ok":true}))
            }
        }
    }

    fn engine(&self) -> &docker::Service {
        self.docker.service().expect("website service is available")
    }

    async fn save(&self, id: &str, replacement: Option<registry::Record>) -> Result<(), Error> {
        let id = id.to_owned();
        let path = self.registry.clone();
        let writer = self.registry_writes.clone();
        blocking(move || {
            let _write = writer.lock().expect("website registry writer");
            registry::write(&path, &id, replacement).map_err(io_failure)
        })
        .await
    }

    async fn check_image(&self, image: &str) -> Result<(), Error> {
        if !self
            .engine()
            .website_image_exists(image)
            .await
            .map_err(Error::Engine)?
        {
            return Err(conflict(format!("指定版本的运行时镜像尚未拉取：{image}")));
        }
        Ok(())
    }

    async fn check_port(&self, port: u16, rows: &[registry::Record]) -> Result<(), Error> {
        let engine = self.engine();
        if engine.policy().reserved_ports.contains(&port) {
            return Err(invalid(format!("宿主端口为面板保留：{port}")));
        }
        if matches!(port, 80 | 443) {
            return Err(invalid(format!("宿主端口由反向代理保留：{port}")));
        }
        if engine
            .website_port_in_use(port)
            .await
            .map_err(Error::Engine)?
        {
            return Err(conflict(format!("宿主端口已被占用：{port}/tcp")));
        }
        if rows.iter().any(|row| row.port == i64::from(port)) {
            return Err(conflict(format!("宿主端口已被站点占用：{port}")));
        }
        Ok(())
    }

    async fn open_port(&self, row: &registry::Record) -> PortOpening {
        let port = row.port as u16;
        match &self.firewall {
            Some(firewall) => {
                firewall
                    .ensure_public_tcp(port, &format!("Elysian 网站 {}", row.name))
                    .await
            }
            None => PortOpening::unavailable(port),
        }
    }

    async fn ensure_directory(&self, name: String) -> Result<String, Error> {
        let base = wwwroot(&self.engine().policy().mount_root)?;
        blocking(move || {
            let path = base.join(name);
            fs::DirBuilder::new()
                .recursive(true)
                .mode(0o755)
                .create(&base)
                .map_err(io_failure)?;
            if fs::canonicalize(&base).map_err(io_failure)? != base {
                return Err(invalid("站点目录经过符号链接，已拒绝"));
            }
            fs::DirBuilder::new()
                .mode(0o755)
                .create(&path)
                .or_else(|cause| {
                    if cause.kind() == io::ErrorKind::AlreadyExists && path.is_dir() {
                        Ok(())
                    } else {
                        Err(cause)
                    }
                })
                .map_err(io_failure)?;
            if !fs::canonicalize(&path)
                .map_err(io_failure)?
                .starts_with(&base)
            {
                return Err(invalid("站点目录经过符号链接，已拒绝"));
            }
            path.into_os_string()
                .into_string()
                .map_err(|_| invalid("站点目录无效"))
        })
        .await
    }

    async fn remove_directory(&self, directory: String) -> Result<(), Error> {
        let base = wwwroot(&self.engine().policy().mount_root)?;
        blocking(move || {
            let directory = Path::new(&directory);
            let Some(relative) = directory.strip_prefix(&base).ok().filter(|relative| {
                !relative.as_os_str().is_empty()
                    && relative
                        .components()
                        .all(|part| matches!(part, std::path::Component::Normal(_)))
            }) else {
                return Err(invalid("站点目录无效"));
            };
            let path = base.join(relative);
            match fs::canonicalize(&path) {
                Ok(actual) if actual.starts_with(&base) && actual != base => {}
                Ok(_) => return Err(invalid("站点目录经过符号链接，已拒绝")),
                Err(cause) if cause.kind() == io::ErrorKind::NotFound => return Ok(()),
                Err(cause) => return Err(io_failure(cause)),
            }
            match fs::remove_dir_all(path) {
                Ok(()) => Ok(()),
                Err(cause) if cause.kind() == io::ErrorKind::NotFound => Ok(()),
                Err(cause) => Err(io_failure(cause)),
            }
        })
        .await
    }

    async fn stage_certificate(
        &self,
        host: String,
        material: proxy::Material,
    ) -> Result<registry::Certificate, Error> {
        let path = self.certificates.clone();
        blocking(move || certificates::stage(&path, &host, material)).await
    }

    async fn remove_certificate(
        &self,
        certificate: Option<registry::Certificate>,
    ) -> Result<(), Error> {
        let Some(certificate) = certificate else {
            return Ok(());
        };
        let path = self.certificates.clone();
        blocking(move || certificates::remove(&path, &certificate)).await
    }

    async fn create(&self, input: inputs::Create) -> Result<Value, Error> {
        let image = if let Some(version) = &input.runtime_version {
            let report = self.runtimes.get().await.map_err(Error::Unavailable)?;
            let entries = match input.kind {
                "java" => &report.catalog.java,
                "node" => &report.catalog.node,
                "go" => &report.catalog.go,
                _ => &report.catalog.python,
            };
            entries
                .iter()
                .find(|entry| &entry.version == version)
                .ok_or_else(|| invalid("运行时版本不在正式可选目录内，请刷新版本目录"))?
                .image
                .clone()
        } else {
            HTML_IMAGE.into()
        };
        let _reservation = self
            .project_writes
            .try_acquire(vec![ALL_PROJECTS.into()])
            .ok_or_else(|| conflict("网站项目正在创建，请稍后再试"))?;
        let _proxy = self.proxy_writes.lock().await;
        let rows = self.read_registry().await?;
        if rows.iter().any(|row| row.name == input.name) {
            return Err(conflict(format!("项目已存在：{}", input.name)));
        }
        check_domain(&rows, "", input.access.domain.as_deref())?;
        self.check_port(input.port, &rows).await?;
        let mut row = registry::Record {
            id: crate::random_id::uuid_v4().map_err(io_failure)?,
            kind: input.kind.into(),
            name: input.name,
            port: i64::from(input.port),
            runtime_version: input.runtime_version,
            domain: input.access.domain,
            access_mode: input.access.mode.into(),
            image_ref: Some(image),
            deploy_command: Some(input.command),
            category: "development".into(),
            note: input.note,
            git_url: input.git_url,
            created_at: OffsetDateTime::now_utc()
                .format(format_description!(
                    "[year]-[month]-[day]T[hour]:[minute]:[second].[subsecond digits:3]Z"
                ))
                .expect("ISO timestamp"),
            ..Default::default()
        };
        if let (Some(domain), Some(material)) = (&row.domain, input.access.material) {
            row.certificate = Some(self.stage_certificate(domain.clone(), material).await?);
        }
        let provision = async {
            if row.domain.is_some() {
                caddy::current_config(&self.socket)
                    .await
                    .map_err(|cause| failed(format!("Caddy 管理通道不可用：{}", cause.detail())))?;
            }
            row.root_dir = self.ensure_directory(row.name.clone()).await?;
            self.check_image(row.image_ref.as_deref().expect("new site image"))
                .await?;
            self.create_container(&mut row).await
        }
        .await;
        if let Err(cause) = provision {
            let _ = self.remove_certificate(row.certificate).await;
            return Err(cause);
        }

        let mut proxy_before = None;
        let registered = async {
            if row.domain.is_some() {
                let mut projected = rows.clone();
                projected.push(row.clone());
                proxy_before = self.apply_proxy(&rows, projected, false).await?;
            }
            self.save(&row.id, Some(row.clone())).await
        }
        .await;
        if let Err(cause) = registered {
            let proxy_recovered = self.restore_proxy(proxy_before).await;
            let container_recovered = self.discard_created(&row).await;
            let _ = self.remove_certificate(row.certificate).await;
            let container = if container_recovered {
                "容器已回滚"
            } else {
                "容器回滚未确认"
            };
            let proxy = if proxy_recovered {
                ""
            } else {
                "；原 Caddy 配置恢复失败，配置可能不同步，请重新下发反向代理配置"
            };
            return Err(failed(format!(
                "网站创建失败：{cause}；{container}，站点目录保留{proxy}"
            )));
        }
        let project = self.view(&row).await?;
        let firewall = if row.access_mode == "direct" {
            Some(self.open_port(&row).await)
        } else {
            None
        };
        Ok(json!({"project":project,"firewallPort":firewall}))
    }

    async fn update(&self, id: &str, input: inputs::Update) -> Result<Value, Error> {
        let _reservation = self.reserve_project(id).await?;
        let row = self.record(id).await?;
        let info = self.inspect_registered(&row, false).await?;
        let mut updated = row.clone();
        if let Some(note) = input.note {
            updated.note = note;
        }
        if let Some(expiry) = input.expiry {
            updated.expiry_at = expiry;
        }
        if let Some(command) = input
            .command
            .filter(|command| *command != row.deploy_command)
        {
            if kind(&row) == "html" {
                return Err(invalid("HTML 项目使用固定 Nginx 启动命令"));
            }
            inputs::argv(kind(&row), command.as_deref())?;
            updated.deploy_command = command;
            self.replace(&row, &mut updated, info.as_ref(), None, true, None)
                .await?;
        } else {
            self.save(id, Some(updated.clone())).await?;
        }
        self.view(&updated).await
    }

    async fn set_access(&self, id: &str, access: inputs::Access) -> Result<Value, Error> {
        let _reservation = self
            .project_writes
            .try_acquire(vec![ALL_PROJECTS.into(), id.into()])
            .ok_or_else(|| conflict("项目正在执行其他操作"))?;
        self.check_deployment(id).await?;
        let _proxy = self.proxy_writes.lock().await;
        let rows = self.read_registry().await?;
        let row = find(&rows, id)?;
        check_domain(&rows, id, access.domain.as_deref())?;
        let info = self.inspect_registered(row, false).await?;
        let changing_mode = row.access_mode != access.mode;
        let mut staged = None;
        let mut updated = row.clone();
        updated.access_mode = access.mode.into();
        updated.domain = access.domain;
        updated.certificate = if let Some(host) = &updated.domain {
            if let Some(material) = access.material {
                staged = Some(self.stage_certificate(host.clone(), material).await?);
                staged.clone()
            } else {
                let certificate = row
                    .certificate
                    .clone()
                    .ok_or_else(|| invalid("域名访问需要上传公开 CA 证书链和私钥"))?;
                let directory = self.certificates.clone();
                let host = host.clone();
                let reference = certificate.r#ref.clone();
                blocking(move || {
                    certificates::validate(&host, &proxy::read_material(&directory, &reference)?)
                })
                .await?;
                Some(certificate)
            }
        } else {
            None
        };
        let mut firewall = None;
        if changing_mode || updated.domain != row.domain || staged.is_some() {
            self.replace(
                row,
                &mut updated,
                info.as_ref(),
                Some(&rows),
                changing_mode,
                staged,
            )
            .await?;
            if changed_certificate(row, &updated) {
                self.remove_certificate(row.certificate.clone()).await?;
            }
            if changing_mode && access.mode == "direct" {
                firewall = Some(self.open_port(&updated).await);
            }
        }
        Ok(json!({"project":self.view(&updated).await?,"firewallPort":firewall}))
    }

    async fn remove(&self, id: &str) -> Result<(), Error> {
        let _reservation = self
            .project_writes
            .try_acquire(vec![ALL_PROJECTS.into(), id.into()])
            .ok_or_else(|| conflict("项目正在执行其他操作"))?;
        self.check_deployment(id).await?;
        let _proxy = self.proxy_writes.lock().await;
        let rows = self.read_registry().await?;
        let row = find(&rows, id)?;
        let previous = row
            .previous_release
            .as_ref()
            .map(|release| release_record(row, release));
        if let Some(previous) = &previous {
            self.check_removal(previous).await?;
        }
        self.check_removal(row).await?;
        if let Some(container) = &row.container_id {
            self.stop_if_present(container).await?;
        }
        let remaining = rows.iter().filter(|row| row.id != id).cloned().collect();
        let caddy_failure = self.apply_proxy(&rows, remaining, true).await.err();
        self.remove_managed(row).await?;
        if let Some(previous) = &previous {
            self.remove_managed(previous).await?;
        }
        let directory_failure = self.remove_directory(row.root_dir.clone()).await.err();
        self.save(id, None).await?;
        self.remove_certificate(row.certificate.clone()).await?;
        if let Some(cause) = caddy_failure {
            return Err(failed(format!(
                "反向代理配置回收失败：{cause}；站点资源已删除，配置残留将在下次下发时回收"
            )));
        }
        if let Some(cause) = directory_failure {
            return Err(failed(format!("站点目录删除失败：{cause}")));
        }
        Ok(())
    }

    async fn apply_proxy(
        &self,
        before: &[registry::Record],
        after: Vec<registry::Record>,
        allow_unavailable: bool,
    ) -> Result<Option<Value>, Error> {
        let directory = self.certificates.clone();
        let listen = format!("unix/{}", self.socket.display());
        let listen_for_build = listen.clone();
        let config = blocking(move || proxy::build(&after, &directory, &listen_for_build)).await?;
        let current = match caddy::current_config(&self.socket).await {
            Ok(current) => current,
            Err(_) if allow_unavailable => return Ok(None),
            Err(cause) => return Err(failed(cause.detail())),
        };
        let expected: HashSet<_> = before.iter().filter_map(proxy::domain).collect();
        if proxy::is_foreign(&current, &expected, &listen) {
            return Err(conflict("宿主 Caddy 存在面板外的配置，拒绝覆盖"));
        }
        caddy::load(&self.socket, &config)
            .await
            .map_err(|cause| failed(format!("反向代理配置下发被拒绝：{}", cause.detail())))?;
        Ok(Some(current))
    }

    async fn restore_proxy(&self, previous: Option<Value>) -> bool {
        match previous {
            Some(config) => caddy::load(&self.socket, &config).await.is_ok(),
            None => true,
        }
    }

    async fn view(&self, row: &registry::Record) -> Result<Value, Error> {
        let config = caddy::current_config(&self.socket)
            .await
            .unwrap_or_default();
        let info = match &row.container_id {
            Some(id) if super::container_id(id) => self
                .engine()
                .inspect_container(id)
                .await
                .map_err(Error::Engine)?
                .unwrap_or_default(),
            Some(_) => return Err(Error::InvalidContainerId),
            None => Value::Null,
        };
        Ok(project(
            row,
            is_running(&info),
            super::container_pid(&info),
            super::route_applied(row, super::managed_routes(&config).unwrap_or_default()),
            &super::fingerprints(&config),
        ))
    }
}

fn find<'a>(rows: &'a [registry::Record], id: &str) -> Result<&'a registry::Record, Error> {
    rows.iter()
        .find(|row| row.id == id)
        .ok_or_else(|| Error::NotFound(id.into()))
}

fn check_domain(rows: &[registry::Record], id: &str, domain: Option<&str>) -> Result<(), Error> {
    if let Some(host) = domain
        && rows
            .iter()
            .any(|row| row.id != id && row.domain.as_deref() == Some(host))
    {
        return Err(conflict(format!("域名已被绑定：{host}")));
    }
    Ok(())
}

fn wwwroot(root: &str) -> Result<PathBuf, Error> {
    let trimmed = root.trim();
    if !trimmed.starts_with('/')
        || trimmed.contains("..")
        || trimmed.bytes().any(|b| b.is_ascii_control())
    {
        return Err(invalid(format!("无效的挂载根：{root}")));
    }
    let mut base = PathBuf::from("/");
    base.extend(
        trimmed
            .split('/')
            .filter(|part| !part.is_empty() && *part != "."),
    );
    Ok(base.join("wwwroot"))
}

fn io_failure(cause: io::Error) -> Error {
    failed(cause.to_string())
}
fn failed(detail: impl Into<String>) -> Error {
    Error::Failed(detail.into())
}
fn invalid(detail: impl Into<String>) -> Error {
    Error::Invalid(detail.into())
}
fn conflict(detail: impl Into<String>) -> Error {
    Error::Conflict(detail.into())
}
