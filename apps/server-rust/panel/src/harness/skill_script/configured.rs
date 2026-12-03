use super::{Arguments, BASH_TOOLS, Claim, Operation, Summary, Tool, changed, encode};
use crate::{
    execution_config::{Error, Grant, Profile, Record, Selection, Store},
    harness::model::Problem,
};
use elysian_execution::engine::{DirectoryAccess, DirectoryGrant};
use serde::{Deserialize, Serialize};
use serde_json::{json, value::RawValue};
use std::io;

pub(super) fn descriptor(
    name: &str,
    skill: Option<&Summary>,
    config: &Selection,
) -> io::Result<Option<Tool>> {
    let mut tool = if let Some(skill) = skill {
        Tool::descriptor(skill)?
    } else {
        if !BASH_TOOLS.contains(&name) {
            return Ok(None);
        }
        fixed_bash(name)?
    };
    let profiles: Vec<_> = config
        .profiles
        .iter()
        .filter(|profile| skill.is_some() || profile.interpreter() == "bash")
        .map(|profile| profile.identity().key().0)
        .collect();
    if profiles.is_empty() {
        return Ok(None);
    }
    let grants: Vec<_> = std::iter::once("")
        .chain(config.grants.iter().map(|grant| grant.identity().key().0))
        .collect();
    apply_profile_schema(&mut tool, skill.is_some(), Some(&profiles), &grants)?;
    Ok(Some(tool))
}

pub(super) fn unavailable_bash(name: &str) -> io::Result<Tool> {
    let mut tool = fixed_bash(name)?;
    apply_profile_schema(&mut tool, false, None, &[""])?;
    Ok(tool)
}

fn fixed_bash(name: &str) -> io::Result<Tool> {
    let mut tool = Tool::bash_descriptor(name)?;
    tool.description = if name == BASH_TOOLS[0] {
        "审批后在受限容器中运行固定 Bash 入口；默认只写当前任务工作区，额外目录仅限固定授权。"
    } else {
        "审批后在受限容器中运行当前任务工作区内的脚本；默认写入新的工作区版本，额外目录仅限固定授权。"
    }
    .into();
    Ok(tool)
}

fn apply_profile_schema(
    tool: &mut Tool,
    skill: bool,
    profiles: Option<&[&str]>,
    grants: &[&str],
) -> io::Result<()> {
    let mut schema: serde_json::Value = serde_json::from_str(tool.parameters.get())?;
    let properties = schema["properties"].as_object_mut().unwrap();
    properties.remove("access");
    properties.remove("runtime");
    let mut profile = json!({"type":"string"});
    if let Some(profiles) = profiles {
        profile["enum"] = json!(profiles);
    }
    properties.insert("profileId".into(), profile);
    properties.insert("grantId".into(), json!({"type":"string","enum":grants}));
    schema["required"] = if skill {
        json!(["path", "profileId", "grantId", "argv"])
    } else if tool.name == BASH_TOOLS[0] {
        json!(["profileId", "command"])
    } else {
        json!(["profileId", "path", "argv"])
    };
    tool.parameters = RawValue::from_string(encode(&schema)?)?;
    Ok(())
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct Plan {
    profile: Profile,
    #[serde(
        skip_serializing_if = "Option::is_none",
        serialize_with = "Grant::serialize_execution"
    )]
    grant: Option<Grant>,
    pub(crate) script_digest: String,
}

impl Plan {
    pub(crate) fn select(config: &Selection, args: &Arguments) -> io::Result<Self> {
        let profile = config
            .profiles
            .iter()
            .find(|profile| profile.identity().key().0 == args.profile_id)
            .ok_or_else(changed)?;
        let grant = if args.grant_id.is_empty() {
            None
        } else {
            Some(
                config
                    .grants
                    .iter()
                    .find(|grant| grant.identity().key().0 == args.grant_id)
                    .ok_or_else(changed)?
                    .clone(),
            )
        };
        Ok(Self {
            profile: profile.clone(),
            grant,
            script_digest: String::new(),
        })
    }

    pub(crate) fn from_operation(operation: &Operation, args: &Arguments) -> io::Result<Self> {
        if operation.access.is_some()
            || operation.authorization.is_some()
            || operation.preparation.is_some()
        {
            return Err(changed());
        }
        let plan: Self =
            serde_json::from_str(operation.execution.as_deref().ok_or_else(changed)?.get())?;
        if plan.script_digest.is_empty() != args.path.is_empty()
            || (!args.path.is_empty()
                && (plan.script_digest.len() != 64
                    || !plan
                        .script_digest
                        .bytes()
                        .all(|value| value.is_ascii_hexdigit())))
        {
            return Err(changed());
        }
        Ok(plan)
    }

    pub(crate) fn verify(&self, config: &Store) -> Result<(), Problem> {
        let active = config
            .selection(
                [self.profile.identity().key()],
                self.grant.iter().map(|grant| grant.identity().key()),
            )
            .map_err(problem)?;
        if active.profiles.as_slice() != std::slice::from_ref(&self.profile)
            || active.grants.as_slice() != self.grant.as_slice()
        {
            return Err(Problem::new(
                409,
                "execution-changed",
                "执行配置与审批快照不符",
            ));
        }
        Ok(())
    }

    pub(crate) fn limits(&self) -> elysian_execution::engine::Profile {
        self.profile.limits()
    }

    pub(crate) fn command(&self) -> Vec<String> {
        if self.profile.command().is_empty() {
            vec![
                match self.profile.interpreter() {
                    "python" => "python3",
                    runtime => runtime,
                }
                .into(),
            ]
        } else {
            self.profile.command().to_vec()
        }
    }

    pub(crate) fn directories(&self) -> Result<Vec<DirectoryGrant>, Problem> {
        self.granted_directories().map_err(problem)
    }

    pub(crate) fn network(&self) -> Result<elysian_execution::network::Scope, Problem> {
        self.grant
            .as_ref()
            .map_or_else(|| Ok(Default::default()), Grant::network)
            .map_err(problem)
    }

    fn granted_directories(&self) -> Result<Vec<DirectoryGrant>, Error> {
        self.grant
            .as_ref()
            .map_or_else(|| Ok(Vec::new()), Grant::directories)
    }

    pub(crate) fn has_network(&self) -> bool {
        self.grant.as_ref().is_some_and(Grant::has_network)
    }

    pub(crate) fn decision(&self, mode: &str) -> Option<&'static str> {
        super::decision(
            mode,
            !self.has_network()
                && self.granted_directories().is_ok_and(|directories| {
                    directories
                        .iter()
                        .all(|directory| directory.access == DirectoryAccess::Ro)
                }),
        )
    }

    pub(crate) fn claims(
        &self,
        tool: &Tool,
        task: &str,
        operation: &str,
    ) -> io::Result<Vec<Claim>> {
        let directories = self
            .granted_directories()
            .map_err(|err| io::Error::other(err.message))?;
        let mut claims = super::claims(&directories, task);
        if !tool.is_skill() {
            claims.push(super::runtime_claim(operation));
        }
        claims
            .sort_by(|a, b| (&a.kind, &a.authority, &a.key).cmp(&(&b.kind, &b.authority, &b.key)));
        Ok(claims)
    }
}

fn problem(error: Error) -> Problem {
    Problem::new(error.status, error.code, error.message)
}
