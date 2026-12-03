use crate::{
    harness::state::{
        chat::encode,
        tool_execution::{Access, Claim, Operation},
    },
    mcp::ProbeCommand,
};
use elysian_execution::{
    engine::{
        DirectoryAccess, DirectoryGrant,
        runtime::{Environment, RuntimeProfile},
    },
    network::{Endpoint, Scope},
};
use serde::{Deserialize, Serialize};
use serde_json::value::RawValue;
use std::io;

#[derive(Clone)]
pub(crate) struct ContainerAccess {
    pub(crate) environment: Environment,
    pub(crate) directories: Vec<DirectoryGrant>,
    pub(crate) network: Scope,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct AccessRuntime {
    name: String,
    image: String,
    platform: String,
    pub(super) requires_download: bool,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct ExecutionPlan {
    profile: RuntimeProfile,
    grant: Grant,
    script_digest: String,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Grant {
    id: String,
    revision: u32,
    enabled: bool,
    name: String,
    directories: Option<Vec<DirectoryGrant>>,
    network: Option<Vec<Endpoint>>,
    private_cidrs: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    resources: Vec<()>,
    created_at: String,
}

impl ContainerAccess {
    pub(super) fn freeze(
        &self,
        operation: &mut Operation,
        access: &mut Access,
        timeout_seconds: u32,
    ) -> io::Result<RuntimeProfile> {
        self.freeze_with_digest(operation, access, timeout_seconds, String::new())
    }

    pub(crate) fn freeze_with_digest(
        &self,
        operation: &mut Operation,
        access: &mut Access,
        timeout_seconds: u32,
        script_digest: String,
    ) -> io::Result<RuntimeProfile> {
        let mut profile = self.environment.profile.clone();
        profile.timeout_seconds = profile.timeout_seconds.min(timeout_seconds);
        let plan = ExecutionPlan {
            profile: profile.clone(),
            grant: Grant {
                id: format!("authorization-{}", operation.id),
                revision: 1,
                enabled: true,
                name: "运行时授权".into(),
                directories: (!self.directories.is_empty()).then(|| self.directories.clone()),
                network: (!self.network.endpoints().is_empty())
                    .then(|| self.network.endpoints().to_vec()),
                private_cidrs: (!self.network.private_cidrs().is_empty())
                    .then(|| self.network.private_cidrs().to_vec()),
                resources: Vec::new(),
                created_at: String::new(),
            },
            script_digest,
        };
        let runtime = AccessRuntime {
            name: profile.name.clone(),
            image: profile.image.clone(),
            platform: self.environment.platform.clone(),
            requires_download: self.environment.requires_download,
        };
        access.directories = Some(RawValue::from_string(encode(&self.directories)?)?);
        encode_network(
            access,
            self.network.endpoints(),
            self.network.private_cidrs(),
        )?;
        access.runtime = Some(RawValue::from_string(encode(&runtime)?)?);
        operation.execution = Some(RawValue::from_string(encode(&plan)?)?);
        Ok(profile)
    }

    pub(crate) fn from_operation(operation: &Operation) -> io::Result<Option<Self>> {
        Self::read_plan(operation, None).map(|plan| plan.map(|(container, _)| container))
    }

    pub(crate) fn script_plan(operation: &Operation, runtime: &str) -> io::Result<(Self, String)> {
        Self::read_plan(operation, Some(runtime))?.ok_or_else(changed)
    }

    fn read_plan(
        operation: &Operation,
        script_runtime: Option<&str>,
    ) -> io::Result<Option<(Self, String)>> {
        let access = operation.access.as_ref().ok_or_else(changed)?;
        let (runtime, plan) = match (&access.runtime, &operation.execution) {
            (None, None) => return Ok(None),
            (Some(runtime), Some(plan)) => (runtime, plan),
            _ => return Err(changed()),
        };
        let runtime: AccessRuntime = serde_json::from_str(runtime.get())?;
        let ExecutionPlan {
            profile,
            grant,
            script_digest,
        } = serde_json::from_str(plan.get())?;
        let dirs = directories(access)?;
        let network = access_network(access)?;
        let (profile_id, runtime_name) = script_runtime.map_or_else(
            || ("runtime-mcp".into(), "bash"),
            |name| (format!("runtime-{name}"), name),
        );
        let script_valid = if let Some(name) = script_runtime {
            let interpreter = match name {
                "bash" => "bash",
                "python" => "python3",
                "node" => "node",
                _ => return Err(changed()),
            };
            profile.command == [interpreter]
                && (script_digest.is_empty()
                    || (script_digest.len() == 64
                        && script_digest.bytes().all(|byte| byte.is_ascii_hexdigit())))
        } else {
            !profile.command.is_empty() && script_digest.is_empty()
        };
        if runtime.name != profile.name
            || runtime.image != profile.image
            || !matches!(runtime.platform.as_str(), "linux/amd64" | "linux/arm64")
            || profile.id != profile_id
            || profile.revision != 1
            || profile.runtime != runtime_name
            || !profile.enabled
            || !(1..=300).contains(&profile.timeout_seconds)
            || profile.cpu_millis != 500
            || profile.memory_bytes != 256 << 20
            || profile.pids != 64
            || !script_valid
            || grant.id != format!("authorization-{}", operation.id)
            || grant.revision != 1
            || !grant.enabled
            || grant.directories.as_deref().unwrap_or_default() != dirs
            || grant.network.as_deref().unwrap_or_default() != network.endpoints()
            || grant.private_cidrs.as_deref().unwrap_or_default() != network.private_cidrs()
            || !grant.resources.is_empty()
        {
            return Err(changed());
        }
        Ok(Some((
            Self {
                directories: dirs,
                network,
                environment: Environment {
                    profile,
                    platform: runtime.platform,
                    requires_download: runtime.requires_download,
                    version: "configured".into(),
                },
            },
            script_digest,
        )))
    }

    pub(crate) fn matches_command(&self, command: &ProbeCommand) -> bool {
        self.environment.profile.image == command.image
            && self.environment.profile.command == command.command
            && self.directories == command.directories
            && self.network == command.network
    }

    pub(crate) fn claims(&self, operation: &str) -> Vec<Claim> {
        container_claims(&self.directories, operation)
    }
}

pub(super) fn container_claims(directories: &[DirectoryGrant], operation: &str) -> Vec<Claim> {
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
        kind: "runtime".into(),
        authority: "local".into(),
        key: operation.into(),
        access: "write".into(),
        subtree: false,
    });
    claims
}

fn access_network(access: &Access) -> io::Result<Scope> {
    let endpoints = access.network.as_deref().ok_or_else(changed)?;
    let cidrs = access.private_cidrs.as_deref().ok_or_else(changed)?;
    Scope::new(
        serde_json::from_str(endpoints.get())?,
        serde_json::from_str(cidrs.get())?,
    )
    .map_err(|_| changed())
}

fn encode_network(access: &mut Access, endpoints: &[Endpoint], cidrs: &[String]) -> io::Result<()> {
    access.network = Some(RawValue::from_string(encode(&endpoints)?)?);
    access.private_cidrs = Some(RawValue::from_string(encode(&cidrs)?)?);
    Ok(())
}

pub(crate) fn normalize_network(access: &mut Access) -> io::Result<()> {
    let scope = access_network(access)?;
    let mut ordered: Vec<_> = scope
        .endpoints()
        .iter()
        .map(|endpoint| {
            let encoded = encode(endpoint)?;
            Ok((crate::tools::digest(encoded.as_bytes()), endpoint.clone()))
        })
        .collect::<io::Result<_>>()?;
    ordered.sort_unstable_by(|left, right| left.0.cmp(&right.0));
    let endpoints: Vec<_> = ordered.into_iter().map(|(_, endpoint)| endpoint).collect();
    let mut cidrs = scope.private_cidrs().to_vec();
    cidrs.sort_unstable();
    encode_network(access, &endpoints, &cidrs)
}

pub(super) fn directories(access: &Access) -> io::Result<Vec<DirectoryGrant>> {
    let raw = access.directories.as_ref().ok_or_else(changed)?;
    serde_json::from_str(raw.get()).map_err(io::Error::other)
}

fn changed() -> io::Error {
    io::Error::other("MCP 容器运行环境与批准范围不符")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::harness::state::tool_execution::McpAccess;
    use serde_json::json;

    #[test]
    fn container_approval_preserves_ranges_and_hashes_scope_independently_of_order() {
        let catalog = "0".repeat(64);
        let name = crate::mcp::alias("mcp", "fixture", "lookup");
        let raw = RawValue::from_string(
            json!({
                "name": name, "description": "fixture", "parameters":{"type":"object"},
                "source":"mcp-tool", "ref":{"id":"fixture","revision":1,"digest":catalog},
                "originalName":"lookup", "catalogDigest":catalog, "readOnly":false
            })
            .to_string(),
        )
        .unwrap();
        let tool = super::super::Tool::frozen(&raw).unwrap();
        let operation = || {
            serde_json::from_value::<Operation>(json!({
                "id":"operation", "runId":"run", "taskId":"task", "modelRequestId":"response",
                "callIndex":0, "modelCallId":"model-call", "argumentsJson":"{}",
                "capability":raw, "snapshotDigest":"snapshot", "workspaceRevision":0,
                "policy":"approval-required", "status":"waiting-approval", "callId":"call",
                "createdAt":"2026-12-02T00:00:00Z"
            }))
            .unwrap()
        };
        let environment: Environment = serde_json::from_value(json!({
            "profile":{"id":"runtime-mcp","revision":1,"enabled":true,
                "name":"Fixture","image":"mcp","runtime":"bash","command":["fixture"],
                "timeoutSeconds":300,"cpuMillis":500,"memoryBytes":268435456,"pids":64,"createdAt":""},
            "version":"configured", "platform":"linux/amd64", "requiresDownload":true
        })).unwrap();
        let directories = vec![
            DirectoryGrant {
                path: "/srv/write".into(),
                access: DirectoryAccess::Rw,
            },
            DirectoryGrant {
                path: "/srv/read".into(),
                access: DirectoryAccess::Ro,
            },
        ];
        let endpoints = vec![
            Endpoint {
                scheme: "https".into(),
                host: "registry.example.com".into(),
                port: 443,
            },
            Endpoint {
                scheme: "http".into(),
                host: "tools.example.com".into(),
                port: 80,
            },
        ];
        let cidrs = vec!["fd01::/16".to_string(), "10.1.0.0/16".to_string()];
        let scope = Scope::new(endpoints.clone(), cidrs.clone()).unwrap();
        let freeze = |directories: Vec<DirectoryGrant>, network: Scope| {
            let mut operation = operation();
            let prepared = McpAccess {
                capability: raw.clone(),
                server_name: "Fixture".into(),
                container: Some(ContainerAccess {
                    environment: environment.clone(),
                    directories,
                    network,
                }),
            };
            tool.freeze_access(&mut operation, &prepared, false, 30)
                .unwrap();
            operation
        };
        let original = freeze(directories.clone(), scope.clone());
        let checked = ContainerAccess::from_operation(&original).unwrap().unwrap();
        assert_eq!(checked.directories, directories);
        assert_eq!(checked.network, scope);
        assert_eq!(checked.environment.profile.timeout_seconds, 30);
        let claims = checked.claims("operation");
        assert_eq!(
            (claims[0].key.as_str(), claims[0].access.as_str()),
            ("/srv/read", "read")
        );
        assert_eq!(
            (claims[1].key.as_str(), claims[1].access.as_str()),
            ("/srv/write", "write")
        );
        assert_eq!(claims[2].kind, "runtime");

        let mut changed = directories;
        changed.reverse();
        let mut reversed_network = endpoints.clone();
        reversed_network.reverse();
        let mut reversed_cidrs = cidrs.clone();
        reversed_cidrs.reverse();
        let reordered = freeze(
            changed.clone(),
            Scope::new(reversed_network, reversed_cidrs).unwrap(),
        );
        let approved = original.access.unwrap();
        let reordered = reordered.access.unwrap();
        assert_eq!(approved.scope_key, reordered.scope_key);
        assert_ne!(approved.digest, reordered.digest);
        changed[0].access = DirectoryAccess::Rw;
        assert_ne!(
            approved.scope_key,
            freeze(changed, scope.clone()).access.unwrap().scope_key
        );
        let narrower = Scope::new(vec![endpoints[0].clone()], cidrs).unwrap();
        assert_ne!(
            approved.scope_key,
            freeze(checked.directories.clone(), narrower)
                .access
                .unwrap()
                .scope_key,
        );
        let mut tampered = freeze(checked.directories, scope);
        let raw = tampered.execution.as_ref().unwrap();
        let mut plan: serde_json::Value = serde_json::from_str(raw.get()).unwrap();
        plan["grant"]["network"][0]["port"] = 8443.into();
        tampered.execution = Some(serde_json::value::to_raw_value(&plan).unwrap());
        assert!(ContainerAccess::from_operation(&tampered).is_err());
    }
}
