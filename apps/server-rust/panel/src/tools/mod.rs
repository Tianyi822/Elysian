mod authority;
mod catalog;
mod database;
pub mod docker;
pub mod events;
mod files;
mod sampling;
mod security;
pub(crate) mod websites;

use crate::{
    files::AgentArguments,
    platform::{Platform, Scope},
    websites::Websites,
};
pub use authority::{Authority, Binding, Ticket, arguments_digest, digest};
pub use catalog::{Catalogs, Lease};
pub(crate) use database::DatabaseTools;
use docker::{DockerArguments, DockerRead, ReadTools};
use events::{Call, Change, Listeners, Outcome, Report};
use files::FileTool;
pub use files::{FileTools, file_catalog_digest, file_descriptors};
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

pub(crate) fn current_chat_descriptors(
    docker: bool,
    security: bool,
    databases: bool,
    websites: bool,
) -> Vec<Box<serde_json::value::RawValue>> {
    let mut descriptors = vec![
        serde_json::value::RawValue::from_string(PLATFORM_SAMPLE_V2.trim_end().into())
            .expect("valid platform descriptor"),
    ];
    if docker {
        descriptors.extend(DockerRead::current_descriptors());
    }
    if security {
        descriptors.extend(
            [
                SecurityRead::Snapshot,
                SecurityRead::Users,
                SecurityRead::LoginRecords,
            ]
            .map(SecurityRead::descriptor),
        );
    }
    if databases {
        descriptors.extend(database::current_descriptors());
    }
    if websites {
        descriptors.extend(websites::Tool::current_descriptors());
    }
    descriptors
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
    if let Some((_, raw)) =
        SecurityRead::for_digest(expected).filter(|(tool, _)| tool.name() == name)
    {
        return Some((expected.into(), raw));
    }
    if let Some(tool) = websites::Tool::for_digest(expected).filter(|tool| tool.name == name) {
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

#[derive(Clone)]
enum Backend {
    Platform(Platform, Sampling),
    Files(FileTools, FileTool),
    Docker(ReadTools, DockerRead),
    Security(SecurityTools, SecurityRead),
    Database(database::Tool),
    Website(Arc<Websites>, websites::Tool),
}

impl Backend {
    fn name(&self) -> &'static str {
        match self {
            Self::Platform(_, sampling) => sampling.name(),
            Self::Files(_, tool) => tool.name,
            Self::Docker(_, tool) => tool.name,
            Self::Security(_, tool) => tool.name(),
            Self::Database(tool) => tool.name(),
            Self::Website(_, tool) => tool.name,
        }
    }
}

enum Arguments {
    Sample(Scope),
    File(AgentArguments),
    Docker(DockerArguments),
    Security,
    Database(database::Arguments),
    Website(websites::Arguments),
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
        let args = serde_json::from_str(&canonical).map_err(|error| error.to_string())?;
        let args_digest = digest(canonical.as_bytes());
        let args_for_backend = match &self.backend {
            Backend::Platform(_, sampling) => Arguments::Sample(sampling.scope(&args)?),
            Backend::Files(_, tool) => Arguments::File(tool.args(&args)?),
            Backend::Docker(_, tool) => Arguments::Docker(tool.args(&args, &raw)?),
            Backend::Security(_, _) => {
                if !args.as_object().is_some_and(serde_json::Map::is_empty) {
                    return Err("tool-arguments-rejected: SSH 读取工具不接受参数".into());
                }
                Arguments::Security
            }
            Backend::Database(tool) => Arguments::Database(tool.arguments(&args, &raw)?),
            Backend::Website(_, tool) => Arguments::Website(tool.arguments(&raw, &canonical)?),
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
                            (Backend::Security(service, tool), Arguments::Security) => {
                                service.invoke(tool, ticket, cancel.clone()).await
                            }
                            (Backend::Database(service), Arguments::Database(args)) => {
                                service.invoke(args, ticket, cancel.clone()).await
                            }
                            (Backend::Website(service, tool), Arguments::Website(args)) => {
                                tool.invoke(&service, args, ticket, cancel.clone()).await
                            }
                            _ => unreachable!("arguments validated against backend"),
                        }
                    })
                });
                Ok(events::dispatch(&call, &this.registry.listeners, terminal).await)
            })
            .await
    }
}
