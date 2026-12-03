use super::{Catalog, Error, Result, clean, http, storage};
use crate::atomic_file::{self, ReplaceError};
use elysian_execution::{
    engine::{DirectoryAccess, DirectoryGrant},
    network::Scope,
};
use nix::fcntl::OFlag;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{
    collections::{BTreeMap, HashSet},
    fs::{self, OpenOptions},
    io::{ErrorKind, Read},
    os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt},
    path::{Path, PathBuf},
    sync::Mutex,
};

const STORE_BYTES: usize = 32 << 20;

#[derive(Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Server {
    pub(crate) id: String,
    pub(crate) revision: i32,
    pub(crate) name: String,
    pub(crate) transport: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub(super) url: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    stdio: Option<Stdio>,
    pub(crate) active: bool,
    pub(crate) revoked: bool,
    #[serde(default)]
    has_credential: bool,
}

impl Server {
    pub(crate) fn fixed_stdio(&self) -> Option<LegacyStdio> {
        let stdio = self
            .stdio
            .as_ref()
            .filter(|config| config.requested_access.is_none())?;
        Some(LegacyStdio {
            image: stdio.image.clone(),
            command: stdio.command.clone(),
            grant: (!stdio.grant_id.is_empty())
                .then(|| (stdio.grant_id.clone(), i64::from(stdio.grant_revision))),
        })
    }
}

#[derive(Clone)]
pub(crate) struct LegacyStdio {
    pub(crate) image: String,
    pub(crate) command: Vec<String>,
    pub(crate) grant: Option<(String, i64)>,
}

pub(crate) struct Invocation<'a> {
    pub(crate) tool: &'a crate::harness::mcp_tool::Tool,
    pub(crate) dispatch: &'a str,
    pub(crate) operation: &'a str,
    pub(crate) arguments: Value,
    pub(crate) cancel: &'a tokio_util::sync::CancellationToken,
    pub(crate) legacy_engine: Option<&'a elysian_execution::engine::Engine>,
    pub(crate) legacy_plan: Option<crate::harness::mcp_tool::LegacyPlan>,
    pub(crate) container: Option<ContainerInvocation<'a>>,
}

pub(crate) struct ContainerInvocation<'a> {
    pub(crate) engine: &'a elysian_execution::engine::Engine,
    pub(crate) access: crate::harness::mcp_tool::ContainerAccess,
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct Stdio {
    image: String,
    command: Vec<String>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    grant_id: String,
    #[serde(default, skip_serializing_if = "zero")]
    grant_revision: i32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    requested_access: Option<scope::Access>,
    #[serde(default)]
    has_environment: bool,
}

pub(crate) struct ProbeCommand {
    pub(crate) image: String,
    pub(crate) command: Vec<String>,
    pub(crate) environment: BTreeMap<String, String>,
    pub(crate) directories: Vec<DirectoryGrant>,
    pub(crate) network: Scope,
}

fn execution_directory(path: &str, access: &str) -> Result<DirectoryGrant> {
    let access = match access {
        "ro" => DirectoryAccess::Ro,
        "rw" => DirectoryAccess::Rw,
        _ => return Err(storage()),
    };
    Ok(DirectoryGrant {
        path: path.into(),
        access,
    })
}

fn zero(revision: &i32) -> bool {
    *revision == 0
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct StdioInput {
    image: String,
    command: Vec<String>,
    #[serde(default)]
    grant_id: String,
    #[serde(default)]
    grant_revision: i32,
    requested_access: Option<scope::Access>,
    environment: Option<BTreeMap<String, String>>,
}

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct Input {
    name: String,
    transport: String,
    url: String,
    stdio: Option<StdioInput>,
    active: bool,
    revoked: bool,
    credential: Option<String>,
}

#[derive(Clone, Deserialize, Serialize)]
pub(super) struct StoredServer {
    #[serde(flatten)]
    pub(super) server: Server,
    #[serde(default)]
    pub(super) credential: String,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    environment: BTreeMap<String, String>,
}

impl StoredServer {
    fn from_input(id: String, revision: i32, input: Input, old: Option<&Self>) -> Result<Self> {
        let mut environment = BTreeMap::new();
        let stdio = input.stdio.map(|input| {
            environment = input
                .environment
                .unwrap_or_else(|| old.map(|old| old.environment.clone()).unwrap_or_default());
            Stdio {
                image: input.image,
                command: input.command,
                grant_id: input.grant_id,
                grant_revision: input.grant_revision,
                requested_access: input.requested_access,
                has_environment: !environment.is_empty(),
            }
        });
        let credential = input
            .credential
            .unwrap_or_else(|| old.map(|old| old.credential.clone()).unwrap_or_default());
        let row = Self {
            server: Server {
                id,
                revision,
                name: input.name.trim().into(),
                transport: input.transport,
                url: input.url.trim().into(),
                stdio,
                active: input.active,
                revoked: input.revoked,
                has_credential: !credential.is_empty(),
            },
            credential,
            environment,
        };
        row.validate()?;
        Ok(row)
    }

    fn validate(&self) -> Result<()> {
        let server = &self.server;
        let invalid = || {
            Error::new(
                400,
                "invalid-mcp-server",
                "MCP 服务名称、传输配置或凭据格式无效",
            )
        };
        if !clean(&server.name, 120)
            || self.credential.len() > 8192
            || self.credential.chars().any(char::is_control)
            || (server.active && server.revoked)
        {
            return Err(invalid());
        }
        match (&*server.transport, &server.stdio) {
            ("streamable-http", None) => {
                let url = reqwest::Url::parse(&server.url).map_err(|_| invalid())?;
                if !clean(&server.url, 2048)
                    || !matches!(url.scheme(), "http" | "https")
                    || url.host().is_none()
                    || !url.username().is_empty()
                    || url.password().is_some()
                    || server.url.split_once("://").is_none_or(|(_, rest)| {
                        rest.split('/')
                            .next()
                            .is_none_or(|authority| authority.is_empty() || authority.contains('@'))
                    })
                    || url.query().is_some()
                    || url.fragment().is_some()
                    || server.url.contains('\\')
                    || !self.environment.is_empty()
                {
                    return Err(invalid());
                }
            }
            ("stdio", Some(stdio)) => {
                if !server.url.is_empty()
                    || !self.credential.is_empty()
                    || !clean(&stdio.image, 512)
                    || stdio.command.is_empty()
                    || stdio.command.len() > 64
                    || stdio.command[0].is_empty()
                    || stdio
                        .command
                        .iter()
                        .any(|s| s.len() > 4096 || s.contains('\0'))
                    || self.environment.len() > 128
                    || self.environment.iter().any(|(name, value)| {
                        !env_name(name) || value.len() > 8192 || value.contains('\0')
                    })
                {
                    return Err(invalid());
                }
                if (stdio.grant_id.is_empty() && stdio.grant_revision != 0)
                    || (!stdio.grant_id.is_empty()
                        && (!identifier(&stdio.grant_id, "grant-") || stdio.grant_revision < 1))
                {
                    return Err(Error::new(
                        400,
                        "invalid-mcp-grant",
                        "MCP 容器授权必须同时固定有效编号和具体修订",
                    ));
                }
                if let Some(access) = &stdio.requested_access {
                    if !stdio.grant_id.is_empty() {
                        return Err(Error::new(
                            400,
                            "invalid-mcp-access",
                            "运行需求不能与旧授权引用同时设置",
                        ));
                    }
                    access.validate()?;
                }
            }
            _ => return Err(invalid()),
        }
        Ok(())
    }
}

fn identifier(value: &str, prefix: &str) -> bool {
    value.strip_prefix(prefix).is_some_and(|suffix| {
        suffix.len() == 32
            && suffix
                .bytes()
                .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
    })
}

fn env_name(name: &str) -> bool {
    let mut bytes = name.bytes();
    name.len() <= 128
        && bytes
            .next()
            .is_some_and(|b| b == b'_' || b.is_ascii_alphabetic())
        && bytes.all(|b| b == b'_' || b.is_ascii_alphanumeric())
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct StoredCatalog {
    server_id: String,
    revision: i32,
    catalog: Catalog,
}

#[derive(Clone, Deserialize, Serialize)]
struct Document {
    version: u8,
    servers: Vec<StoredServer>,
    catalogs: Vec<StoredCatalog>,
}

impl Document {
    fn latest(&self, id: &str) -> Result<&StoredServer> {
        self.servers
            .iter()
            .rev()
            .find(|row| row.server.id == id)
            .ok_or_else(|| Error::new(404, "mcp-not-found", "MCP 服务不存在"))
    }

    fn resolve(&self, id: &str, revision: i32, allow_inactive: bool) -> Result<&StoredServer> {
        let latest = &self.latest(id)?.server;
        if latest.revoked {
            return Err(Error::new(
                409,
                "mcp-revoked",
                "MCP 服务已撤销，历史修订也不能继续执行",
            ));
        }
        let row = self
            .servers
            .iter()
            .find(|row| row.server.id == id && row.server.revision == revision)
            .ok_or_else(|| Error::new(404, "mcp-revision-not-found", "MCP 配置修订不存在"))?;
        if !allow_inactive && (!latest.active || !row.server.active) {
            return Err(Error::new(
                409,
                "mcp-inactive",
                "MCP 服务已停用，不能开始新运行",
            ));
        }
        Ok(row)
    }

    fn validate(&mut self) -> Result<()> {
        if self.version != 1 {
            return Err(storage());
        }
        let mut revisions = BTreeMap::<_, (i32, bool)>::new();
        for row in &mut self.servers {
            let server = &mut row.server;
            server.has_credential = !row.credential.is_empty();
            if let Some(stdio) = &mut server.stdio {
                stdio.has_environment = !row.environment.is_empty();
            }
            let state = revisions.entry(server.id.clone()).or_default();
            if !identifier(&server.id, "mcp-")
                || state.0.checked_add(1) != Some(server.revision)
                || (state.1 && !server.revoked)
            {
                return Err(storage());
            }
            *state = (server.revision, server.revoked);
            row.validate().map_err(|_| storage())?;
        }
        let mut seen = HashSet::new();
        for row in &mut self.catalogs {
            let normalized = row.catalog.clone().normalized().map_err(|_| storage())?;
            if row.revision < 1
                || !revisions
                    .get(&row.server_id)
                    .is_some_and(|state| state.0 >= row.revision)
                || normalized.digest != row.catalog.digest
                || !seen.insert((
                    row.server_id.as_str(),
                    row.revision,
                    row.catalog.digest.clone(),
                ))
            {
                return Err(storage());
            }
            row.catalog = normalized;
        }
        Ok(())
    }
}

pub(crate) struct Store {
    path: PathBuf,
    doc: Mutex<Document>,
}

impl Store {
    pub(crate) fn probe_command(
        &self,
        id: &str,
        revision: i32,
        execution: Option<&crate::execution_config::Store>,
    ) -> Result<ProbeCommand> {
        let doc = self.doc.lock().map_err(|_| storage())?;
        let row = doc.resolve(id, revision, false)?;
        let server = &row.server;
        let stdio = server.stdio.as_ref().ok_or_else(|| {
            Error::new(
                400,
                "probe-runtime-unavailable",
                "容器探测或受管执行器不可用",
            )
        })?;
        let grant = (!stdio.grant_id.is_empty())
            .then(|| (stdio.grant_id.clone(), i64::from(stdio.grant_revision)));
        let (directories, network) = if let Some((id, revision)) = &grant {
            let execution = execution.ok_or(Error::new(
                503,
                "execution-unavailable",
                "旧 MCP 授权配置不可用",
            ))?;
            execution
                .probe_access(id, *revision)
                .map_err(|error| Error::new(error.status, error.code, error.message))?
        } else if let Some(access) = &stdio.requested_access {
            (access.execution_directories()?, access.execution_network()?)
        } else {
            (Vec::new(), Scope::default())
        };
        Ok(ProbeCommand {
            image: stdio.image.clone(),
            command: stdio.command.clone(),
            environment: row.environment.clone(),
            directories,
            network,
        })
    }

    pub(crate) fn open(path: &Path) -> Result<Self> {
        if !path.is_absolute() {
            return Err(Error::new(
                400,
                "invalid-mcp-path",
                "MCP 配置必须使用绝对路径",
            ));
        }
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(path.parent().ok_or_else(storage)?)
            .map_err(|_| storage())?;
        let mut doc = match OpenOptions::new()
            .read(true)
            .custom_flags((OFlag::O_NOFOLLOW | OFlag::O_NONBLOCK).bits())
            .open(path)
        {
            Ok(file) => {
                let info = file.metadata().map_err(|_| storage())?;
                if !info.is_file() || info.len() > STORE_BYTES as u64 {
                    return Err(storage());
                }
                if info.permissions().mode() & 0o777 != 0o600 {
                    file.set_permissions(fs::Permissions::from_mode(0o600))
                        .map_err(|_| storage())?;
                }
                let mut raw = Vec::new();
                file.take((STORE_BYTES + 1) as u64)
                    .read_to_end(&mut raw)
                    .map_err(|_| storage())?;
                if raw.len() > STORE_BYTES {
                    return Err(storage());
                }
                let canonical = elysian_go_compat::json::parse(&raw)
                    .map_err(|_| storage())?
                    .encode();
                serde_json::from_str(&canonical).map_err(|_| storage())?
            }
            Err(error) if error.kind() == ErrorKind::NotFound => Document {
                version: 1,
                servers: vec![],
                catalogs: vec![],
            },
            Err(_) => return Err(storage()),
        };
        doc.validate()?;
        Ok(Self {
            path: path.to_owned(),
            doc: Mutex::new(doc),
        })
    }

    pub(crate) fn list(&self) -> Result<Vec<Server>> {
        let doc = self.doc.lock().map_err(|_| storage())?;
        let latest: BTreeMap<_, _> = doc
            .servers
            .iter()
            .map(|row| (&row.server.id, &row.server))
            .collect();
        let mut servers: Vec<_> = latest.into_values().cloned().collect();
        servers.sort_by(|a, b| (&a.name, &a.id).cmp(&(&b.name, &b.id)));
        Ok(servers)
    }

    pub(crate) fn get(&self, id: &str, revision: i32) -> Result<Server> {
        Ok(self
            .doc
            .lock()
            .map_err(|_| storage())?
            .resolve(id, revision, true)?
            .server
            .clone())
    }

    pub(crate) fn active_revision(&self, id: &str, revision: i32) -> Result<Server> {
        let doc = self.doc.lock().map_err(|_| storage())?;
        Ok(doc.resolve(id, revision, false)?.server.clone())
    }

    pub(crate) fn create(&self, input: Input) -> Result<Server> {
        let mut uid = [0; 16];
        getrandom::fill(&mut uid)
            .map_err(|_| Error::new(503, "mcp-id-unavailable", "无法分配 MCP 服务编号"))?;
        let row = StoredServer::from_input(
            format!("mcp-{:032x}", u128::from_be_bytes(uid)),
            1,
            input,
            None,
        )?;
        let mut doc = self.doc.lock().map_err(|_| storage())?;
        self.append(&mut doc, row)
    }

    pub(crate) fn update(&self, id: &str, expected: i32, input: Input) -> Result<Server> {
        let mut doc = self.doc.lock().map_err(|_| storage())?;
        let old = doc.latest(id)?;
        if old.server.revision != expected {
            return Err(Error::new(
                409,
                "revision-conflict",
                "MCP 配置已修改，请重新读取后重试",
            ));
        }
        if old.server.revoked && !input.revoked {
            return Err(Error::new(
                409,
                "mcp-revoked",
                "已撤销的 MCP 服务不能恢复，请创建新的配置",
            ));
        }
        let revision = expected
            .checked_add(1)
            .ok_or_else(|| Error::new(409, "revision-limit", "MCP 配置修订数量达到上限"))?;
        let row = StoredServer::from_input(id.to_owned(), revision, input, Some(old))?;
        self.append(&mut doc, row)
    }

    fn append(&self, doc: &mut Document, row: StoredServer) -> Result<Server> {
        let public = row.server.clone();
        let mut next = doc.clone();
        next.servers.push(row);
        self.persist(doc, next)?;
        Ok(public)
    }

    pub(crate) fn catalog(&self, id: &str, revision: i32, digest: &str) -> Result<Catalog> {
        let doc = self.doc.lock().map_err(|_| storage())?;
        doc.resolve(id, revision, true)?;
        saved_catalog(&doc, id, revision, digest)
    }

    pub(crate) fn exact_tool(&self, tool: &crate::harness::mcp_tool::Tool) -> Result<()> {
        let doc = self.doc.lock().map_err(|_| storage())?;
        doc.resolve(&tool.reference.id, tool.revision(), true)?;
        let catalog = saved_catalog(
            &doc,
            &tool.reference.id,
            tool.revision(),
            &tool.reference.digest,
        )?;
        if !tool.matches_catalog(&catalog) {
            return Err(super::protocol());
        }
        Ok(())
    }

    pub(crate) async fn call<P, F, R>(
        &self,
        invocation: Invocation<'_>,
        authorize: impl FnOnce() -> F,
        recheck: impl Fn() -> R + Sync,
    ) -> std::result::Result<super::CallResult, super::CallError>
    where
        F: std::future::Future<Output = Result<P>>,
        R: std::future::Future<Output = Result<()>> + Send,
    {
        let Invocation {
            tool,
            dispatch,
            operation,
            arguments,
            cancel,
            legacy_engine,
            legacy_plan,
            container,
        } = invocation;
        let server = {
            let doc = self.doc.lock().map_err(|_| storage())?;
            doc.resolve(&tool.reference.id, tool.revision(), true)?
                .clone()
        };
        if let Some(stdio) = &server.server.stdio {
            use elysian_execution::engine::{Mode, Request};
            if let Some(ContainerInvocation { engine, access }) = container {
                if stdio.image != access.environment.profile.image
                    || stdio.command != access.environment.profile.command
                {
                    return Err(unsupported_transport().into());
                }
                let _permit = authorize().await?;
                let request = Request {
                    identity: operation.into(),
                    server_revision: Some((server.server.id, server.server.revision)),
                    profile: access.environment.limits(),
                    mode: Mode::Stdio,
                    command: access.environment.profile.command,
                    environment: server.environment,
                    directories: access.directories,
                    network: access.network,
                };
                recheck().await?;
                return super::stdio::call(
                    engine, request, tool, dispatch, arguments, cancel, recheck,
                )
                .await;
            }
            let engine = legacy_engine.ok_or_else(unsupported_transport)?;
            let fixed = server
                .server
                .fixed_stdio()
                .ok_or_else(unsupported_transport)?;
            let plan = match legacy_plan {
                Some(plan) if plan.matches(&fixed) => plan,
                None if fixed.grant.is_none() => {
                    crate::harness::mcp_tool::LegacyPlan::new(fixed, None)
                }
                _ => return Err(unsupported_transport().into()),
            };
            let (directories, network) = plan.scope().map_err(|_| unsupported_transport())?;
            let _permit = authorize().await?;
            let request = Request {
                identity: operation.into(),
                server_revision: Some((server.server.id.clone(), server.server.revision)),
                profile: plan.limits(),
                mode: Mode::Stdio,
                command: stdio.command.clone(),
                environment: server.environment,
                directories,
                network,
            };
            recheck().await?;
            return super::stdio::call(engine, request, tool, dispatch, arguments, cancel, recheck)
                .await;
        }
        if container.is_some() || legacy_plan.is_some() {
            return Err(unsupported_transport().into());
        }
        http::call(&server, tool, dispatch, arguments, cancel, authorize).await
    }

    pub(crate) fn check_probe(&self, id: &str, revision: i32) -> Result<()> {
        let doc = self.doc.lock().map_err(|_| storage())?;
        if doc.resolve(id, revision, false)?.server.transport == "stdio" {
            return Err(Error::new(
                409,
                "probe-authorization-required",
                "容器 MCP 探测须先申请并确认本次运行范围",
            ));
        }
        Ok(())
    }

    pub(crate) async fn probe(
        self: std::sync::Arc<Self>,
        id: String,
        revision: i32,
        cancel: &tokio_util::sync::CancellationToken,
        deadline: tokio::time::Instant,
    ) -> Result<Catalog> {
        let server = tokio::task::spawn_blocking({
            let (store, id) = (self.clone(), id.clone());
            move || -> Result<_> {
                Ok(store
                    .doc
                    .lock()
                    .map_err(|_| storage())?
                    .resolve(&id, revision, false)?
                    .clone())
            }
        })
        .await
        .map_err(|_| storage())??;
        if server.server.transport == "stdio" {
            return Err(Error::new(
                409,
                "probe-authorization-required",
                "容器 MCP 探测须先申请并确认本次运行范围",
            ));
        }
        http::probe(&server, cancel, deadline).await
    }

    pub(crate) fn save_catalog(
        &self,
        id: &str,
        revision: i32,
        catalog: Catalog,
    ) -> Result<Catalog> {
        let catalog = catalog.normalized()?;
        let mut doc = self.doc.lock().map_err(|_| storage())?;
        doc.resolve(id, revision, false)?;
        let mut next = doc.clone();
        let position = next.catalogs.iter().position(|row| {
            row.server_id == id && row.revision == revision && row.catalog.digest == catalog.digest
        });
        let row = if let Some(position) = position {
            if position == next.catalogs.len() - 1 {
                return Ok(next.catalogs[position].catalog.clone());
            }
            next.catalogs.remove(position)
        } else {
            StoredCatalog {
                server_id: id.to_owned(),
                revision,
                catalog,
            }
        };
        let catalog = row.catalog.clone();
        next.catalogs.push(row);
        self.persist(&mut doc, next)?;
        Ok(catalog)
    }

    fn persist(&self, doc: &mut Document, next: Document) -> Result<()> {
        let bytes = serde_json::to_vec(&next).map_err(|_| storage())?;
        if bytes.len() > STORE_BYTES {
            return Err(storage());
        }
        match fs::symlink_metadata(&self.path) {
            Ok(info) if info.is_file() => (),
            Err(error) if error.kind() == ErrorKind::NotFound => (),
            _ => return Err(storage()),
        }
        match atomic_file::replace(&self.path, &bytes) {
            Ok(()) => {
                *doc = next;
                Ok(())
            }
            Err(ReplaceError::BeforeRename(_)) => Err(storage()),
            Err(ReplaceError::DirectorySync(_)) => {
                *doc = next;
                Err(Error::new(
                    503,
                    "mcp-write-unconfirmed",
                    "MCP 配置已写入但持久化结果未确认，请重新读取检查",
                ))
            }
        }
    }
}

fn saved_catalog(doc: &Document, id: &str, revision: i32, digest: &str) -> Result<Catalog> {
    doc.catalogs
        .iter()
        .rev()
        .find(|row| {
            row.server_id == id
                && row.revision == revision
                && (digest.is_empty() || row.catalog.digest == digest)
        })
        .map(|row| row.catalog.clone())
        .ok_or_else(|| Error::new(404, "mcp-catalog-not-found", "MCP 服务尚无匹配的已验证目录"))
}

pub(super) fn unsupported_transport() -> Error {
    Error::new(409, "execution-unavailable", "stdio 执行器不可用")
}

pub(crate) fn update_input(mut value: Value) -> Option<(i32, Input)> {
    let expected = value
        .as_object_mut()?
        .remove("expectedRevision")
        .unwrap_or(Value::Null);
    let expected = if expected.is_null() {
        0
    } else {
        i32::try_from(expected.as_i64()?).ok()?
    };
    Some((expected, serde_json::from_value(value).ok()?))
}

mod scope;

#[cfg(test)]
mod tests;
