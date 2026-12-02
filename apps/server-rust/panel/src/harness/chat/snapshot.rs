use super::{
    EnvironmentRevision, Input, Problem, Profile, RECOVERY_POLICY, Session, SnapshotResolver,
};
use crate::harness::{
    chat_context::{catalog, output_limit},
    dispatch::{runnable_chat_digest, snapshot_digest},
    state::{chat::encode, local_tool::LocalTool},
};
use serde::{Deserialize, Serialize};
use serde_json::value::{RawValue, to_raw_value};
use std::{
    collections::{BTreeMap, HashSet},
    sync::Arc,
};

#[derive(Default, Deserialize, Serialize)]
#[serde(default, rename_all = "camelCase")]
struct Environment {
    session_id: String,
    revision: i64,
    skills: Option<Vec<Box<RawValue>>>,
    servers: Option<Vec<Box<RawValue>>>,
    tools: Option<Vec<String>>,
    resources: Option<Vec<Box<RawValue>>>,
    execution_profiles: Option<Vec<Box<RawValue>>>,
    grants: Option<Vec<Box<RawValue>>>,
    trusted_read_only: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    resource_rules: Option<Vec<Box<RawValue>>>,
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
    skills: [(); 0],
    servers: [(); 0],
    unavailable: [Unavailable; 2],
}

#[derive(Serialize)]
struct Unavailable {
    kind: &'static str,
    code: &'static str,
    reason: &'static str,
}

pub(crate) fn current_resolver(
    docker: bool,
    security: bool,
    databases: bool,
    websites: bool,
) -> Result<SnapshotResolver, Problem> {
    let capabilities =
        crate::tools::current_chat_descriptors(docker, security, databases, websites)
            .into_iter()
            .map(|descriptor| {
                capability(
                    &descriptor,
                    Some(crate::tools::digest(descriptor.get().as_bytes())),
                )
            })
            .collect::<Result<BTreeMap<_, _>, Problem>>()?;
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
    Ok(Arc::new(move |session, profile, input, saved| {
        resolve(session, profile, input, saved, &capabilities, &resident)
    }))
}

fn resolve(
    session: &Session,
    profile: &Profile,
    input: &Input,
    saved: Option<&EnvironmentRevision>,
    available: &BTreeMap<String, Box<RawValue>>,
    resident: &[Box<RawValue>],
) -> Result<Box<RawValue>, Problem> {
    let mut environment: Environment = if let Some(saved) = saved {
        serde_json::from_str(saved.document.get()).map_err(|_| unavailable())?
    } else {
        Environment {
            session_id: session.id.clone(),
            tools: Some(
                available
                    .keys()
                    .filter(|name| {
                        input.authorization_mode == "on-demand"
                            || crate::websites::AgentWrite::named(name).is_none()
                    })
                    .cloned()
                    .collect(),
            ),
            ..Default::default()
        }
    };
    if environment.session_id != session.id
        || environment.revision != saved.map_or(0, |saved| saved.revision)
    {
        return Err(unavailable());
    }
    if input.has_extension_selection()
        || [
            &environment.skills,
            &environment.servers,
            &environment.resources,
            &environment.grants,
            &environment.execution_profiles,
            &environment.resource_rules,
        ]
        .into_iter()
        .any(|entries| entries.as_ref().is_some_and(|entries| !entries.is_empty()))
    {
        return Err(Problem::new(
            409,
            "extension-unavailable",
            "该会话指定的扩展或资源尚未接入 Rust 运行时",
        ));
    }
    // Refresh the database tools in the frozen copy, as the Go chat admission does.
    let selected = environment.tools.get_or_insert_with(Vec::new);
    for name in ["database_instances", "database_provision"] {
        if let Some((name, _)) = available.get_key_value(name)
            && !selected.contains(name)
        {
            selected.push(name.clone());
        }
    }
    let retired = crate::tools::websites::retired_replacement;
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
        } else {
            projected.push(name.clone());
        }
    }
    *selected = projected;
    if let Some(trusted) = &mut environment.trusted_read_only {
        trusted.retain(|name| retired(name).is_none());
    }
    let mut tools = Vec::with_capacity(selected.len() + resident.len());
    for name in selected {
        let raw = available.get(name).ok_or_else(|| {
            Problem::new(
                409,
                "tool-unavailable",
                "该会话固定的工具尚未接入 Rust 运行时",
            )
        })?;
        tools.push(raw.clone());
    }
    tools.extend_from_slice(resident);
    let input_tokens = profile
        .context_tokens
        .saturating_sub(output_limit(profile, &input.reasoning_level, 0))
        .max(0);
    let mut snapshot = Snapshot {
        recovery_policy: RECOVERY_POLICY,
        authorization_mode: input.authorization_mode.clone(),
        automatic: (input.extension_mode == "enabled").then_some(Automatic {
            source: "enabled",
            skills: [],
            servers: [],
            unavailable: [
                Unavailable {
                    kind: "skill",
                    code: "skill-unavailable",
                    reason: "技能配置不可用",
                },
                Unavailable {
                    kind: "mcp",
                    code: "mcp-unavailable",
                    reason: "MCP 配置或连接组件不可用",
                },
            ],
        }),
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
        digest: String::new(),
    };
    let candidate: catalog::Snapshot =
        serde_json::from_str(&encode(&snapshot).map_err(|_| unavailable())?)
            .map_err(|_| unavailable())?;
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
        search_names: crate::tools::websites::search_names(&descriptor.name),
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
        let resolver = current_resolver(false, false, false, true).unwrap();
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

        let resolver = current_resolver(false, false, false, false).unwrap();
        let snapshot = resolver(&session, &profile, &input, None).unwrap();
        assert!(!snapshot.get().contains("website_"));
    }
}
