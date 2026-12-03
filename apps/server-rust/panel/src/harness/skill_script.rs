use super::{
    dispatch::bound_access_digest,
    mcp_tool::ContainerAccess,
    model::Problem,
    skill_loading::{Loaded, Summary},
    state::{
        chat::{RevisionRef, encode},
        tool_execution::{Access, Approval, Claim, Operation},
    },
};
use crate::{skills, tools::digest};
use elysian_execution::{
    engine::{DirectoryAccess, DirectoryGrant},
    network::{Endpoint, Scope},
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json, value::RawValue};
use std::{
    fs::File,
    io::{self, Seek},
};
use tokio_util::sync::CancellationToken;

mod configured;
pub(crate) use configured::Plan as ConfiguredPlan;

const SOURCE: &str = "script";
pub(crate) const BASH_TOOLS: [&str; 2] = ["task_bash_command", "task_bash_script"];
const BASH_DESCRIPTION: &str = "在受限 Bash 容器执行；运行环境及目录、网络权限由本轮权限模式裁决。access 只声明需求，不授予权限。宿主路径会映射为 /grants/0 等；默认只使用任务工作区。";
const PARAMETERS: &str = r#"{"additionalProperties":false,"properties":{"access":{"additionalProperties":false,"properties":{"directories":{"items":{"additionalProperties":false,"properties":{"access":{"enum":["ro","rw"],"type":"string"},"path":{"type":"string"}},"required":["path","access"],"type":"object"},"maxItems":16,"type":"array"},"network":{"items":{"additionalProperties":false,"properties":{"host":{"type":"string"},"port":{"maximum":65535,"minimum":1,"type":"integer"},"scheme":{"enum":["http","https"],"type":"string"}},"required":["scheme","host","port"],"type":"object"},"maxItems":64,"type":"array"},"privateCidrs":{"items":{"type":"string"},"maxItems":32,"type":"array"}},"type":"object"},"argv":{"items":{"maxLength":4096,"type":"string"},"maxItems":64,"type":"array"},"path":{"maxLength":4096,"minLength":1,"type":"string"},"runtime":{"enum":["bash","python","node"],"type":"string"}},"required":["path","argv","runtime"],"type":"object"}"#;

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct Tool {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    search_names: Vec<String>,
    pub(crate) name: String,
    description: String,
    parameters: Box<RawValue>,
    source: String,
    #[serde(rename = "ref")]
    pub(crate) reference: RevisionRef,
    read_only: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    metadata: Option<BashMetadata>,
}

#[derive(Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct BashMetadata {
    domain: String,
    action: String,
    effect: String,
    exposure: String,
    backend: String,
    version: String,
    read_only: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Arguments {
    #[serde(default)]
    pub(crate) path: String,
    #[serde(default)]
    pub(crate) runtime: String,
    #[serde(default)]
    command: String,
    #[serde(default)]
    argv: Vec<String>,
    #[serde(default)]
    access: Requested,
    #[serde(default, rename = "profileId")]
    profile_id: String,
    #[serde(default, rename = "grantId")]
    grant_id: String,
}

#[derive(Default, Deserialize)]
#[serde(default, rename_all = "camelCase", deny_unknown_fields)]
struct Requested {
    directories: Vec<DirectoryGrant>,
    network: Vec<Endpoint>,
    private_cidrs: Vec<String>,
}

pub struct Prepared {
    pub(crate) capability: Box<RawValue>,
    pub(crate) arguments: String,
    pub(crate) container: Option<ContainerAccess>,
    pub(crate) script_digest: String,
    pub(crate) workspace_revision: i64,
}

impl Tool {
    pub(super) fn unavailable_bash(name: &str) -> io::Result<Self> {
        configured::unavailable_bash(name)
    }

    pub(super) fn descriptor(summary: &Summary) -> io::Result<Self> {
        Ok(Self {
            search_names: vec![summary.name.clone()],
            name: format!(
                "script_{}",
                &digest(format!("{}\0run", summary.reference.id).as_bytes())[..24]
            ),
            description: format!(
                "审批后在受限容器执行已加载技能 {} 的脚本；文件保留在当前任务工作区。",
                summary.name
            ),
            parameters: RawValue::from_string(PARAMETERS.into())?,
            source: SOURCE.into(),
            reference: summary.reference.clone(),
            read_only: false,
            metadata: None,
        })
    }

    pub(crate) fn bash_descriptor(name: &str) -> io::Result<Self> {
        let mut schema: Value = serde_json::from_str(PARAMETERS)?;
        let properties = schema["properties"].as_object_mut().unwrap();
        properties.remove("runtime");
        if name == BASH_TOOLS[0] {
            properties.remove("path");
            properties.remove("argv");
            properties.insert(
                "command".into(),
                json!({"type":"string","minLength":1,"maxLength":16384}),
            );
            schema["required"] = json!(["command"]);
        } else {
            properties.get_mut("path").unwrap()["maxLength"] = json!(1024);
            schema["required"] = json!(["path", "argv"]);
        }
        Ok(Self {
            search_names: Vec::new(),
            name: name.into(),
            description: BASH_DESCRIPTION.into(),
            parameters: RawValue::from_string(encode(&schema)?)?,
            source: "bash".into(),
            reference: RevisionRef::default(),
            read_only: false,
            metadata: Some(BashMetadata {
                domain: "execution".into(),
                action: name.into(),
                effect: "execute".into(),
                exposure: "agent".into(),
                backend: "container".into(),
                version: "1".into(),
                read_only: false,
            }),
        })
    }

    pub(crate) fn owns(name: &str) -> bool {
        name.starts_with("script_") || BASH_TOOLS.contains(&name)
    }

    pub(crate) fn is_skill(&self) -> bool {
        self.source == SOURCE
    }

    pub(crate) fn frozen(raw: &RawValue) -> Option<Self> {
        Self::frozen_with_config(raw, None)
    }

    pub(crate) fn read(raw: &RawValue) -> Option<Self> {
        let tool: Self = serde_json::from_str(raw.get()).ok()?;
        Self::owns(&tool.name).then_some(tool)
    }

    pub(crate) fn frozen_with_config(
        raw: &RawValue,
        config: Option<&crate::execution_config::Selection>,
    ) -> Option<Self> {
        let tool: Self = serde_json::from_str(raw.get()).ok()?;
        let expected = if let Some(config) = config {
            configured::descriptor(
                &tool.name,
                tool.is_skill()
                    .then(|| Summary {
                        reference: tool.reference.clone(),
                        name: tool.search_names.first().cloned().unwrap_or_default(),
                        description: String::new(),
                        has_scripts: true,
                    })
                    .as_ref(),
                config,
            )
            .ok()??
        } else if BASH_TOOLS.contains(&tool.name.as_str()) {
            Self::bash_descriptor(&tool.name).ok()?
        } else {
            let [name] = tool.search_names.as_slice() else {
                return None;
            };
            Self::descriptor(&Summary {
                reference: tool.reference.clone(),
                name: name.clone(),
                description: String::new(),
                has_scripts: true,
            })
            .ok()?
        };
        if BASH_TOOLS.contains(&tool.name.as_str()) {
            if tool.reference != expected.reference {
                return None;
            }
        } else if tool.reference.id.is_empty()
            || tool.reference.revision <= 0
            || tool.reference.digest.len() != 64
            || !tool.reference.digest.bytes().all(|b| b.is_ascii_hexdigit())
        {
            return None;
        }
        (tool.name == expected.name
            && tool.description == expected.description
            && (tool.source == expected.source
                || BASH_TOOLS.contains(&tool.name.as_str()) && tool.source == tool.name)
            && tool.search_names == expected.search_names
            && tool.metadata == expected.metadata
            && !tool.read_only
            && serde_json::from_str::<Value>(tool.parameters.get()).ok()?
                == serde_json::from_str::<Value>(expected.parameters.get()).ok()?)
        .then_some(tool)
    }

    pub(super) fn configured_descriptor(
        name: &str,
        summary: Option<&Summary>,
        config: &crate::execution_config::Selection,
    ) -> io::Result<Option<Self>> {
        configured::descriptor(name, summary, config)
    }

    pub(crate) fn selected(&self, raw: &RawValue) -> bool {
        if !self.is_skill() {
            return true;
        }
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Snapshot {
            skill_summaries: Vec<Summary>,
            tool_loading: String,
        }
        serde_json::from_str::<Snapshot>(raw.get()).is_ok_and(|snapshot| {
            snapshot.tool_loading == "on-demand/v2"
                && snapshot.skill_summaries.iter().any(|summary| {
                    summary.reference == self.reference
                        && self.search_names == [summary.name.as_str()]
                })
        })
    }

    pub(crate) fn loaded(&self, history: &[Loaded]) -> bool {
        history.iter().any(|item| item.reference == self.reference)
    }

    pub(crate) fn arguments(&self, raw: &RawValue) -> Result<Arguments, Problem> {
        let invalid = || Problem::new(400, "invalid-arguments", "模型参数不符合固定工具描述符");
        super::schema::check(&self.parameters, raw).map_err(|_| invalid())?;
        let mut args: Arguments = serde_json::from_str(raw.get()).map_err(|_| invalid())?;
        if !self.is_skill() {
            args.runtime = "bash".into();
        }
        if self.name == BASH_TOOLS[0]
            && (args.command.trim().is_empty()
                || args.command.len() > 16 << 10
                || args.command.contains('\0'))
        {
            return Err(Problem::new(
                400,
                "invalid-bash",
                "Bash 命令必须是有效的非空文本且不超过 16 KiB",
            ));
        }
        if (self.is_skill() && !args.path.starts_with("scripts/"))
            || (self.name != BASH_TOOLS[0] && super::workspace::validate_path(&args.path).is_err())
            || args.argv.iter().any(|arg| arg.contains('\0'))
        {
            return Err(Problem::new(
                400,
                "execution-script",
                "技能脚本必须使用 scripts 目录下的有效相对路径和参数",
            ));
        }
        elysian_execution::network::validate(&args.access.network, &args.access.private_cidrs)
            .map_err(|error| Problem::new(400, error.code(), error.message()))?;
        Ok(args)
    }

    pub(crate) fn package(
        &self,
        store: &skills::Store,
        path: &str,
    ) -> Result<(skills::Skill, String), Problem> {
        let package = store
            .enabled_revision(&self.reference.id, self.reference.revision)
            .map_err(skill_problem)?;
        if package.digest != self.reference.digest {
            return Err(Problem::new(409, "skill-changed", "技能包摘要发生变化"));
        }
        let digest = package
            .files
            .iter()
            .find(|file| file.path == path && file.path.starts_with("scripts/"))
            .map(|file| file.digest.clone())
            .ok_or_else(|| {
                Problem::new(
                    400,
                    "script-not-found",
                    "脚本不在固定工作区或已加载技能包中",
                )
            })?;
        Ok((package, digest))
    }
}

pub(crate) fn write_package(
    store: &skills::Store,
    package: &skills::Skill,
    mut output: File,
    cancel: &CancellationToken,
) -> Result<File, Problem> {
    let storage = |_| Problem::new(503, "skill-storage", "无法准备固定技能包的执行归档");
    let mut archive = tar::Builder::new(&mut output);
    for entry in &package.files {
        if cancel.is_cancelled() {
            return Err(Problem::new(409, "cancelled", "工具调用已取消"));
        }
        let body = store
            .read_file(
                &package.id,
                package.revision,
                &entry.path,
                skills::ARCHIVE_LIMIT,
            )
            .map_err(skill_problem)?;
        let mut header = tar::Header::new_gnu();
        header.set_mode(0o444);
        header.set_entry_type(tar::EntryType::Regular);
        header.set_size(body.len() as u64);
        archive
            .append_data(&mut header, &entry.path, &body[..])
            .map_err(storage)?;
    }
    archive.into_inner().map_err(storage)?;
    output.rewind().map_err(storage)?;
    Ok(output)
}

pub(crate) fn skill_problem(error: skills::Error) -> Problem {
    Problem::new(error.status, error.code, error.message)
}

impl Arguments {
    pub(crate) fn directories(&self) -> &[DirectoryGrant] {
        &self.access.directories
    }

    pub(crate) fn has_network(&self) -> bool {
        !self.access.network.is_empty()
    }

    pub(crate) fn network(&self) -> Result<Scope, Problem> {
        Scope::new(
            self.access.network.clone(),
            self.access.private_cidrs.clone(),
        )
        .map_err(|error| Problem::new(400, error.code(), error.message()))
    }

    pub(crate) fn decision(&self, mode: &str) -> Option<&'static str> {
        decision(
            mode,
            !self.has_network()
                && self
                    .directories()
                    .iter()
                    .all(|dir| dir.access == DirectoryAccess::Ro),
        )
    }

    pub(crate) fn command(&self, tool: &Tool, mut command: Vec<String>) -> Vec<String> {
        if !tool.is_skill() {
            let mut command = vec!["bash".into(), "--noprofile".into(), "--norc".into()];
            if self.path.is_empty() {
                command.extend(["-c".into(), self.command.clone(), "elysian-command".into()]);
            } else {
                command.extend(["--".into(), format!("/workspace/{}", self.path)]);
                command.extend(self.argv.iter().cloned());
            }
            return command;
        }
        command.push(format!("/bundle/skill/{}", self.path));
        command.extend(self.argv.iter().cloned());
        command
    }

    pub(crate) fn claims(&self, task: &str, tool: &Tool, operation: &str) -> Vec<Claim> {
        let mut claims = claims(self.directories(), task);
        if self.has_network() && !tool.is_skill() {
            claims.push(runtime_claim(operation));
        }
        claims
    }
}

fn decision(mode: &str, isolated: bool) -> Option<&'static str> {
    match mode {
        "full" => Some("full-authorized"),
        "assist" if isolated => Some("assist-isolated"),
        "" | "ask" | "assist" => Some("human-approval"),
        _ => None,
    }
}

fn runtime_claim(operation: &str) -> Claim {
    Claim {
        kind: "runtime".into(),
        authority: "local".into(),
        key: operation.into(),
        access: "write".into(),
        subtree: false,
    }
}

fn claims(directories: &[DirectoryGrant], task: &str) -> Vec<Claim> {
    let mut claims: Vec<_> = directories
        .iter()
        .map(|directory| Claim {
            kind: "filesystem".into(),
            authority: "local".into(),
            key: directory.path.clone(),
            access: if directory.access == DirectoryAccess::Ro {
                "read"
            } else {
                "write"
            }
            .into(),
            subtree: true,
        })
        .collect();
    claims.sort_by(|left, right| left.key.cmp(&right.key));
    claims.push(Claim {
        kind: "workspace".into(),
        authority: "local".into(),
        key: format!("/{task}"),
        access: "write".into(),
        subtree: true,
    });
    claims
}

impl Prepared {
    pub(crate) fn freeze(&self, operation: &mut Operation, timeout_seconds: u32) -> io::Result<()> {
        let empty = RawValue::from_string("[]".into())?;
        let mut access = Access {
            revision: 1,
            digest: String::new(),
            scope_key: String::new(),
            kind: SOURCE.into(),
            directories: None,
            network: Some(empty.clone()),
            private_cidrs: Some(empty.clone()),
            resources: Some(empty),
            runtime: None,
            session_allowed: false,
            reason: String::new(),
        };
        let profile = self
            .container
            .as_ref()
            .ok_or_else(changed)?
            .freeze_with_digest(
                operation,
                &mut access,
                timeout_seconds,
                self.script_digest.clone(),
            )?;
        access.scope_key = scope_key(&access, profile)?;
        access.digest = access_digest(operation, &access).map_err(io::Error::other)?;
        operation.access = Some(access);
        Ok(())
    }
}

fn scope_key(
    access: &Access,
    mut profile: elysian_execution::engine::runtime::RuntimeProfile,
) -> io::Result<String> {
    #[derive(Serialize)]
    #[serde(rename_all = "PascalCase")]
    struct Scope {
        profile: elysian_execution::engine::runtime::RuntimeProfile,
        tool: &'static str,
        #[serde(rename = "Ref")]
        reference: Value,
        catalog: &'static str,
        arguments: &'static str,
        access: Access,
        file_root: Option<()>,
    }
    let mut scoped = access.clone();
    scoped.revision = 0;
    scoped.digest.clear();
    scoped.scope_key.clear();
    scoped.reason.clear();
    let mut directories: Vec<DirectoryGrant> =
        serde_json::from_str(scoped.directories.as_deref().ok_or_else(changed)?.get())?;
    directories.sort_by(|a, b| a.path.cmp(&b.path));
    scoped.directories = Some(RawValue::from_string(encode(&directories)?)?);
    super::mcp_tool::normalize_network(&mut scoped)?;
    let mut runtime: Runtime =
        serde_json::from_str(scoped.runtime.as_deref().ok_or_else(changed)?.get())?;
    runtime.requires_download = false;
    scoped.runtime = Some(RawValue::from_string(encode(&runtime)?)?);
    profile.id.clear();
    profile.name.clear();
    profile.created_at.clear();
    profile.revision = 0;
    profile.enabled = false;
    profile.timeout_seconds = 0;
    Ok(digest(
        encode(&Scope {
            profile,
            tool: "isolated-script",
            reference: json!({"id":"","revision":0}),
            catalog: "",
            arguments: "",
            access: scoped,
            file_root: None,
        })?
        .as_bytes(),
    ))
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct Runtime {
    name: String,
    image: String,
    platform: String,
    requires_download: bool,
}

pub(crate) fn access_digest(operation: &Operation, access: &Access) -> Result<String, String> {
    let tool = Tool::frozen(&operation.capability).ok_or_else(|| changed().to_string())?;
    let raw = RawValue::from_string(encode(&tool).map_err(|error| error.to_string())?)
        .map_err(|error| error.to_string())?;
    bound_access_digest(
        &operation.id,
        &operation.run_id,
        &operation.arguments_json,
        &operation.snapshot_digest,
        &raw,
        operation.execution.as_deref(),
        None,
        access,
    )
}

pub(crate) fn plan(
    operation: &Operation,
    arguments: &Arguments,
) -> io::Result<(ContainerAccess, String)> {
    let access = operation.access.as_ref().ok_or_else(changed)?;
    let (container, digest) = ContainerAccess::script_plan(operation, &arguments.runtime)?;
    let empty =
        |value: &Option<Box<RawValue>>| value.as_deref().is_some_and(|raw| raw.get() == "[]");
    if access.kind != SOURCE
        || access.revision < 1
        || access.session_allowed
        || !empty(&access.resources)
        || container.network != arguments.network().map_err(|_| changed())?
        || digest.is_empty() != arguments.path.is_empty()
        || container.directories != arguments.directories()
        || scope_key(access, container.environment.profile.clone())? != access.scope_key
        || access_digest(operation, access).as_deref() != Ok(access.digest.as_str())
    {
        return Err(changed());
    }
    Ok((container, digest))
}

pub(crate) fn approved(operation: &Operation, approval: Option<&Approval>) -> bool {
    let Some((access, authority)) = operation
        .access
        .as_ref()
        .zip(operation.authorization.as_ref())
    else {
        return false;
    };
    if authority.id != operation.id
        || authority.digest != access.digest
        || authority.decision != "once"
        || !authority.session_authorization_id.is_empty()
        || authority.created_at.is_empty()
    {
        return false;
    }
    if operation.decision_source == "human-approval" {
        operation.policy == "approval-required"
            && approval.is_some_and(|approval| {
                approval.id == operation.approval_id
                    && approval.access.as_ref().is_some_and(|confirmed| {
                        confirmed.digest == access.digest
                            && access_digest(operation, confirmed).as_deref()
                                == Ok(access.digest.as_str())
                    })
                    && approval.access_decision.as_ref().is_some_and(|decision| {
                        decision.expected_revision == access.revision
                            && decision.expected_digest == access.digest
                            && decision.decision == "once"
                            && super::state::valid_request_id(&decision.request_id)
                    })
            })
    } else {
        operation.policy == operation.decision_source
            && operation.approval_id.is_empty()
            && approval.is_none()
    }
}

fn changed() -> io::Error {
    io::Error::other("技能脚本的执行快照与批准范围不符")
}
