use super::{
    Environment, ExtensionCatalogs, McpSelection, Problem, RevisionRef, SessionStore,
    check_environment, default_environment, execution_selection, refresh_selection, resolve_mcp,
    resolve_skills, resource_rules, skill_script, snapshot_digest, unavailable,
};
use serde::{Deserialize, Serialize};
use serde_json::{
    Value, json,
    value::{RawValue, to_raw_value},
};
use std::{collections::BTreeMap, sync::Arc};

pub(crate) type ToolCatalogResolver = Arc<
    dyn Fn(&dyn SessionStore, &str, &str, Option<bool>) -> Result<ToolCatalog, Problem>
        + Send
        + Sync,
>;

#[derive(Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ToolCatalog {
    items: Vec<Entry>,
    #[serde(skip_serializing_if = "String::is_empty")]
    snapshot_digest: String,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct Capability {
    name: String,
    description: String,
    parameters: Box<RawValue>,
    #[serde(default)]
    metadata: BTreeMap<String, Value>,
    source: String,
    read_only: bool,
    #[serde(rename = "ref")]
    reference: RevisionRef,
}

#[derive(Serialize)]
struct Entry {
    #[serde(flatten)]
    capability: Capability,
    selected: bool,
    available: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    reason: Option<&'static str>,
}

impl Entry {
    fn new(raw: &RawValue, selected: bool, available: bool) -> Result<Self, Problem> {
        let mut capability: Capability =
            serde_json::from_str(raw.get()).map_err(|_| unavailable())?;
        let source = capability.source.as_str();
        let backend = match source {
            "workspace" => "workspace",
            "bash" | "script" => "container",
            "mcp-tool" | "mcp-resource" | "mcp-prompt" => "mcp",
            "skill-load" => "store",
            _ => "domain",
        };
        let effect = if capability.read_only {
            "read"
        } else {
            "write"
        };
        for (key, value) in [
            ("domain", source),
            ("action", capability.name.as_str()),
            ("effect", effect),
            ("exposure", "agent"),
            ("version", "1"),
            ("backend", backend),
        ] {
            capability
                .metadata
                .entry(key.into())
                .or_insert_with(|| json!(value));
        }
        capability
            .metadata
            .insert("readOnly".into(), json!(capability.read_only));
        if let Some(id) = match source {
            "builtin" => Some("builtin"),
            "bash" if !selected => Some("execution"),
            "workspace" if !selected => Some("workspace"),
            _ => None,
        } {
            capability.reference = RevisionRef {
                id: id.into(),
                revision: 1,
                digest: String::new(),
            };
        }
        Ok(Self {
            capability,
            selected,
            available,
            reason: (!available)
                .then_some("先在会话环境中固定已启用的 Bash 执行配置，并准备受控执行器"),
        })
    }
}

pub(super) fn list(
    store: &dyn SessionStore,
    id: &str,
    domain: &str,
    available: Option<bool>,
    builtins: &BTreeMap<String, Box<RawValue>>,
    extensions: Option<&ExtensionCatalogs>,
) -> Result<ToolCatalog, Problem> {
    let mut environment = Environment::default();
    let mut result = ToolCatalog::default();
    if !id.is_empty() {
        if store.session(id).map_err(super::super::problem)?.is_none() {
            return Err(Problem::new(404, "not-found", "运行记录不存在"));
        }
        environment = match store.environment(id).map_err(super::super::problem)? {
            Some(saved) => {
                let environment: Environment =
                    serde_json::from_str(saved.document.get()).map_err(|_| unavailable())?;
                if environment.session_id != id || environment.revision != saved.revision {
                    return Err(unavailable());
                }
                environment
            }
            None => default_environment(id, builtins, true),
        };
        check_environment(&environment)?;
        refresh_selection(&mut environment, builtins, true);
    }
    let execution = execution_selection(&environment, extensions)?;
    let rules = resource_rules::resolve(
        extensions.map(|catalogs| catalogs.store.as_ref()),
        &mut environment.resource_rules,
    )
    .map_err(super::super::problem)?;
    let skills = resolve_skills(
        &mut environment.skills,
        None,
        extensions.and_then(|catalogs| catalogs.skills.as_ref()),
    )?;
    let (mcp, materials) = resolve_mcp(
        &mut environment,
        None,
        extensions.and_then(|catalogs| catalogs.mcp.as_ref()),
        McpSelection::Catalog,
        &execution.grants,
    )?;
    let selected = environment.tools.as_deref().unwrap_or_default();
    let contains = |name: &str| selected.iter().any(|value| value == name);
    let mut entries = BTreeMap::new();
    let mut selected_docs = BTreeMap::new();
    let mut add = |raw: &RawValue, selected: bool, ready: bool| -> Result<(), Problem> {
        let entry = Entry::new(raw, selected, ready)?;
        let name = entry.capability.name.clone();
        if selected {
            selected_docs.insert(name.clone(), raw.to_owned());
        }
        entries.insert(name, entry);
        Ok(())
    };
    for (name, raw) in builtins {
        add(raw, contains(name), true)?;
    }
    for summary in &skills {
        let load = summary.capability().map_err(|_| unavailable())?;
        add(&to_raw_value(&load).map_err(|_| unavailable())?, true, true)?;
        if summary.has_scripts
            && extensions
                .and_then(|catalogs| catalogs.skills.as_ref())
                .is_some_and(|catalog| catalog.script_execution)
            && let Some(script) =
                skill_script::Tool::configured_descriptor("", Some(summary), &execution)
                    .map_err(|_| unavailable())?
        {
            add(
                &to_raw_value(&script).map_err(|_| unavailable())?,
                true,
                true,
            )?;
        }
    }
    for tool in mcp {
        let selected = tool.kind == super::mcp_tool::Kind::Resource || contains(&tool.name);
        add(
            &to_raw_value(&tool).map_err(|_| unavailable())?,
            selected,
            true,
        )?;
    }
    if let Some(catalogs) = extensions {
        for name in skill_script::BASH_TOOLS {
            let tool = if catalogs.bash_execution {
                skill_script::Tool::configured_descriptor(name, None, &execution)
                    .map_err(|_| unavailable())?
            } else {
                None
            };
            let ready = tool.is_some();
            if !ready && contains(name) {
                return Err(Problem::new(
                    400,
                    "execution-unavailable",
                    "Bash 能力必须绑定已启用的 Bash 执行配置与执行器",
                ));
            }
            let tool = match tool {
                Some(tool) => tool,
                None => skill_script::Tool::unavailable_bash(name).map_err(|_| unavailable())?,
            };
            add(
                &to_raw_value(&tool).map_err(|_| unavailable())?,
                contains(name),
                ready,
            )?;
        }
    }
    if !id.is_empty() && selected_docs.len() <= 512 {
        let snapshot = to_raw_value(&json!({
            "environment": environment,
            "tools": selected_docs.values().collect::<Vec<_>>(),
            "materials": materials,
            "skillSummaries": skills,
            "executionProfiles": execution.profiles,
            "grants": execution.grants,
            "resourceRules": rules,
            "digest": "",
        }))
        .map_err(|_| unavailable())?;
        result.snapshot_digest = snapshot_digest(&snapshot).map_err(|_| unavailable())?;
    }
    result.items = entries
        .into_values()
        .filter(|entry| {
            (domain.is_empty()
                || entry
                    .capability
                    .metadata
                    .get("domain")
                    .and_then(Value::as_str)
                    == Some(domain))
                && available.is_none_or(|ready| entry.available == ready)
        })
        .collect();
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::harness::{
        sessionstore::{ReadView, sqlite::SqliteStore},
        state::{Session, random_id, stamp},
    };
    use std::{fs, path::PathBuf};
    use tokio_util::sync::CancellationToken;

    struct Fixture(PathBuf);

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn selected_catalog_uses_saved_environment_without_resolving_a_model() {
        let root = Fixture(std::env::temp_dir().join(random_id().unwrap()));
        let store = Arc::new(SqliteStore::open(&root.0.join("harness.sqlite")).unwrap());
        let timestamp = stamp().unwrap();
        let session = Session {
            id: "catalog-session".into(),
            model_profile_id: "unavailable-model".into(),
            model_revision: 1,
            created_at: timestamp.clone(),
            last_activity_at: timestamp,
            last_seq: "0".into(),
            ..Default::default()
        };
        let saved = to_raw_value(&json!({
            "sessionId": session.id,
            "revision": 1,
            "tools": ["platform_sample", "website_source_analysis", "task_workspace_read"],
        }))
        .unwrap();
        store
            .update(&CancellationToken::new(), &mut |tx| {
                tx.save_session(&session)?;
                tx.insert_environment(&session.id, 1, &saved)
            })
            .unwrap();
        let extensions = ExtensionCatalogs::new(store.clone(), None, None, false, None);
        let (_, _, list) = super::super::current_resolver(
            crate::tools::CurrentTools { websites: true, ..Default::default() },
            Some(extensions),
        )
        .unwrap();
        let full = list(store.as_ref(), &session.id, "", None).unwrap();
        let selected: Vec<_> = full
            .items
            .iter()
            .filter(|entry| entry.selected)
            .map(|entry| entry.capability.name.as_str())
            .collect();
        assert_eq!(
            selected,
            [
                "platform_sample",
                "task_workspace_read",
                "website_source_get"
            ]
        );
        assert_eq!(full.snapshot_digest.len(), 64);
        let execution = list(store.as_ref(), &session.id, "execution", Some(false)).unwrap();
        assert_eq!(execution.snapshot_digest, full.snapshot_digest);
        assert_eq!(execution.items.len(), 2);
        assert!(
            execution
                .items
                .iter()
                .all(|entry| !entry.selected && entry.reason.is_some())
        );
        assert_eq!(
            store
                .environment(&session.id)
                .unwrap()
                .unwrap()
                .document
                .get(),
            saved.get()
        );
    }
}
