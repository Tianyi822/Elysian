use super::model::Problem;
mod legacy;
mod runtime;

pub(crate) use legacy::LegacyPlan;
pub(crate) use runtime::{ContainerAccess, normalize_network};

use super::{
    schema,
    state::{
        chat::{PromptRef, ResourceRef, RevisionRef, encode},
        tool_execution::{Access, Claim, Operation},
    },
};
use crate::mcp;
use elysian_execution::engine::runtime::RuntimeProfile;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json, value::RawValue};

pub(crate) fn selected_materials(
    snapshot: &RawValue,
    resources: &[ResourceRef],
    prompts: &[PromptRef],
) -> Result<Vec<(String, Box<RawValue>)>, Problem> {
    if resources.is_empty() && prompts.is_empty() {
        return Ok(Vec::new());
    }
    #[derive(Deserialize)]
    struct Snapshot {
        tools: Option<Vec<Box<RawValue>>>,
        materials: Option<Vec<Box<RawValue>>>,
    }
    let snapshot: Snapshot = serde_json::from_str(snapshot.get())
        .map_err(|_| Problem::new(400, "invalid-materials", "固定的 MCP 资料目录无效"))?;
    let mut result = Vec::with_capacity(resources.len() + prompts.len());
    let allowed_resources: Vec<_> = snapshot
        .tools
        .into_iter()
        .flatten()
        .filter_map(|raw| Tool::frozen(&raw).filter(|tool| tool.kind == Kind::Resource))
        .collect();
    let allowed_prompts: Vec<_> = snapshot
        .materials
        .into_iter()
        .flatten()
        .filter_map(|raw| Tool::frozen(&raw).filter(|tool| tool.kind == Kind::Prompt))
        .collect();
    for resource in resources {
        let tool = allowed_resources
            .iter()
            .find(|tool| {
                tool.reference.id == resource.server_id && tool.original_name == resource.uri
            })
            .ok_or_else(|| Problem::new(400, "resource-denied", "显式资料不在会话授权范围中"))?;
        result.push((
            tool.name.clone(),
            RawValue::from_string("{}".into()).expect("empty JSON object"),
        ));
    }
    for prompt in prompts {
        let tool = allowed_prompts
            .iter()
            .find(|tool| tool.reference.id == prompt.server_id && tool.original_name == prompt.name)
            .ok_or_else(|| Problem::new(400, "prompt-not-found", "提示模板不在固定发现目录中"))?;
        let invalid = || Problem::new(400, "invalid-prompt", "提示模板参数无效");
        let arguments = prompt.arguments.as_deref().ok_or_else(invalid)?;
        tool.check_arguments(arguments).map_err(|()| invalid())?;
        result.push((tool.name.clone(), arguments.to_owned()));
    }
    Ok(result)
}

#[derive(Copy, Clone, Deserialize, Eq, PartialEq, Serialize)]
pub(crate) enum Kind {
    #[serde(rename = "mcp-tool")]
    Tool,
    #[serde(rename = "mcp-resource")]
    Resource,
    #[serde(rename = "mcp-prompt")]
    Prompt,
}

impl Kind {
    pub(crate) fn source(self) -> &'static str {
        match self {
            Self::Tool => "mcp-tool",
            Self::Resource => "mcp-resource",
            Self::Prompt => "mcp-prompt",
        }
    }

    fn prefix(self) -> &'static str {
        match self {
            Self::Tool => "mcp",
            Self::Resource => "resource",
            Self::Prompt => "prompt",
        }
    }
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Tool {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub search_names: Vec<String>,
    pub name: String,
    pub description: String,
    pub parameters: Box<RawValue>,
    #[serde(rename = "source")]
    pub kind: Kind,
    #[serde(rename = "ref")]
    pub reference: RevisionRef,
    pub original_name: String,
    pub catalog_digest: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub output_schema: Option<Box<RawValue>>,
    pub read_only: bool,
}

impl Tool {
    pub(crate) fn freeze_access(
        &self,
        operation: &mut Operation,
        prepared: &super::state::tool_execution::McpAccess,
        session_allowed: bool,
        timeout_seconds: u32,
    ) -> std::io::Result<()> {
        let empty = || RawValue::from_string("[]".into()).ok();
        let server = &prepared.server_name;
        let mut access = Access {
            revision: 1,
            digest: String::new(),
            scope_key: String::new(),
            kind: "mcp".into(),
            directories: empty(),
            network: empty(),
            private_cidrs: empty(),
            resources: empty(),
            runtime: None,
            session_allowed,
            reason: format!(
                "使用 MCP 服务「{server}」修订 {} 的「{}」，仅匹配当前工具的完整参数。",
                self.revision(),
                self.original_name
            ),
        };
        let profile = prepared
            .container
            .as_ref()
            .map(|container| container.freeze(operation, &mut access, timeout_seconds))
            .transpose()?;
        access.scope_key = self.access_scope_key(&operation.arguments_json, &access, profile)?;
        access.digest = super::dispatch::mcp_access_digest(operation, &access)
            .map_err(std::io::Error::other)?;
        operation.access = Some(access);
        Ok(())
    }

    pub(crate) fn access_scope_key(
        &self,
        arguments: &str,
        access: &Access,
        profile: Option<RuntimeProfile>,
    ) -> std::io::Result<String> {
        #[derive(Serialize)]
        #[serde(rename_all = "PascalCase")]
        struct Scope<'a> {
            profile: Option<RuntimeProfile>,
            tool: &'a str,
            #[serde(rename = "Ref")]
            reference: &'a RevisionRef,
            catalog: &'a str,
            arguments: String,
            access: Access,
            file_root: Option<()>,
        }
        let mut projected = Access {
            revision: 0,
            digest: String::new(),
            scope_key: String::new(),
            reason: String::new(),
            ..access.clone()
        };
        if let Some(runtime) = &access.runtime {
            let mut runtime: runtime::AccessRuntime = serde_json::from_str(runtime.get())?;
            runtime.requires_download = false;
            projected.runtime = Some(RawValue::from_string(encode(&runtime)?)?);
            let mut dirs = runtime::directories(access)?;
            dirs.sort_by(|left, right| left.path.cmp(&right.path));
            projected.directories = Some(RawValue::from_string(encode(&dirs)?)?);
        }
        normalize_network(&mut projected)?;
        let document = Scope {
            profile: profile.map(|mut profile| {
                profile.id.clear();
                profile.name.clear();
                profile.created_at.clear();
                profile.revision = 0;
                profile.enabled = false;
                profile.timeout_seconds = 0;
                profile
            }),
            tool: &self.name,
            reference: &self.reference,
            catalog: &self.catalog_digest,
            arguments: crate::tools::digest(arguments.as_bytes()),
            access: projected,
            file_root: None,
        };
        Ok(crate::tools::digest(encode(&document)?.as_bytes()))
    }

    pub(crate) fn new(
        server: &mcp::Server,
        reference: &RevisionRef,
        entry: &mcp::Tool,
        read_only: bool,
    ) -> Self {
        Self {
            name: mcp::alias("mcp", &server.id, &entry.name),
            description: entry.description.clone(),
            search_names: vec![server.name.clone(), entry.name.clone()],
            parameters: entry.input_schema.clone(),
            output_schema: entry.output_schema.clone(),
            kind: Kind::Tool,
            reference: reference.clone(),
            original_name: entry.name.clone(),
            catalog_digest: reference.digest.clone(),
            read_only,
        }
    }

    pub(crate) fn resource(reference: &RevisionRef, uri: &str, trusted: bool) -> Self {
        Self::material(
            Kind::Resource,
            reference,
            uri,
            format!("读取 MCP 资料：{uri}"),
            RawValue::from_string(
                r#"{"additionalProperties":false,"properties":{},"type":"object"}"#.into(),
            )
            .unwrap(),
            trusted,
        )
    }

    pub(crate) fn prompt(reference: &RevisionRef, entry: &mcp::Prompt, trusted: bool) -> Self {
        Self::material(
            Kind::Prompt,
            reference,
            &entry.name,
            entry.description.clone(),
            entry.parameters(),
            trusted,
        )
    }

    fn material(
        kind: Kind,
        reference: &RevisionRef,
        name: &str,
        description: String,
        parameters: Box<RawValue>,
        trusted: bool,
    ) -> Self {
        Self {
            name: mcp::alias(kind.prefix(), &reference.id, name),
            description,
            search_names: vec![],
            parameters,
            output_schema: None,
            kind,
            reference: reference.clone(),
            original_name: name.into(),
            catalog_digest: reference.digest.clone(),
            read_only: trusted,
        }
    }

    pub(crate) fn owns_name(name: &str) -> bool {
        [Kind::Tool, Kind::Resource, Kind::Prompt]
            .iter()
            .any(|kind| {
                name.strip_prefix(kind.prefix())
                    .is_some_and(|suffix| suffix.starts_with('_'))
            })
    }

    pub(crate) fn frozen(document: &RawValue) -> Option<Self> {
        let tool: Self = serde_json::from_str(document.get()).ok()?;
        (!tool.reference.id.is_empty()
            && (1..=i64::from(i32::MAX)).contains(&tool.reference.revision)
            && tool.reference.digest == tool.catalog_digest
            && tool.catalog_digest.len() == 64
            && tool
                .catalog_digest
                .bytes()
                .all(|byte| byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase())
            && !tool.original_name.is_empty()
            && tool.name == mcp::alias(tool.kind.prefix(), &tool.reference.id, &tool.original_name)
            && (tool.kind == Kind::Tool || tool.output_schema.is_none())
            && schema::supported(&tool.parameters)
            && tool.output_schema.as_deref().is_none_or(schema::supported))
        .then_some(tool)
    }

    pub(crate) fn matches_catalog(&self, catalog: &mcp::Catalog) -> bool {
        match self.kind {
            Kind::Tool => catalog.tools().iter().any(|entry| {
                self.matches_descriptor(
                    &entry.name,
                    &entry.description,
                    &entry.input_schema,
                    entry.output_schema.as_deref(),
                )
            }),
            Kind::Resource => {
                catalog.has_resource(&self.original_name) && {
                    let expected =
                        Self::resource(&self.reference, &self.original_name, self.read_only);
                    self.matches_descriptor(
                        &expected.original_name,
                        &expected.description,
                        &expected.parameters,
                        None,
                    )
                }
            }
            Kind::Prompt => catalog.prompts().iter().any(|entry| {
                self.matches_descriptor(&entry.name, &entry.description, &entry.parameters(), None)
            }),
        }
    }

    fn matches_descriptor(
        &self,
        name: &str,
        description: &str,
        parameters: &RawValue,
        output: Option<&RawValue>,
    ) -> bool {
        let canonical = |raw: &RawValue| {
            elysian_go_compat::json::parse(raw.get().as_bytes())
                .ok()
                .map(|value| value.encode())
        };
        self.original_name == name
            && self.description == description
            && canonical(&self.parameters) == canonical(parameters)
            && self.output_schema.as_deref().and_then(canonical) == output.and_then(canonical)
    }

    pub(crate) fn request(&self, arguments: Value) -> (&'static str, Value) {
        match self.kind {
            Kind::Tool => (
                "tools/call",
                json!({"name":self.original_name,"arguments":arguments}),
            ),
            Kind::Resource => ("resources/read", json!({"uri":self.original_name})),
            Kind::Prompt => (
                "prompts/get",
                json!({"name":self.original_name,"arguments":arguments}),
            ),
        }
    }

    pub(crate) fn check_arguments(&self, raw: &RawValue) -> Result<(), ()> {
        schema::check(&self.parameters, raw).map_err(|_| ())?;
        if self.kind == Kind::Prompt {
            let arguments: std::collections::BTreeMap<String, String> =
                serde_json::from_str(raw.get()).map_err(|_| ())?;
            if arguments.len() > 128
                || arguments.iter().any(|(name, value)| {
                    name.is_empty()
                        || name.len() > 256
                        || name.chars().any(char::is_control)
                        || value.len() > 32768
                })
            {
                return Err(());
            }
        }
        Ok(())
    }

    pub(crate) fn revision(&self) -> i32 {
        self.reference.revision as i32
    }

    pub(crate) fn claims(&self) -> Vec<Claim> {
        if self.read_only {
            Vec::new()
        } else {
            vec![super::resource_rules::global()]
        }
    }
}
