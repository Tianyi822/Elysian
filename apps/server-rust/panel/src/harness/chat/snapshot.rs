use super::{
    EnvironmentResolver, EnvironmentRevision, Input, Problem, Profile, RECOVERY_POLICY, Session,
    SnapshotResolver,
};
use crate::harness::{
    chat_context::{catalog, output_limit},
    dispatch::{runnable_chat_digest, snapshot_digest},
    mcp_tool,
    resource_rules::{self, Rule},
    sessionstore::SessionStore,
    skill_loading::Summary,
    skill_script,
    state::{
        chat::{ResourceRef, RevisionRef, encode},
        local_tool::LocalTool,
    },
    workspace::tool::Tool as WorkspaceTool,
};
use crate::{execution_config, mcp, skills};
use serde::{Deserialize, Serialize};
use serde_json::value::{RawValue, to_raw_value};
use std::{
    collections::{BTreeMap, HashSet},
    sync::Arc,
};

mod tool_catalog;
pub(crate) use tool_catalog::ToolCatalogResolver;

#[derive(Default, Deserialize, Serialize)]
#[serde(default, rename_all = "camelCase")]
pub(crate) struct Environment {
    pub(super) session_id: String,
    pub(super) revision: i64,
    skills: Option<Vec<RevisionRef>>,
    servers: Option<Vec<RevisionRef>>,
    tools: Option<Vec<String>>,
    resources: Option<Vec<ResourceRef>>,
    execution_profiles: Option<Vec<RevisionRef>>,
    grants: Option<Vec<RevisionRef>>,
    trusted_read_only: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) resource_rules: Option<Vec<RevisionRef>>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Snapshot {
    recovery_policy: &'static str,
    #[serde(skip_serializing_if = "String::is_empty")]
    authorization_mode: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    automatic: Option<Automatic>,
    loading_budget: Budget,
    #[serde(skip_serializing_if = "Option::is_none")]
    eager_tools: Option<Vec<String>>,
    permission_mode: String,
    policy_version: &'static str,
    tool_loading: &'static str,
    environment: Environment,
    tools: Vec<Box<RawValue>>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    resource_rules: Vec<Rule>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    materials: Vec<mcp_tool::Tool>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    skill_summaries: Vec<Summary>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    execution_profiles: Vec<execution_config::Profile>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    grants: Vec<execution_config::Grant>,
    digest: String,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Budget {
    estimator: &'static str,
    skill_index_tokens: i64,
    tool_definition_tokens: i64,
    skill_body_tokens: i64,
}

#[derive(Serialize)]
struct Automatic {
    source: &'static str,
    skills: Vec<RevisionRef>,
    servers: Vec<RevisionRef>,
    unavailable: Vec<Unavailable>,
}

#[derive(Serialize)]
struct Unavailable {
    kind: &'static str,
    #[serde(skip_serializing_if = "String::is_empty")]
    id: String,
    #[serde(skip_serializing_if = "is_zero")]
    revision: i64,
    code: &'static str,
    reason: &'static str,
}

fn is_zero(value: &i64) -> bool {
    *value == 0
}

impl Unavailable {
    fn new(
        kind: &'static str,
        reference: Option<&RevisionRef>,
        code: &'static str,
        reason: &'static str,
    ) -> Self {
        Self {
            kind,
            id: reference.map_or_else(String::new, |reference| reference.id.clone()),
            revision: reference.map_or(0, |reference| reference.revision),
            code,
            reason,
        }
    }
}

pub(crate) struct SkillCatalog {
    pub packages: Arc<skills::Store>,
    pub store: Arc<dyn SessionStore>,
    pub script_execution: bool,
}

pub(crate) struct ExtensionCatalogs {
    pub skills: Option<SkillCatalog>,
    pub mcp: Option<McpCatalog>,
    pub store: Arc<dyn SessionStore>,
    pub bash_execution: bool,
    pub execution_config: Option<Arc<execution_config::Store>>,
}

impl ExtensionCatalogs {
    pub(crate) fn new(
        store: Arc<dyn SessionStore>,
        skills: Option<Arc<skills::Store>>,
        mcp: Option<Arc<mcp::Store>>,
        execution: bool,
        execution_config: Option<Arc<execution_config::Store>>,
    ) -> Self {
        Self {
            skills: skills.map(|packages| SkillCatalog {
                packages,
                store: store.clone(),
                script_execution: execution,
            }),
            mcp: mcp.map(|servers| McpCatalog {
                servers,
                store: store.clone(),
                stdio: execution,
            }),
            store,
            bash_execution: execution,
            execution_config,
        }
    }
}

pub(crate) struct McpCatalog {
    pub servers: Arc<mcp::Store>,
    pub store: Arc<dyn SessionStore>,
    pub stdio: bool,
}

pub(crate) fn current_resolver(
    installed: crate::tools::CurrentTools,
    extensions: Option<ExtensionCatalogs>,
) -> Result<(SnapshotResolver, EnvironmentResolver, ToolCatalogResolver), Problem> {
    let mut capabilities = installed
        .descriptors()
        .into_iter()
        .map(|descriptor| {
            capability(
                &descriptor,
                Some(crate::tools::digest(descriptor.get().as_bytes())),
            )
        })
        .collect::<Result<BTreeMap<_, _>, Problem>>()?;
    capabilities.extend(WorkspaceTool::ALL.map(|tool| (tool.name().to_owned(), tool.document())));
    let mut resident = [LocalTool::Input, LocalTool::Plan, LocalTool::History]
        .map(LocalTool::frozen_descriptor)
        .into_iter()
        .map(|descriptor| {
            let descriptor = RawValue::from_string(descriptor.into()).map_err(|_| unavailable())?;
            Ok(capability(&descriptor, None)?.1)
        })
        .collect::<Result<Vec<_>, Problem>>()?;
    let search =
        RawValue::from_string(catalog::frozen_descriptor().into()).map_err(|_| unavailable())?;
    resident.push(capability(&search, None)?.1);
    let capabilities = Arc::new(capabilities);
    let extensions = Arc::new(extensions);
    let environments: EnvironmentResolver = Arc::new({
        let capabilities = capabilities.clone();
        let extensions = extensions.clone();
        move |session_id, input| {
            let Some(mut environment) = input else {
                return Ok(default_environment(session_id, &capabilities, true));
            };
            check_environment(&environment)?;
            let extensions = extensions.as_ref().as_ref();
            let execution = execution_selection(&environment, extensions)?;
            resource_rules::resolve(
                extensions.map(|catalogs| catalogs.store.as_ref()),
                &mut environment.resource_rules,
            )
            .map_err(super::problem)?;
            let skills = resolve_skills(
                &mut environment.skills,
                None,
                extensions.and_then(|extensions| extensions.skills.as_ref()),
            )?;
            let (tools, materials) = resolve_mcp(
                &mut environment,
                None,
                extensions.and_then(|extensions| extensions.mcp.as_ref()),
                McpSelection::Environment,
                &execution.grants,
            )?;
            let mut names: HashSet<_> = tools.iter().map(|tool| tool.name.clone()).collect();
            for skill in &skills {
                names.insert(skill.capability().map_err(|_| unavailable())?.name);
                if skill.has_scripts
                    && extensions
                        .and_then(|extensions| extensions.skills.as_ref())
                        .is_some_and(|catalog| catalog.script_execution)
                {
                    names.insert(
                        skill_script::Tool::descriptor(skill)
                            .map_err(|_| unavailable())?
                            .name,
                    );
                }
            }
            for name in environment.tools.iter().flatten() {
                if skill_script::BASH_TOOLS.contains(&name.as_str())
                    && extensions.is_some_and(|catalogs| catalogs.bash_execution)
                    && skill_script::Tool::configured_descriptor(name, None, &execution)
                        .map_err(|_| unavailable())?
                        .is_some()
                {
                    names.insert(name.clone());
                }
                if !capabilities.contains_key(name) && !names.contains(name) {
                    return Err(Problem::new(
                        400,
                        "tool-not-found",
                        "所选工具不在固定能力目录中",
                    ));
                }
                names.insert(name.clone());
            }
            names.extend(materials.into_iter().map(|tool| tool.name));
            if environment
                .trusted_read_only
                .iter()
                .flatten()
                .any(|name| !names.contains(name))
            {
                return Err(Problem::new(
                    400,
                    "trusted-tool-not-found",
                    "可信只读声明必须引用环境中已固定的能力",
                ));
            }
            Ok(environment)
        }
    });
    let snapshot: SnapshotResolver = Arc::new({
        let capabilities = capabilities.clone();
        let extensions = extensions.clone();
        move |session, profile, input, saved| {
            resolve(
                session,
                profile,
                input,
                saved,
                &capabilities,
                &resident,
                extensions.as_ref().as_ref(),
            )
        }
    });
    let catalog: ToolCatalogResolver = Arc::new(move |store, id, domain, available| {
        tool_catalog::list(
            store,
            id,
            domain,
            available,
            &capabilities,
            extensions.as_ref().as_ref(),
        )
    });
    Ok((snapshot, environments, catalog))
}

fn default_environment(
    id: &str,
    available: &BTreeMap<String, Box<RawValue>>,
    include_writes: bool,
) -> Environment {
    Environment {
        session_id: id.into(),
        skills: Some(Vec::new()),
        servers: Some(Vec::new()),
        tools: Some(
            available
                .keys()
                .filter(|name| {
                    include_writes
                        || (crate::websites::AgentWrite::named(name).is_none()
                            && !crate::tools::container_apps::write_tool(name)
                            && !crate::tools::docker::lifecycle::write_tool(name)
                            && !crate::tools::docker::images::write_tool(name)
                            && !crate::tools::is_file_tool(name))
                })
                .cloned()
                .collect(),
        ),
        resources: Some(Vec::new()),
        execution_profiles: Some(Vec::new()),
        grants: Some(Vec::new()),
        trusted_read_only: Some(Vec::new()),
        ..Default::default()
    }
}

fn check_environment(environment: &Environment) -> Result<(), Problem> {
    if environment
        .tools
        .as_ref()
        .is_some_and(|tools| tools.len() > 128)
        || environment
            .trusted_read_only
            .as_ref()
            .is_some_and(|tools| tools.len() > 256)
    {
        return Err(Problem::new(
            400,
            "environment-limit",
            "会话环境超出工具选择上限",
        ));
    }
    for aliases in [&environment.tools, &environment.trusted_read_only] {
        let mut seen = HashSet::new();
        if aliases
            .iter()
            .flatten()
            .any(|name| name.is_empty() || !seen.insert(name))
        {
            return Err(Problem::new(
                400,
                "duplicate-environment-ref",
                "环境能力别名不能为空或重复",
            ));
        }
    }
    Ok(())
}

fn execution_selection(
    environment: &Environment,
    extensions: Option<&ExtensionCatalogs>,
) -> Result<execution_config::Selection, Problem> {
    let profiles = environment
        .execution_profiles
        .as_deref()
        .unwrap_or_default();
    let grants = environment.grants.as_deref().unwrap_or_default();
    if profiles.is_empty() && grants.is_empty() {
        return Ok(execution_config::Selection::default());
    }
    let store = extensions
        .and_then(|catalogs| catalogs.execution_config.as_deref())
        .ok_or_else(|| Problem::new(400, "execution-unavailable", "执行配置未就绪"))?;
    for references in [profiles, grants] {
        let mut ids = HashSet::new();
        if references
            .iter()
            .any(|reference| !ids.insert(&reference.id))
        {
            return Err(Problem::new(
                400,
                "duplicate-environment-ref",
                "执行配置或授权编号重复",
            ));
        }
    }
    let key = |reference: &RevisionRef| reference.revision;
    store
        .selection(
            profiles
                .iter()
                .map(|reference| (reference.id.as_str(), key(reference))),
            grants
                .iter()
                .map(|reference| (reference.id.as_str(), key(reference))),
        )
        .map_err(|error| Problem::new(error.status, error.code, error.message))
}

fn resolve(
    session: &Session,
    profile: &Profile,
    input: &Input,
    saved: Option<&EnvironmentRevision>,
    available: &BTreeMap<String, Box<RawValue>>,
    resident: &[Box<RawValue>],
    extensions: Option<&ExtensionCatalogs>,
) -> Result<Box<RawValue>, Problem> {
    let mut environment: Environment = if let Some(saved) = saved {
        serde_json::from_str(saved.document.get()).map_err(|_| unavailable())?
    } else {
        default_environment(
            &session.id,
            available,
            input.authorization_mode == "on-demand",
        )
    };
    if environment.session_id != session.id
        || environment.revision != saved.map_or(0, |saved| saved.revision)
    {
        return Err(unavailable());
    }
    if input.authorization_mode == "on-demand" {
        environment.execution_profiles = None;
        environment.grants = None;
    }
    check_environment(&environment)?;
    let execution = execution_selection(&environment, extensions)?;
    let resource_rules = resource_rules::resolve(
        extensions.map(|catalogs| catalogs.store.as_ref()),
        &mut environment.resource_rules,
    )
    .map_err(super::problem)?;
    let mut automatic = (input.extension_mode == "enabled").then(|| Automatic {
        source: "enabled",
        skills: Vec::new(),
        servers: Vec::new(),
        unavailable: Vec::new(),
    });
    let skill_summaries = resolve_skills(
        &mut environment.skills,
        automatic.as_mut(),
        extensions.and_then(|extensions| extensions.skills.as_ref()),
    )?;
    let (mcp_tools, materials) = resolve_mcp(
        &mut environment,
        automatic.as_mut(),
        extensions.and_then(|extensions| extensions.mcp.as_ref()),
        if input.authorization_mode.is_empty() {
            McpSelection::Fixed
        } else {
            McpSelection::OnDemand
        },
        &execution.grants,
    )?;
    refresh_selection(
        &mut environment,
        available,
        input.authorization_mode == "on-demand" || !execution.grants.is_empty(),
    );
    let selected = environment.tools.get_or_insert_with(Vec::new);
    let mut tools = Vec::with_capacity(selected.len() + resident.len());
    let mut extension_tools = BTreeMap::new();
    if extensions.is_some_and(|catalogs| catalogs.bash_execution) {
        for name in skill_script::BASH_TOOLS {
            let tool = if input.authorization_mode == "on-demand" {
                Some(skill_script::Tool::bash_descriptor(name).map_err(|_| unavailable())?)
            } else if selected.iter().any(|selected| selected == name) {
                skill_script::Tool::configured_descriptor(name, None, &execution)
                    .map_err(|_| unavailable())?
            } else {
                None
            };
            if let Some(tool) = tool {
                extension_tools
                    .insert(name.into(), to_raw_value(&tool).map_err(|_| unavailable())?);
            }
        }
    }
    for summary in &skill_summaries {
        let tool = summary.capability().map_err(|_| unavailable())?;
        let raw = to_raw_value(&tool).map_err(|_| unavailable())?;
        extension_tools.insert(tool.name, raw);
        if summary.has_scripts
            && extensions
                .and_then(|extensions| extensions.skills.as_ref())
                .is_some_and(|catalog| catalog.script_execution)
        {
            let script = if input.authorization_mode == "on-demand" {
                Some(skill_script::Tool::descriptor(summary).map_err(|_| unavailable())?)
            } else {
                skill_script::Tool::configured_descriptor("", Some(summary), &execution)
                    .map_err(|_| unavailable())?
            };
            if let Some(script) = script {
                let raw = to_raw_value(&script).map_err(|_| unavailable())?;
                extension_tools.insert(script.name, raw);
            }
        }
    }
    let mcp_names: HashSet<_> = mcp_tools.iter().map(|tool| tool.name.as_str()).collect();
    let merged: HashSet<_> = selected
        .iter()
        .map(String::as_str)
        .chain(mcp_names.iter().copied())
        .collect();
    if merged.len() > 128 {
        return Err(Problem::new(
            400,
            "environment-limit",
            "合并目录超过 128 个工具选择的上限",
        ));
    }
    for name in selected {
        if extension_tools.contains_key(name) || mcp_names.contains(name.as_str()) {
            continue;
        }
        let raw = available.get(name).ok_or_else(|| {
            Problem::new(
                409,
                "tool-unavailable",
                "该会话固定的工具尚未接入 Rust 运行时",
            )
        })?;
        tools.push(raw.clone());
    }
    tools.extend(extension_tools.into_values());
    for tool in &mcp_tools {
        tools.push(to_raw_value(tool).map_err(|_| unavailable())?);
    }
    tools.extend_from_slice(resident);
    let input_tokens = profile
        .context_tokens
        .saturating_sub(output_limit(profile, &input.reasoning_level, 0))
        .max(0);
    let mut snapshot = Snapshot {
        recovery_policy: RECOVERY_POLICY,
        authorization_mode: input.authorization_mode.clone(),
        automatic,
        loading_budget: Budget {
            estimator: "local-text/v1",
            skill_index_tokens: (input_tokens / 16).min(2048),
            tool_definition_tokens: (input_tokens / 8).min(8192),
            skill_body_tokens: (input_tokens / 4).min(16384),
        },
        eager_tools: None,
        permission_mode: if input.permission_mode.is_empty() {
            "ask".into()
        } else {
            input.permission_mode.clone()
        },
        policy_version: "permission-modes/v2",
        tool_loading: "on-demand/v2",
        environment,
        tools,
        resource_rules,
        materials,
        skill_summaries,
        execution_profiles: execution.profiles,
        grants: execution.grants,
        digest: String::new(),
    };
    let encoded = encode(&snapshot).map_err(|_| unavailable())?;
    if encoded.len() > (4 << 20)
        || snapshot.skill_summaries.len() + mcp_tools.len() > 256
        || snapshot.materials.len() > 128
    {
        return Err(Problem::new(400, "snapshot-limit", "固定能力目录超过限制"));
    }
    let candidate: catalog::Snapshot = serde_json::from_str(&encoded).map_err(|_| unavailable())?;
    if !candidate.search_ready() {
        return Err(Problem::new(
            400,
            "tool-definition-budget",
            "模型输入空间不足以容纳常驻工具定义，请切换容量更大的模型",
        ));
    }
    snapshot.eager_tools =
        candidate.eager_candidates(snapshot.loading_budget.tool_definition_tokens);
    let raw = to_raw_value(&snapshot).map_err(|_| unavailable())?;
    snapshot.digest = snapshot_digest(&raw).map_err(|_| unavailable())?;
    let raw = RawValue::from_string(encode(&snapshot).map_err(|_| unavailable())?)
        .map_err(|_| unavailable())?;
    if runnable_chat_digest(&raw, &session.id).is_none() {
        return Err(unavailable());
    }
    Ok(raw)
}

fn refresh_selection(
    environment: &mut Environment,
    available: &BTreeMap<String, Box<RawValue>>,
    include_files: bool,
) {
    let selected = environment.tools.get_or_insert_with(Vec::new);
    if !include_files {
        selected.retain(|name| !crate::tools::is_file_tool(name));
    }
    for name in ["database_instances", "database_provision", "web_fetch"] {
        if let Some((name, _)) = available.get_key_value(name)
            && !selected.contains(name)
        {
            selected.push(name.clone());
        }
    }
    let retired = |name: &str| {
        crate::tools::websites::retired_replacement(name)
            .or_else(|| crate::tools::container_apps::retired_replacement(name))
            .or_else(|| crate::tools::docker::lifecycle::retired_replacement(name))
            .or_else(|| crate::tools::docker::images::retired_replacement(name))
    };
    let mut assigned: HashSet<_> = selected
        .iter()
        .filter(|name| retired(name).is_none())
        .map(String::as_str)
        .collect();
    let mut projected = Vec::with_capacity(selected.len());
    for name in selected.iter() {
        if let Some(replacement) = retired(name) {
            if available.contains_key(replacement) && assigned.insert(replacement) {
                projected.push(replacement.to_owned());
            }
        } else if !crate::tools::retired_database_tool(name) {
            projected.push(name.clone());
        }
    }
    *selected = projected;
    if let Some(trusted) = &mut environment.trusted_read_only {
        trusted
            .retain(|name| retired(name).is_none() && !crate::tools::retired_database_tool(name));
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum McpSelection {
    Environment,
    Fixed,
    Catalog,
    OnDemand,
}

fn resolve_mcp(
    environment: &mut Environment,
    mut automatic: Option<&mut Automatic>,
    dependencies: Option<&McpCatalog>,
    selection: McpSelection,
    grants: &[execution_config::Grant],
) -> Result<(Vec<mcp_tool::Tool>, Vec<mcp_tool::Tool>), Problem> {
    let fixed = environment.servers.as_deref_mut().unwrap_or_default();
    let mut ids = HashSet::new();
    if fixed.iter().any(|reference| {
        reference.id.is_empty()
            || i32::try_from(reference.revision).map_or(true, |revision| revision < 1)
            || !ids.insert(reference.id.clone())
    }) {
        return Err(Problem::new(
            400,
            "duplicate-environment-ref",
            "MCP 服务编号必须唯一且固定具体修订",
        ));
    }
    if fixed.len() > 32 {
        return Err(Problem::new(
            400,
            "environment-limit",
            "会话 MCP 服务超过 32 项",
        ));
    }
    let resources = environment.resources.as_deref().unwrap_or_default();
    let mut resource_keys = HashSet::new();
    if resources.len() > 64
        || resources.iter().any(|resource| {
            !ids.contains(&resource.server_id)
                || resource.uri.is_empty()
                || !resource_keys.insert(resource)
        })
    {
        return Err(Problem::new(
            400,
            "resource-denied",
            "资料授权必须唯一且属于已固定的 MCP 服务",
        ));
    }
    let Some(McpCatalog {
        servers,
        store,
        stdio,
    }) = dependencies
    else {
        if !fixed.is_empty() {
            return Err(Problem::new(400, "mcp-unavailable", "MCP 尚未就绪"));
        }
        if let Some(automatic) = automatic {
            automatic.unavailable.push(Unavailable::new(
                "mcp",
                None,
                "mcp-unavailable",
                "MCP 配置或连接组件不可用",
            ));
        }
        return Ok((Vec::new(), Vec::new()));
    };
    let unavailable_transport = |server: &mcp::Server| -> Result<Option<(&str, &str)>, Problem> {
        let unsupported = Some(("execution-unavailable", "stdio 执行器不可用"));
        if server.transport == "streamable-http" {
            return Ok(None);
        }
        if !*stdio {
            return Ok(unsupported);
        }
        if selection == McpSelection::OnDemand {
            return Ok(None);
        }
        let Some(spec) = server.fixed_stdio() else {
            return Ok(
                if matches!(selection, McpSelection::Fixed | McpSelection::Catalog) {
                    unsupported
                } else {
                    None
                },
            );
        };
        if let Some((id, revision)) = spec.grant {
            let selected = grants
                .iter()
                .any(|grant| grant.enabled() && grant.key() == (id.as_str(), revision));
            if !selected
                || store
                    .grant_revoked(&id, revision)
                    .map_err(|_| unavailable())?
            {
                return Ok(Some((
                    "mcp-grant-denied",
                    "stdio 所需固定授权未选入会话或已撤销",
                )));
            }
        }
        Ok(None)
    };
    let problem = |error: mcp::Error| Problem::new(error.status, error.code, error.message);
    let revoked = |server: &mcp::Server| {
        store
            .mcp_revoked(&server.id, i64::from(server.revision))
            .map_err(|_| Problem::new(503, "storage-unavailable", "MCP 撤销状态不可用"))
    };
    let mut tools = Vec::new();
    let mut materials = Vec::new();
    let selected = environment.tools.as_deref().unwrap_or_default();
    let trusted = environment.trusted_read_only.as_deref().unwrap_or_default();
    let original_refs: HashSet<_> = fixed.iter().cloned().collect();
    for reference in fixed {
        let server = servers
            .active_revision(&reference.id, reference.revision as i32)
            .map_err(problem)?;
        if revoked(&server)? {
            return Err(Problem::new(
                400,
                "capability-revoked",
                "MCP 服务修订已撤销",
            ));
        }
        if let Some((code, reason)) = unavailable_transport(&server)? {
            return Err(Problem::new(409, code, reason));
        }
        let catalog = servers
            .catalog(&server.id, server.revision, &reference.digest)
            .map_err(problem)?;
        reference.digest = catalog.digest().into();
        let exact = original_refs.contains(reference);
        for resource in resources
            .iter()
            .filter(|resource| resource.server_id == server.id)
        {
            if !catalog.has_resource(&resource.uri) {
                return Err(Problem::new(
                    400,
                    "resource-not-found",
                    "授权资料不在 MCP 发现目录中",
                ));
            }
            let name = mcp::alias("resource", &server.id, &resource.uri);
            tools.push(mcp_tool::Tool::resource(
                reference,
                &resource.uri,
                exact && trusted.contains(&name),
            ));
        }
        for prompt in catalog.prompts() {
            let name = mcp::alias("prompt", &server.id, &prompt.name);
            materials.push(mcp_tool::Tool::prompt(
                reference,
                prompt,
                exact && trusted.contains(&name),
            ));
        }
        if automatic.is_none() {
            for entry in catalog.tools() {
                let name = mcp::alias("mcp", &server.id, &entry.name);
                if selection == McpSelection::Catalog || selected.contains(&name) {
                    tools.push(mcp_tool::Tool::new(
                        &server,
                        reference,
                        entry,
                        exact && trusted.contains(&name),
                    ));
                }
            }
        }
    }
    if let Some(automatic) = automatic.as_mut() {
        let mut list = servers.list().map_err(problem)?;
        list.sort_by(|a, b| a.id.cmp(&b.id));
        for server in list.into_iter().filter(|server| server.active) {
            let mut reference = RevisionRef {
                id: server.id.clone(),
                revision: i64::from(server.revision),
                digest: String::new(),
            };
            let unavailable = if server.revoked || revoked(&server)? {
                Some(("capability-revoked", "MCP 服务修订已撤销"))
            } else {
                match servers.catalog(&server.id, server.revision, "") {
                    Ok(catalog) => {
                        reference.digest = catalog.digest().into();
                        if let Some(unavailable) = unavailable_transport(&server)? {
                            Some(unavailable)
                        } else {
                            ids.insert(server.id.clone());
                            tools.extend(catalog.tools().iter().map(|entry| {
                                let name = mcp::alias("mcp", &server.id, &entry.name);
                                mcp_tool::Tool::new(
                                    &server,
                                    &reference,
                                    entry,
                                    original_refs.contains(&reference) && trusted.contains(&name),
                                )
                            }));
                            automatic.servers.push(reference);
                            continue;
                        }
                    }
                    Err(error) if error.code == "mcp-catalog-not-found" => Some((
                        "mcp-catalog-unavailable",
                        "该修订没有可用的已保存探测目录，请手动探测",
                    )),
                    Err(error) => return Err(problem(error)),
                }
            };
            if let Some((code, reason)) = unavailable {
                automatic
                    .unavailable
                    .push(Unavailable::new("mcp", Some(&reference), code, reason));
            }
        }
    }
    if ids.len() > 32 {
        return Err(Problem::new(
            400,
            "environment-limit",
            "合并目录超过 32 个 MCP 服务的上限",
        ));
    }
    Ok((tools, materials))
}

fn resolve_skills(
    selected: &mut Option<Vec<RevisionRef>>,
    automatic: Option<&mut Automatic>,
    catalog: Option<&SkillCatalog>,
) -> Result<Vec<Summary>, Problem> {
    let mut ids = HashSet::new();
    let refs = selected.as_deref_mut().unwrap_or_default();
    if refs.len() > 32 {
        return Err(Problem::new(
            400,
            "environment-limit",
            "会话技能条目超过限制",
        ));
    }
    if refs.iter().any(|reference| {
        reference.id.is_empty() || reference.revision < 1 || !ids.insert(reference.id.clone())
    }) {
        return Err(Problem::new(
            400,
            "duplicate-environment-ref",
            "环境技能编号必须唯一且固定具体修订",
        ));
    }
    let list = if let Some(automatic) = automatic {
        let mut result = Vec::new();
        if let Some((catalog, mut skills)) =
            catalog.and_then(|catalog| catalog.packages.list().ok().map(|list| (catalog, list)))
        {
            skills.sort_by(|a, b| a.id.cmp(&b.id));
            for skill in skills.into_iter().filter(|skill| skill.enabled) {
                let summary = Summary::from_skill(skill);
                if revoked(catalog, &summary.reference)? {
                    automatic.unavailable.push(Unavailable::new(
                        "skill",
                        Some(&summary.reference),
                        "capability-revoked",
                        "技能修订已撤销",
                    ));
                } else {
                    automatic.skills.push(summary.reference.clone());
                    result.push(summary);
                }
            }
        } else {
            automatic.unavailable.push(Unavailable::new(
                "skill",
                None,
                "skill-unavailable",
                "技能配置不可用",
            ));
        }
        if refs.iter().any(|reference| {
            !result
                .iter()
                .any(|summary| summary.reference.id == reference.id)
        }) {
            return Err(Problem::new(
                400,
                "skill-unavailable",
                "显式选择的技能在最新自动目录中不可用",
            ));
        }
        result
    } else {
        let mut result = Vec::with_capacity(refs.len());
        for reference in refs {
            let catalog =
                catalog.ok_or_else(|| Problem::new(400, "skill-unavailable", "技能存储未就绪"))?;
            let summary = Summary::from_skill(
                catalog
                    .packages
                    .enabled_revision(&reference.id, reference.revision)
                    .map_err(|error| Problem::new(error.status, error.code, error.message))?,
            );
            if !reference.digest.is_empty() && reference.digest != summary.reference.digest {
                return Err(Problem::new(400, "skill-revision", "技能修订或摘要无效"));
            }
            if revoked(catalog, &summary.reference)? {
                return Err(Problem::new(400, "capability-revoked", "技能修订已撤销"));
            }
            *reference = summary.reference.clone();
            result.push(summary);
        }
        result
    };
    Ok(list)
}

fn revoked(catalog: &SkillCatalog, reference: &RevisionRef) -> Result<bool, Problem> {
    catalog
        .store
        .skill_revoked(&reference.id, reference.revision)
        .map_err(|_| Problem::new(503, "storage-unavailable", "技能撤销状态不可用"))
}

fn capability(raw: &RawValue, digest: Option<String>) -> Result<(String, Box<RawValue>), Problem> {
    #[derive(Deserialize)]
    struct Descriptor {
        name: String,
        description: String,
        parameters: Box<RawValue>,
        metadata: Box<RawValue>,
        source: Option<String>,
    }
    #[derive(Serialize)]
    #[serde(rename_all = "camelCase")]
    struct Capability<'a> {
        name: &'a str,
        description: &'a str,
        #[serde(skip_serializing_if = "<[_]>::is_empty")]
        search_names: &'a [&'static str],
        parameters: &'a RawValue,
        source: &'a str,
        #[serde(rename = "ref")]
        reference: Ref,
        #[serde(skip_serializing_if = "Option::is_none")]
        catalog_digest: Option<String>,
        read_only: bool,
        metadata: &'a RawValue,
    }
    #[derive(Serialize)]
    struct Ref {
        id: &'static str,
        revision: i64,
    }
    let descriptor: Descriptor = serde_json::from_str(raw.get()).map_err(|_| unavailable())?;
    let metadata: serde_json::Value =
        serde_json::from_str(descriptor.metadata.get()).map_err(|_| unavailable())?;
    let capability = to_raw_value(&Capability {
        name: &descriptor.name,
        description: &descriptor.description,
        search_names: [
            crate::tools::container_apps::search_names(&descriptor.name),
            crate::tools::websites::search_names(&descriptor.name),
            crate::tools::docker::lifecycle::search_names(&descriptor.name),
            crate::tools::docker::images::search_names(&descriptor.name),
        ]
        .into_iter()
        .find(|names| !names.is_empty())
        .unwrap_or_default(),
        parameters: &descriptor.parameters,
        source: descriptor.source.as_deref().unwrap_or("builtin"),
        reference: Ref {
            id: "",
            revision: 0,
        },
        catalog_digest: digest,
        read_only: metadata["readOnly"].as_bool().ok_or_else(unavailable)?,
        metadata: &descriptor.metadata,
    })
    .map_err(|_| unavailable())?;
    Ok((descriptor.name, capability))
}

fn unavailable() -> Problem {
    Problem::new(503, "tools-unavailable", "聊天能力目录尚未就绪")
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};

    #[test]
    fn website_snapshot_replaces_retired_names_and_keeps_search_terms() {
        let session = Session {
            id: "site-session".into(),
            ..Default::default()
        };
        let profile = Profile {
            context_tokens: 64_000,
            output_tokens: 2048,
            ..Default::default()
        };
        let input = Input::default();
        let saved = EnvironmentRevision {
            revision: 9,
            document: to_raw_value(&json!({
                "sessionId": session.id, "revision": 9,
                "tools": ["website_deployment_logs", "website_source_analysis", "website_source_get"],
                "trustedReadOnly": ["website_source_analysis", "website_source_get"]
            })).unwrap()
        };
        let (resolver, _, _) = current_resolver(
            crate::tools::CurrentTools {
                websites: true,
                ..Default::default()
            },
            None,
        )
        .unwrap();
        let snapshot = resolver(&session, &profile, &input, Some(&saved)).unwrap();
        let value: Value = serde_json::from_str(snapshot.get()).unwrap();
        assert_eq!(
            value["environment"]["tools"],
            json!(["website_deployment_get", "website_source_get"])
        );
        assert_eq!(
            value["tools"][0]["searchNames"],
            json!(["部署日志", "部署阶段"])
        );
        assert_eq!(
            value["tools"][1]["searchNames"],
            json!(["来源分析", "构建建议"])
        );
        assert!(saved.document.get().contains("website_source_analysis"));
        assert_eq!(
            value["environment"]["trustedReadOnly"],
            json!(["website_source_get"])
        );

        let (resolver, _, _) = current_resolver(Default::default(), None).unwrap();
        let snapshot = resolver(&session, &profile, &input, None).unwrap();
        assert!(!snapshot.get().contains("website_"));
    }
}
