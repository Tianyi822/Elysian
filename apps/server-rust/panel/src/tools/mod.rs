mod authority;
mod catalog;
pub(crate) mod container_apps;
mod database;
pub mod docker;
pub mod events;
mod files;
mod host_tools;
mod sampling;
mod security;
pub(crate) mod websites;

use crate::{
    files::AgentArguments,
    platform::{Platform, Scope},
    websites::Websites,
};
pub use authority::{Authority, Binding, Ticket, arguments_digest, digest};
pub(crate) use catalog::ContentTools;
pub use catalog::{Catalogs, Lease};
pub(crate) use database::DatabaseTools;
pub(crate) use database::{
    retired_name as retired_database_tool, retired_write as retired_database_write,
};
use docker::{DockerArguments, DockerRead, ReadTools};
use docker::{
    images::{self as docker_images, Images},
    lifecycle::{self as docker_lifecycle, Lifecycle},
};
use events::{Call, Change, Listeners, Outcome, Report};
use files::FileTool;
pub(crate) use files::is_file_tool;
pub(crate) use files::legacy_file_descriptor;
pub use files::{FileTools, file_catalog_digest, file_descriptors};
pub(crate) use host_tools::{HostTools, PanelReads, firewall_write};
use kardia::{Generation, Installation, Plugin, Result};
use sampling::Sampling;
use security::SecurityRead;
pub(crate) use security::SecurityTools;
use serde_json::{
    Value,
    value::{RawValue, to_raw_value},
};
use std::sync::{
    Arc,
    atomic::{AtomicU64, Ordering},
};
use tokio_util::sync::CancellationToken;

pub const NAME: &str = "platform_sample";
// This limited manifest has its own identity. It cannot restore a full Go run catalog.
const MANIFEST: &[u8] = include_bytes!("host-catalog.json");
pub const PLATFORM_SAMPLE_V2: &str = include_str!("platform-sample-v2.json");
pub fn catalog_digest() -> String {
    digest(MANIFEST)
}

pub fn sampling_v2_digest() -> String {
    digest(PLATFORM_SAMPLE_V2.trim_end().as_bytes())
}

#[derive(Default)]
pub(crate) struct CurrentTools {
    pub(crate) docker: bool,
    pub(crate) docker_lifecycle: bool,
    pub(crate) security: bool,
    pub(crate) databases: bool,
    pub(crate) websites: bool,
    pub(crate) apps: bool,
    pub(crate) files: bool,
    pub(crate) host_tools: HostTools,
}

impl CurrentTools {
    pub(crate) fn descriptors(&self) -> Vec<Box<RawValue>> {
        let mut descriptors = vec![
            RawValue::from_string(PLATFORM_SAMPLE_V2.trim_end().into())
                .expect("valid platform descriptor"),
        ];
        if self.docker {
            descriptors.extend(DockerRead::current_descriptors());
        }
        if self.docker_lifecycle {
            descriptors.extend(docker_lifecycle::current_descriptors());
            descriptors.extend(docker_images::current_descriptors());
        }
        if self.security {
            descriptors.extend(
                [
                    SecurityRead::Snapshot,
                    SecurityRead::Users,
                    SecurityRead::LoginRecords,
                ]
                .map(SecurityRead::descriptor),
            );
        }
        if self.databases {
            descriptors.extend(database::current_descriptors());
        }
        if self.websites {
            descriptors.extend(websites::Tool::current_descriptors());
        }
        if self.apps {
            descriptors.extend(container_apps::Tool::current_descriptors());
        }
        if self.files {
            descriptors.extend(file_descriptors());
        }
        descriptors.extend(self.host_tools.current_descriptors());
        descriptors
    }
}

pub(crate) fn builtin_descriptor(
    name: &str,
    expected: &str,
) -> Option<(String, Box<serde_json::value::RawValue>)> {
    if let Some(sampling) =
        Sampling::for_digest(expected).filter(|sampling| sampling.name() == name)
    {
        let raw = serde_json::value::RawValue::from_string(sampling.descriptor()?.into()).ok()?;
        return Some((expected.into(), raw));
    }
    if let Some((_, raw)) = DockerRead::for_digest(expected).filter(|(tool, _)| tool.name == name) {
        return Some((expected.into(), raw));
    }
    if let Some(tool) = docker_lifecycle::by_digest(expected).filter(|tool| tool.name == name) {
        return Some((expected.into(), tool.descriptor.to_owned()));
    }
    if let Some(tool) = docker_images::by_digest(expected).filter(|tool| tool.name == name) {
        return Some((expected.into(), tool.descriptor.to_owned()));
    }
    if let Some((_, raw)) =
        SecurityRead::for_digest(expected).filter(|(tool, _)| tool.name() == name)
    {
        return Some((expected.into(), raw));
    }
    if let Some(tool) = host_tools::by_digest(expected).filter(|tool| tool.name == name) {
        return Some((expected.into(), tool.descriptor.to_owned()));
    }
    if let Some(tool) = websites::Tool::for_digest(expected).filter(|tool| tool.name == name) {
        return Some((expected.into(), tool.descriptor.to_owned()));
    }
    if let Some(tool) = container_apps::Tool::for_digest(expected).filter(|tool| tool.name == name)
    {
        return Some((expected.into(), tool.descriptor.to_owned()));
    }
    if name == database::NAME {
        return database::descriptor(expected).map(|raw| (expected.into(), raw));
    }
    if name == database::PROVISION {
        return database::provision_descriptor(expected).map(|raw| (expected.into(), raw));
    }
    if let Some(tool) = database::retired_for_digest(expected).filter(|tool| tool.name == name) {
        return Some((expected.into(), tool.descriptor.to_owned()));
    }
    let file = files::descriptor(name)?;
    (digest(file.get().as_bytes()) == expected).then(|| (file_catalog_digest().into(), file))
}

#[cfg(test)]
#[test]
fn frozen_go_tool_inventory_resolves_every_agent_digest() {
    #[derive(serde::Deserialize)]
    struct Inventory {
        tools: Vec<Entry>,
    }

    #[derive(serde::Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Entry {
        name: String,
        version: String,
        agent_digest: String,
    }

    let inventory: Inventory =
        serde_json::from_str(include_str!("../../../compat/go-inventory.json")).unwrap();
    let mut mismatches = Vec::new();
    for entry in inventory.tools {
        let digests = if entry.name == NAME {
            vec![entry.agent_digest.clone(), sampling_v2_digest()]
        } else {
            vec![entry.agent_digest.clone()]
        };
        for expected in digests {
            let Some((_, raw)) = builtin_descriptor(&entry.name, &expected) else {
                mismatches.push(format!("{}: {expected}", entry.name));
                continue;
            };
            let raw: Value = serde_json::from_str(raw.get()).unwrap();
            let version = if expected != entry.agent_digest {
                "2"
            } else {
                &entry.version
            };
            assert_eq!(raw["name"], entry.name, "{expected}");
            assert_eq!(raw["metadata"]["version"], version, "{}", entry.name);
        }
    }
    assert!(mismatches.is_empty(), "{}", mismatches.join("\n"));
}

#[derive(Clone)]
pub struct Registry {
    authority: Authority,
    listeners: Arc<Listeners>,
    sequence: Arc<AtomicU64>,
}

impl Registry {
    pub fn new(authority: Authority, listeners: Listeners) -> Self {
        Self {
            authority,
            listeners: Arc::new(listeners),
            sequence: Arc::default(),
        }
    }
    async fn changed(&self, catalog: &str, name: &str, change: Change) -> Result<()> {
        let mut errors = Vec::new();
        for listener in self.listeners.iter() {
            if let Err(error) = listener.change(catalog, name, change).await {
                errors.push(error);
            }
        }
        if errors.is_empty() {
            Ok(())
        } else {
            Err(errors.join("\n"))
        }
    }
}

struct RegistryPlugin;
impl Plugin for RegistryPlugin {
    const NAME: &'static str = "tools";
    const REQUIRES: &'static [&'static str] = &[];
    type Dependencies = Registry;
    type Service = Registry;
    async fn activate(_: &mut Installation, registry: Registry) -> Result<Registry> {
        Ok(registry)
    }
}

struct PlatformPlugin;
impl Plugin for PlatformPlugin {
    const NAME: &'static str = "platform";
    const REQUIRES: &'static [&'static str] = &["tools"];
    type Dependencies = (Registry, Platform, String, Sampling);
    type Service = Handler;
    async fn activate(
        scope: &mut Installation,
        (registry, platform, catalog, sampling): Self::Dependencies,
    ) -> Result<Handler> {
        Handler::register(
            scope,
            registry,
            catalog,
            Backend::Platform(platform, sampling),
        )
        .await
    }
}

struct FilePlugin;
impl Plugin for FilePlugin {
    const NAME: &'static str = "files";
    const REQUIRES: &'static [&'static str] = &["tools"];
    type Dependencies = (Registry, FileTools, String);
    type Service = Vec<Handler>;

    async fn activate(
        scope: &mut Installation,
        (registry, service, catalog): Self::Dependencies,
    ) -> Result<Vec<Handler>> {
        let mut handlers = Vec::with_capacity(files::ALL.len());
        for tool in files::ALL {
            handlers.push(
                Handler::register(
                    scope,
                    registry.clone(),
                    catalog.clone(),
                    Backend::Files(service.clone(), tool),
                )
                .await?,
            );
        }
        Ok(handlers)
    }
}

struct DockerReadPlugin;
impl Plugin for DockerReadPlugin {
    const NAME: &'static str = "docker";
    const REQUIRES: &'static [&'static str] = &["tools"];
    type Dependencies = (Registry, ReadTools, String, DockerRead);
    type Service = Handler;

    async fn activate(
        scope: &mut Installation,
        (registry, service, catalog, tool): Self::Dependencies,
    ) -> Result<Handler> {
        Handler::register(scope, registry, catalog, Backend::Docker(service, tool)).await
    }
}

struct DockerLifecyclePlugin;
impl Plugin for DockerLifecyclePlugin {
    const NAME: &'static str = "docker";
    const REQUIRES: &'static [&'static str] = &["tools"];
    type Dependencies = (Registry, Lifecycle, String, &'static docker_lifecycle::Tool);
    type Service = Handler;

    async fn activate(
        scope: &mut Installation,
        (registry, service, catalog, tool): Self::Dependencies,
    ) -> Result<Handler> {
        Handler::register(
            scope,
            registry,
            catalog,
            Backend::DockerLifecycle(service, tool),
        )
        .await
    }
}

struct DockerImagesPlugin;
impl Plugin for DockerImagesPlugin {
    const NAME: &'static str = "docker-images";
    const REQUIRES: &'static [&'static str] = &["tools"];
    type Dependencies = (Registry, Images, String, &'static docker_images::Tool);
    type Service = Handler;
    async fn activate(
        scope: &mut Installation,
        (registry, service, catalog, tool): Self::Dependencies,
    ) -> Result<Handler> {
        Handler::register(
            scope,
            registry,
            catalog,
            Backend::DockerImages(service, tool),
        )
        .await
    }
}

struct SecurityPlugin;
impl Plugin for SecurityPlugin {
    const NAME: &'static str = "security";
    const REQUIRES: &'static [&'static str] = &["tools"];
    type Dependencies = (Registry, SecurityTools, String, SecurityRead);
    type Service = Handler;

    async fn activate(
        scope: &mut Installation,
        (registry, service, catalog, tool): Self::Dependencies,
    ) -> Result<Handler> {
        Handler::register(scope, registry, catalog, Backend::Security(service, tool)).await
    }
}

struct HostToolPlugin;
impl Plugin for HostToolPlugin {
    const NAME: &'static str = "host-reads";
    const REQUIRES: &'static [&'static str] = &["tools"];
    type Dependencies = (Registry, host_tools::Bound, String);
    type Service = Handler;

    async fn activate(
        scope: &mut Installation,
        (registry, service, catalog): Self::Dependencies,
    ) -> Result<Handler> {
        Handler::register(scope, registry, catalog, Backend::HostTool(service)).await
    }
}

struct DatabasePlugin;
impl Plugin for DatabasePlugin {
    const NAME: &'static str = "database";
    const REQUIRES: &'static [&'static str] = &["tools"];
    type Dependencies = (Registry, database::Tool, String);
    type Service = Handler;

    async fn activate(
        scope: &mut Installation,
        (registry, service, catalog): Self::Dependencies,
    ) -> Result<Handler> {
        Handler::register(scope, registry, catalog, Backend::Database(service)).await
    }
}

struct WebsitePlugin;
impl Plugin for WebsitePlugin {
    const NAME: &'static str = "websites";
    const REQUIRES: &'static [&'static str] = &["tools"];
    type Dependencies = (Registry, Arc<Websites>, String, websites::Tool);
    type Service = Handler;

    async fn activate(
        scope: &mut Installation,
        (registry, service, catalog, tool): Self::Dependencies,
    ) -> Result<Handler> {
        Handler::register(scope, registry, catalog, Backend::Website(service, tool)).await
    }
}

struct ContainerAppsPlugin;
impl Plugin for ContainerAppsPlugin {
    const NAME: &'static str = "containerapps";
    const REQUIRES: &'static [&'static str] = &["tools"];
    type Dependencies = (Registry, container_apps::Apps, String, container_apps::Tool);
    type Service = Handler;

    async fn activate(
        scope: &mut Installation,
        (registry, service, catalog, tool): Self::Dependencies,
    ) -> Result<Handler> {
        Handler::register(
            scope,
            registry,
            catalog,
            Backend::ContainerApps(service, tool),
        )
        .await
    }
}

#[derive(Clone)]
enum Backend {
    Platform(Platform, Sampling),
    Files(FileTools, FileTool),
    Docker(ReadTools, DockerRead),
    DockerLifecycle(Lifecycle, &'static docker_lifecycle::Tool),
    DockerImages(Images, &'static docker_images::Tool),
    Security(SecurityTools, SecurityRead),
    HostTool(host_tools::Bound),
    Database(database::Tool),
    Website(Arc<Websites>, websites::Tool),
    ContainerApps(container_apps::Apps, container_apps::Tool),
}

impl Backend {
    fn name(&self) -> &'static str {
        match self {
            Self::Platform(_, sampling) => sampling.name(),
            Self::Files(_, tool) => tool.name,
            Self::Docker(_, tool) => tool.name,
            Self::DockerLifecycle(_, tool) => tool.name,
            Self::DockerImages(_, tool) => tool.name,
            Self::Security(_, tool) => tool.name(),
            Self::HostTool(tool) => tool.name(),
            Self::Database(tool) => tool.name(),
            Self::Website(_, tool) => tool.name,
            Self::ContainerApps(_, tool) => tool.name,
        }
    }
}

enum Arguments {
    Sample(Scope),
    File(AgentArguments),
    Docker(DockerArguments),
    DockerLifecycle(docker_lifecycle::Arguments),
    DockerImages(docker_images::Arguments),
    Security,
    HostTool(host_tools::Arguments),
    Database(database::Arguments),
    Website(websites::Arguments),
    ContainerApps(container_apps::Arguments),
}

// Cloning a lookup result does not keep the catalog active. Generation checks wrap
// the handler itself, including calls made through a handle retained after release.
#[derive(Clone)]
pub struct Handler {
    registry: Registry,
    generation: Generation,
    catalog: String,
    backend: Backend,
}

impl Handler {
    async fn register(
        scope: &mut Installation,
        registry: Registry,
        catalog: String,
        backend: Backend,
    ) -> Result<Self> {
        let cleanup = registry.clone();
        let id = catalog.clone();
        let name = backend.name();
        scope.defer(move || async move { cleanup.changed(&id, name, Change::Removed).await });
        registry.changed(&catalog, name, Change::Registered).await?;
        Ok(Self {
            registry,
            generation: scope.generation(),
            catalog,
            backend,
        })
    }

    pub(super) fn name(&self) -> &'static str {
        self.backend.name()
    }

    pub async fn execute(
        &self,
        ticket: Ticket,
        args: Value,
        caller: CancellationToken,
    ) -> Result<Value> {
        self.dispatch(ticket, args, caller)
            .await?
            .into_result()
            .map_err(|error| error.to_string())
    }

    pub async fn dispatch(
        &self,
        ticket: Ticket,
        args: Value,
        caller: CancellationToken,
    ) -> Result<Report> {
        self.dispatch_raw(
            ticket,
            to_raw_value(&args).map_err(|error| error.to_string())?,
            caller,
        )
        .await
    }

    pub(crate) async fn dispatch_raw(
        &self,
        ticket: Ticket,
        raw: Box<RawValue>,
        caller: CancellationToken,
    ) -> Result<Report> {
        let canonical = elysian_go_compat::json::parse(raw.get().as_bytes())?.encode();
        let args: Value = serde_json::from_str(&canonical).map_err(|error| error.to_string())?;
        let args_digest = digest(canonical.as_bytes());
        let args_for_backend = match &self.backend {
            Backend::Platform(_, sampling) => Arguments::Sample(sampling.scope(&args)?),
            Backend::Files(_, tool) => Arguments::File(tool.args(&args)?),
            Backend::Docker(_, tool) => Arguments::Docker(tool.args(&args, &raw)?),
            Backend::DockerLifecycle(_, tool) => {
                Arguments::DockerLifecycle(tool.arguments(&args, &raw)?)
            }
            Backend::DockerImages(_, tool) => {
                Arguments::DockerImages(tool.arguments(args.clone(), &raw)?)
            }
            Backend::Security(_, _) => {
                if !args.as_object().is_some_and(serde_json::Map::is_empty) {
                    return Err("tool-arguments-rejected: SSH 读取工具不接受参数".into());
                }
                Arguments::Security
            }
            Backend::HostTool(tool) => Arguments::HostTool(tool.arguments(&args, &raw)?),
            Backend::Database(tool) => Arguments::Database(tool.arguments(&args, &raw)?),
            Backend::Website(_, tool) => Arguments::Website(tool.arguments(&raw, &canonical)?),
            Backend::ContainerApps(_, tool) => {
                Arguments::ContainerApps(tool.arguments(&raw, args.clone())?)
            }
        };
        let name = self.name();
        let call = Call {
            id: format!(
                "call-{}",
                self.registry.sequence.fetch_add(1, Ordering::Relaxed) + 1
            ),
            name,
            arguments: args,
        };
        let this = self.clone();
        self.generation
            .run(caller, move |cancel| async move {
                let terminal = Box::new(|| -> kardia::BoxFuture<'_, Outcome> {
                    Box::pin(async {
                        if cancel.is_cancelled() {
                            return Err("调用已取消".into());
                        }
                        let admission = ticket.clone();
                        let catalog = this.catalog;
                        let authority = this.registry.authority.clone();
                        tokio::task::spawn_blocking(move || {
                            authority.admit(&admission, &catalog, name, &args_digest)
                        })
                        .await
                        .map_err(|_| "工具授权检查异常退出")??;
                        match (this.backend, args_for_backend) {
                            (Backend::Platform(platform, sampling), Arguments::Sample(scope)) => {
                                platform
                                    .agent_sample(
                                        &ticket,
                                        cancel.clone(),
                                        scope,
                                        sampling.go_memory_fields(),
                                    )
                                    .await
                                    .map_err(Into::into)
                            }
                            (Backend::Files(service, tool), Arguments::File(args)) => service
                                .invoke(tool, ticket, args, cancel.clone())
                                .await
                                .map_err(Into::into),
                            (Backend::Docker(service, tool), Arguments::Docker(args)) => {
                                service.invoke(tool, args, ticket, cancel.clone()).await
                            }
                            (
                                Backend::DockerLifecycle(service, tool),
                                Arguments::DockerLifecycle(args),
                            ) => service.invoke(tool, args, ticket, cancel.clone()).await,
                            (
                                Backend::DockerImages(service, tool),
                                Arguments::DockerImages(args),
                            ) => service.invoke(tool, args, ticket, cancel.clone()).await,
                            (Backend::Security(service, tool), Arguments::Security) => {
                                service.invoke(tool, ticket, cancel.clone()).await
                            }
                            (Backend::HostTool(tool), Arguments::HostTool(args)) => {
                                tool.invoke(args, ticket, cancel.clone()).await
                            }
                            (Backend::Database(service), Arguments::Database(args)) => {
                                service.invoke(args, ticket, cancel.clone()).await
                            }
                            (Backend::Website(service, tool), Arguments::Website(args)) => {
                                tool.invoke(&service, args, ticket, cancel.clone()).await
                            }
                            (
                                Backend::ContainerApps(service, tool),
                                Arguments::ContainerApps(args),
                            ) => tool.invoke(service, args, ticket, cancel.clone()).await,
                            _ => unreachable!("arguments validated against backend"),
                        }
                    })
                });
                Ok(events::dispatch(&call, &this.registry.listeners, terminal).await)
            })
            .await
    }
}
