use super::{
    ContainerAppsPlugin, DatabasePlugin, DatabaseTools, DockerImagesPlugin, DockerLifecyclePlugin,
    DockerRead, DockerReadPlugin, FilePlugin, FileTools, Handler, HostToolPlugin, HostTools,
    PlatformPlugin, ReadTools, Registry, RegistryPlugin, SecurityPlugin, SecurityRead,
    SecurityTools, WebsitePlugin,
    container_apps::{Apps, Tool as AppTool},
    database,
    docker_images::{self, Images},
    docker_lifecycle::{self, Lifecycle},
    file_catalog_digest, host_tools,
    sampling::Sampling,
    websites::Tool as WebsiteTool,
};
use crate::{platform::Platform, websites::Websites};
use kardia::{Installation, Result};
use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
};
use tokio::{runtime::Handle, sync::watch};
use tokio_util::sync::CancellationToken;

#[derive(Clone)]
enum Phase {
    Registering,
    Ready(Arc<[Handler]>),
    Releasing,
    Finished(Result<()>),
}

#[derive(Clone)]
enum Plan {
    Sampling(Sampling),
    Files(FileTools),
    Docker(ReadTools, DockerRead),
    DockerLifecycle(Lifecycle, &'static docker_lifecycle::Tool),
    DockerImages(Images, &'static docker_images::Tool),
    Security(SecurityTools, SecurityRead),
    HostTool(host_tools::Bound),
    Database(database::Tool),
    Website(Arc<Websites>, WebsiteTool),
    ContainerApps(Apps, AppTool),
}

type Slot = Arc<watch::Sender<Phase>>;
struct Entry {
    slot: Slot,
    users: usize,
    installed: Option<Installation>,
}
#[derive(Default)]
struct Book {
    entries: HashMap<String, Entry>,
    closing: Option<watch::Receiver<Option<Result<()>>>>,
}
struct Inner {
    registry: Registry,
    platform: Platform,
    files: Option<FileTools>,
    docker: Option<ReadTools>,
    security: Option<SecurityTools>,
    database: Option<DatabaseTools>,
    content: ContentTools,
    book: Mutex<Book>,
    runtime: Handle,
}

#[derive(Default)]
pub(crate) struct ContentTools {
    pub(crate) websites: Option<Arc<Websites>>,
    pub(crate) apps: Option<Apps>,
    pub(crate) host_tools: HostTools,
    pub(crate) docker_lifecycle: Option<Lifecycle>,
    pub(crate) docker_images: Option<Images>,
}

#[derive(Clone)]
pub struct Catalogs(Arc<Inner>);
pub struct Lease {
    catalogs: Catalogs,
    id: String,
    slot: Slot,
    held: bool,
}

impl Catalogs {
    pub fn new(registry: Registry, platform: Platform) -> Self {
        Self::assemble(
            registry,
            platform,
            None,
            None,
            None,
            None,
            ContentTools::default(),
        )
    }

    pub fn new_with_files(registry: Registry, platform: Platform, files: FileTools) -> Self {
        Self::assemble(
            registry,
            platform,
            Some(files),
            None,
            None,
            None,
            ContentTools::default(),
        )
    }

    pub(crate) fn new_with_host_services(
        registry: Registry,
        platform: Platform,
        files: Option<FileTools>,
        docker: ReadTools,
        security: Option<SecurityTools>,
        database: Option<DatabaseTools>,
        content: ContentTools,
    ) -> Self {
        Self::assemble(
            registry,
            platform,
            files,
            Some(docker),
            security,
            database,
            content,
        )
    }

    fn assemble(
        registry: Registry,
        platform: Platform,
        files: Option<FileTools>,
        docker: Option<ReadTools>,
        security: Option<SecurityTools>,
        database: Option<DatabaseTools>,
        content: ContentTools,
    ) -> Self {
        Self(Arc::new(Inner {
            registry,
            platform,
            files,
            docker,
            security,
            database,
            content,
            book: Mutex::default(),
            runtime: Handle::current(),
        }))
    }

    pub async fn acquire(&self, id: &str, cancel: CancellationToken) -> Result<Lease> {
        let plan = if id == file_catalog_digest() {
            Plan::Files(self.0.files.clone().ok_or("业务文件能力未配置")?)
        } else if let Some((tool, _)) = DockerRead::for_digest(id) {
            Plan::Docker(self.0.docker.clone().ok_or("Docker 能力未配置")?, tool)
        } else if let Some(tool) = docker_lifecycle::by_digest(id) {
            Plan::DockerLifecycle(
                self.0
                    .content
                    .docker_lifecycle
                    .clone()
                    .ok_or("Docker 生命周期能力未配置")?,
                tool,
            )
        } else if let Some(tool) = docker_images::by_digest(id) {
            Plan::DockerImages(
                self.0
                    .content
                    .docker_images
                    .clone()
                    .ok_or("镜像任务能力未配置")?,
                tool,
            )
        } else if let Some((tool, _)) = SecurityRead::for_digest(id) {
            Plan::Security(self.0.security.clone().ok_or("安全管理能力未就绪")?, tool)
        } else if let Some(tool) = host_tools::by_digest(id) {
            Plan::HostTool(
                self.0
                    .content
                    .host_tools
                    .bind(tool)
                    .ok_or("宿主工具能力未就绪")?,
            )
        } else if database::descriptor(id).is_some() {
            Plan::Database(database::Tool::Instances(
                self.0.database.clone().ok_or("数据库能力未就绪")?,
            ))
        } else if database::provision_descriptor(id).is_some() {
            Plan::Database(database::Tool::Provision(
                self.0.database.clone().ok_or("数据库能力未就绪")?,
            ))
        } else if let Some(tool) = database::retired_for_digest(id) {
            Plan::Database(database::Tool::Retired(tool))
        } else if let Some(tool) = WebsiteTool::for_digest(id) {
            Plan::Website(
                self.0.content.websites.clone().ok_or("网站能力未就绪")?,
                tool,
            )
        } else if let Some(tool) = AppTool::for_digest(id) {
            Plan::ContainerApps(
                self.0.content.apps.clone().ok_or("容器应用能力未就绪")?,
                tool,
            )
        } else {
            Plan::Sampling(Sampling::for_digest(id).ok_or("无法还原该目录摘要")?)
        };
        loop {
            if cancel.is_cancelled() {
                return Err("目录装载已取消".into());
            }
            let (slot, reserved) = {
                let mut book = self.0.book.lock().unwrap();
                if book.closing.is_some() {
                    return Err("工具运行时已关闭".into());
                }
                let entry = book.entries.entry(id.to_owned()).or_insert_with(|| {
                    let slot = Arc::new(watch::channel(Phase::Registering).0);
                    self.0.runtime.spawn(self.clone().install(
                        id.to_owned(),
                        slot.clone(),
                        plan.clone(),
                    ));
                    Entry {
                        slot,
                        users: 0,
                        installed: None,
                    }
                });
                let reserved = !matches!(*entry.slot.borrow(), Phase::Releasing);
                if reserved {
                    entry.users += 1;
                }
                (entry.slot.clone(), reserved)
            };
            let lease = Lease {
                catalogs: self.clone(),
                id: id.to_owned(),
                slot: slot.clone(),
                held: reserved,
            };
            let mut phase = slot.subscribe();
            loop {
                let current = phase.borrow_and_update().clone();
                match current {
                    Phase::Ready(_) if reserved && !cancel.is_cancelled() => return Ok(lease),
                    Phase::Finished(Err(e)) => return Err(e),
                    Phase::Finished(Ok(())) if reserved => return Err("工具目录已释放".into()),
                    Phase::Finished(Ok(())) => break,
                    _ => {}
                }
                tokio::select! {
                    biased;
                    _ = cancel.cancelled() => return Err("目录装载已取消".into()),
                    result = phase.changed() => result.map_err(|_| "目录状态不可读")?,
                }
            }
        }
    }

    async fn install(self, id: String, slot: Slot, plan: Plan) {
        let mut scope = Installation::default();
        let result = async {
            let registry = scope
                .install::<RegistryPlugin>(self.0.registry.clone())
                .await?;
            match plan {
                Plan::Sampling(sampling) => scope
                    .install::<PlatformPlugin>((
                        registry,
                        self.0.platform.clone(),
                        id.clone(),
                        sampling,
                    ))
                    .await
                    .map(|handler| vec![handler]),
                Plan::Files(service) => {
                    scope
                        .install::<FilePlugin>((registry, service, id.clone()))
                        .await
                }
                Plan::Docker(service, tool) => scope
                    .install::<DockerReadPlugin>((registry, service, id.clone(), tool))
                    .await
                    .map(|handler| vec![handler]),
                Plan::DockerLifecycle(service, tool) => scope
                    .install::<DockerLifecyclePlugin>((registry, service, id.clone(), tool))
                    .await
                    .map(|handler| vec![handler]),
                Plan::DockerImages(service, tool) => scope
                    .install::<DockerImagesPlugin>((registry, service, id.clone(), tool))
                    .await
                    .map(|handler| vec![handler]),
                Plan::Security(service, tool) => scope
                    .install::<SecurityPlugin>((registry, service, id.clone(), tool))
                    .await
                    .map(|handler| vec![handler]),
                Plan::HostTool(service) => scope
                    .install::<HostToolPlugin>((registry, service, id.clone()))
                    .await
                    .map(|handler| vec![handler]),
                Plan::Database(service) => scope
                    .install::<DatabasePlugin>((registry, service, id.clone()))
                    .await
                    .map(|handler| vec![handler]),
                Plan::Website(service, tool) => scope
                    .install::<WebsitePlugin>((registry, service, id.clone(), tool))
                    .await
                    .map(|handler| vec![handler]),
                Plan::ContainerApps(service, tool) => scope
                    .install::<ContainerAppsPlugin>((registry, service, id.clone(), tool))
                    .await
                    .map(|handler| vec![handler]),
            }
        }
        .await;
        let handlers = match result {
            Ok(handlers) => handlers,
            Err(error) => {
                let error = match scope.close().await {
                    Ok(()) => error,
                    Err(cleanup) => format!("{error}\n{cleanup}"),
                };
                self.finish(&id, &slot, Err(error));
                return;
            }
        };
        let mut book = self.0.book.lock().unwrap();
        let closing = book.closing.is_some();
        let entry = book
            .entries
            .get_mut(&id)
            .expect("install owns slot until completion");
        entry.installed = Some(scope);
        if closing || entry.users == 0 {
            self.retire(&id, entry);
        } else {
            slot.send_replace(Phase::Ready(handlers.into()));
        }
    }

    // Caller holds the book lock. User code and asynchronous cleanup run outside it.
    fn retire(&self, id: &str, entry: &mut Entry) {
        let Some(scope) = entry.installed.take() else {
            return;
        };
        scope.generation().revoke();
        entry.slot.send_replace(Phase::Releasing);
        let (owner, id, slot) = (self.clone(), id.to_owned(), entry.slot.clone());
        self.0.runtime.spawn(async move {
            let result = scope.close().await;
            owner.finish(&id, &slot, result);
        });
    }

    fn finish(&self, id: &str, slot: &Slot, result: Result<()>) {
        let mut book = self.0.book.lock().unwrap();
        slot.send_replace(Phase::Finished(result));
        book.entries.remove(id);
    }

    pub async fn close(&self) -> Result<()> {
        let mut done = {
            let mut book = self.0.book.lock().unwrap();
            if let Some(done) = &book.closing {
                done.clone()
            } else {
                let (signal, done) = watch::channel(None);
                book.closing = Some(done.clone());
                let mut pending = Vec::new();
                for (id, entry) in &mut book.entries {
                    pending.push(entry.slot.subscribe());
                    self.retire(id, entry);
                }
                self.0.runtime.spawn(async move {
                    let mut errors = Vec::new();
                    for slot in pending {
                        if let Err(e) = finished(slot).await {
                            errors.push(e);
                        }
                    }
                    signal.send_replace(Some(if errors.is_empty() {
                        Ok(())
                    } else {
                        Err(errors.join("\n"))
                    }));
                });
                done
            }
        };
        let result = done
            .wait_for(Option::is_some)
            .await
            .map_err(|_| "运行时清理异常退出")?;
        result.clone().expect("completed")
    }
}

async fn finished(mut phase: watch::Receiver<Phase>) -> Result<()> {
    let state = phase
        .wait_for(|s| matches!(s, Phase::Finished(_)))
        .await
        .map_err(|_| "目录清理异常退出")?;
    match &*state {
        Phase::Finished(result) => result.clone(),
        _ => unreachable!(),
    }
}

impl Lease {
    pub fn lookup(&self, name: &str) -> Option<Handler> {
        match &*self.slot.borrow() {
            Phase::Ready(handlers) => handlers
                .iter()
                .find(|handler| name == handler.name())
                .cloned(),
            _ => None,
        }
    }

    fn relinquish(&mut self) -> bool {
        if !std::mem::take(&mut self.held) {
            return false;
        }
        let mut book = self.catalogs.0.book.lock().unwrap();
        let Some(entry) = book.entries.get_mut(&self.id) else {
            return false;
        };
        if !Arc::ptr_eq(&self.slot, &entry.slot) {
            return false;
        }
        entry.users -= 1;
        if entry.users != 0 {
            return false;
        }
        self.catalogs.retire(&self.id, entry);
        true
    }
    pub async fn release(mut self) -> Result<()> {
        if self.relinquish() {
            finished(self.slot.subscribe()).await
        } else {
            Ok(())
        }
    }
}

impl Drop for Lease {
    fn drop(&mut self) {
        self.relinquish();
    }
}
