use super::runtime::container_claims;
use crate::{execution_config::Grant, harness::state::tool_execution::Claim, mcp::LegacyStdio};
use elysian_execution::{
    engine::{DirectoryGrant, Profile, runtime::RuntimeProfile},
    network::Scope,
};
use serde::{Deserialize, Serialize};
use serde_json::value::RawValue;
use std::{io, time::Duration};

#[derive(Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct LegacyPlan {
    profile: RuntimeProfile,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        serialize_with = "Grant::serialize_execution"
    )]
    grant: Option<Grant>,
    script_digest: String,
}

impl LegacyPlan {
    pub(crate) fn new(spec: LegacyStdio, grant: Option<Grant>) -> Self {
        Self {
            profile: RuntimeProfile {
                id: String::new(),
                revision: 0,
                enabled: true,
                name: "MCP stdio".into(),
                image: spec.image,
                runtime: "bash".into(),
                command: spec.command,
                timeout_seconds: 300,
                cpu_millis: 1000,
                memory_bytes: 512 << 20,
                pids: 128,
                created_at: String::new(),
            },
            grant,
            script_digest: String::new(),
        }
    }

    pub(crate) fn read(raw: &RawValue) -> io::Result<Self> {
        let plan: Self = serde_json::from_str(raw.get())?;
        let expected = Self::new(
            LegacyStdio {
                image: plan.profile.image.clone(),
                command: plan.profile.command.clone(),
                grant: None,
            },
            None,
        );
        if plan.profile != expected.profile
            || plan.profile.image.is_empty()
            || plan.profile.command.is_empty()
            || !plan.script_digest.is_empty()
            || plan.grant.as_ref().is_some_and(|grant| !grant.enabled())
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "MCP stdio 固定执行计划无效",
            ));
        }
        Ok(plan)
    }

    pub(crate) fn grant(&self) -> Option<&Grant> {
        self.grant.as_ref()
    }

    pub(crate) fn matches(&self, spec: &LegacyStdio) -> bool {
        self.profile.image == spec.image
            && self.profile.command == spec.command
            && self.grant.as_ref().map(Grant::key)
                == spec
                    .grant
                    .as_ref()
                    .map(|(id, revision)| (id.as_str(), *revision))
    }

    pub(crate) fn limits(&self) -> Profile {
        Profile {
            image: self.profile.image.clone(),
            platform: None,
            timeout: Duration::from_secs(self.profile.timeout_seconds.into()),
            cpu_millis: self.profile.cpu_millis,
            memory_bytes: self.profile.memory_bytes,
            pids: self.profile.pids,
        }
    }

    pub(crate) fn scope(&self) -> crate::execution_config::Result<(Vec<DirectoryGrant>, Scope)> {
        self.grant.as_ref().map_or_else(
            || Ok((Vec::new(), Scope::default())),
            |grant| Ok((grant.directories()?, grant.network()?)),
        )
    }

    pub(crate) fn claims(&self, operation: &str) -> io::Result<(Vec<Claim>, bool)> {
        let (directories, network) = self
            .scope()
            .map_err(|error| io::Error::other(error.message))?;
        Ok((
            container_claims(&directories, operation),
            network.endpoints().is_empty(),
        ))
    }
}
