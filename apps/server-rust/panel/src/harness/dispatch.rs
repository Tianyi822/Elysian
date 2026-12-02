use super::{
    batch::pool::DispatchGate,
    chat_context::catalog::{SEARCH_NAME, Snapshot as SearchSnapshot, matches_descriptor},
    sessionstore::{CommitReceipt, DispatchRecords, SessionStore},
    state::{
        chat::encode,
        local_tool::LocalTool,
        tool_execution::{Approval, Claim, DispatchKind, Operation as StoredOperation},
    },
};
use crate::{
    files::RootGrant,
    tools::{Authority, Binding, Ticket, builtin_descriptor, digest},
    websites::{AgentWrite, WriteInput},
};
use elysian_go_compat::{
    compact_json_for_go,
    json::{Json, parse, quote, raw_members},
};
use kardia::Result;
use serde::{Deserialize, Serialize};
use serde_json::{Value, value::RawValue};
use std::{
    collections::HashSet,
    sync::{Arc, Mutex},
};
use tokio_util::sync::CancellationToken;

#[derive(Clone)]
pub struct DispatchAuthorizer {
    store: Arc<dyn SessionStore>,
    admit: DispatchGate,
    authority: Authority,
    issued: Arc<Mutex<HashSet<String>>>,
}

pub struct AuthorizedCall {
    pub catalog: String,
    pub tool: String,
    pub arguments: Value,
    pub(crate) arguments_json: Box<RawValue>,
    pub ticket: Ticket,
}

impl DispatchAuthorizer {
    pub fn new(store: Arc<dyn SessionStore>, admit: DispatchGate) -> Self {
        Self {
            store,
            admit,
            authority: Authority::committed(),
            issued: Arc::default(),
        }
    }

    pub fn authority(&self) -> Authority {
        self.authority.clone()
    }

    /// The owning slot passes the exact operation and receipt returned by its dispatch
    /// transaction. Recovery settles interrupted dispatches before a slot can claim them.
    pub async fn issue(
        &self,
        operation: Box<RawValue>,
        receipt: CommitReceipt,
        cancel: &CancellationToken,
    ) -> Result<AuthorizedCall> {
        if cancel.is_cancelled() {
            return Err("调用已取消".into());
        }
        let store = self.store.clone();
        let (records, checked) = blocking(move || {
            let op: Operation = decode(&operation)?;
            let current = read(&*store, &op.id)?;
            if current.operation.get() != operation.get()
                || !(current.intent_watermark..=current.watermark).contains(&receipt.watermark)
            {
                return Err(changed());
            }
            let checked = check(&current, op)?;
            Ok((current, checked))
        })
        .await?;
        self.store
            .await_replicated(records.watermark, cancel)
            .await
            .map_err(|error| error.to_string())?;

        let permit = tokio::select! {
            biased;
            _ = cancel.cancelled() => return Err("调用已取消".into()),
            permit = (self.admit)() => permit.map_err(|error| error.to_string())?,
        };
        let authority = self.authority.clone();
        let store = self.store.clone();
        let issued = self.issued.clone();
        let cancel = cancel.clone();
        blocking(move || {
            let Checked {
                binding,
                arguments_json,
                root,
            } = checked;
            let arguments =
                serde_json::from_str(arguments_json.get()).map_err(|error| error.to_string())?;
            let mut issued = issued.lock().map_err(|_| "派发授权登记已停止")?;
            issued.retain(|id| !matches!(store.dispatch_is_active(id), Ok(false)));
            if issued.contains(&binding.operation) {
                return Err("本次持久化派发已经领取".into());
            }
            let id = binding.operation.clone();
            // Hold the lease through the actual handler, including a cancelled waiter.
            let permit = Mutex::new(permit);
            let guard = move || {
                let _maintenance_lease = &permit;
                if cancel.is_cancelled() {
                    return Err("调用已取消".into());
                }
                let current = read(&*store, &id)?;
                if current.operation.get() != records.operation.get()
                    || current.snapshot.get() != records.snapshot.get()
                    || current.model_arguments.get() != records.model_arguments.get()
                    || current.authorization.as_deref().map(RawValue::get)
                        != records.authorization.as_deref().map(RawValue::get)
                    || current.approval.as_deref().map(RawValue::get)
                        != records.approval.as_deref().map(RawValue::get)
                    || current.session != records.session
                    || current.intent_watermark != records.intent_watermark
                {
                    return Err(changed());
                }
                Ok(())
            };
            let ticket = authority.issue_with(binding.clone(), Some(Box::new(guard)), root)?;
            issued.insert(binding.operation);
            Ok(AuthorizedCall {
                catalog: binding.catalog,
                tool: binding.tool,
                arguments,
                arguments_json,
                ticket,
            })
        })
        .await
    }
}

fn read(store: &dyn SessionStore, operation: &str) -> Result<DispatchRecords> {
    if store.write_faulted() {
        return Err("运行状态写入失败，已停止派发任务".into());
    }
    if let Some(error) = store.replica_error() {
        return Err(error.to_string());
    }
    store
        .dispatch_records(operation)
        .map_err(|error| error.to_string())?
        .ok_or_else(changed)
}

struct Checked {
    binding: Binding,
    arguments_json: Box<RawValue>,
    root: Option<RootGrant>,
}

fn check(records: &DispatchRecords, operation: Operation) -> Result<Checked> {
    let name: ToolName = decode(&operation.capability)?;
    let frozen = frozen_builtin(&records.snapshot, &records.session, &name.name)?;
    if operation.dispatch_id.is_empty()
        || operation.dispatched_at.is_empty()
        || frozen.snapshot.digest != operation.snapshot_digest
        || canonical(&operation.capability)? != canonical(&frozen.document)?
        || operation.execution.is_some()
    {
        return Err(changed());
    }
    let write_decision = frozen.write_decision();
    let parameters = parse(operation.arguments_json.as_bytes())?;
    let encoded = parameters.encode();
    if !matches!(parameters, Json::Object(_)) || encoded != canonical(&records.model_arguments)? {
        return Err(changed());
    }
    let arguments: Value = serde_json::from_str(&encoded).map_err(|_| changed())?;
    let claims = write_decision.map(|_| frozen.claims(&arguments));
    let task = if write_decision.is_some() {
        frozen
            .task_intent(&encoded)
            .map_err(|error| error.to_string())?
    } else {
        None
    };
    let FrozenBuiltin {
        capability,
        snapshot,
        catalog,
        policy,
        ..
    } = frozen;

    let root = if policy.domain == "files" {
        Some(file_root(
            records,
            &operation,
            &snapshot.authorization_mode,
            &capability,
            &arguments,
        )?)
    } else if let (Some(decision), Some(claims)) = (write_decision, claims) {
        let stored: StoredOperation = decode(&records.operation)?;
        if operation.access.is_some()
            || operation.authorization.is_some()
            || operation.file_root.is_some()
            || stored.policy_version != snapshot.policy_version
            || stored.permission_mode != snapshot.permission_mode
            || stored.decision_source != decision
            || stored.resource_claims != claims
            || stored.claims_digest
                != digest(
                    encode(&stored.resource_claims)
                        .map_err(|_| changed())?
                        .as_bytes(),
                )
            || stored.task != task
        {
            return Err(changed());
        }
        if decision == "human-approval" {
            let approval: Approval = decode(records.approval.as_deref().ok_or_else(changed)?)?;
            if stored.policy != "approval-required"
                || approval.status != "consumed"
                || approval.decision != "approved"
                || !approval.binds(&records.operation)
            {
                return Err(changed());
            }
        } else if stored.policy != decision || !stored.approval_id.is_empty() {
            return Err(changed());
        }
        None
    } else {
        if !policy.direct_read(&capability)
            || snapshot
                .resource_rules
                .as_ref()
                .is_some_and(|rules| !rules.is_empty())
            || operation.access.is_some()
            || operation.authorization.is_some()
            || operation.file_root.is_some()
        {
            return Err(changed());
        }
        None
    };
    let binding = Binding {
        run: operation.run_id,
        operation: operation.id,
        dispatch: operation.dispatch_id,
        tool: capability.name,
        arguments_digest: digest(encoded.as_bytes()),
        snapshot_digest: snapshot.digest,
        catalog,
    };
    Ok(Checked {
        binding,
        arguments_json: RawValue::from_string(encoded).map_err(|error| error.to_string())?,
        root,
    })
}

pub(crate) struct FrozenBuiltin {
    capability: Capability,
    snapshot: Snapshot,
    pub(crate) document: Box<RawValue>,
    pub(crate) catalog: String,
    policy: DescriptorPolicy,
}

impl FrozenBuiltin {
    pub(crate) fn direct_read(&self) -> bool {
        self.policy.direct_read(&self.capability)
            && self
                .snapshot
                .resource_rules
                .as_deref()
                .unwrap_or_default()
                .is_empty()
    }

    pub(crate) fn digest(&self) -> &str {
        &self.snapshot.digest
    }

    pub(crate) fn parameters(&self) -> &RawValue {
        &self.capability.parameters
    }

    pub(crate) fn write_decision(&self) -> Option<&'static str> {
        if (self.capability.name != super::reconciliation::TOOL
            && (self.policy.domain != "website"
                || self.snapshot.authorization_mode != "on-demand"
                || AgentWrite::named(&self.capability.name).is_none()))
            || self.capability.read_only
            || self
                .snapshot
                .resource_rules
                .as_ref()
                .is_some_and(|rules| !rules.is_empty())
        {
            return None;
        }
        match self.snapshot.permission_mode.as_str() {
            "full" => Some("full-authorized"),
            "" | "ask" | "assist" => Some("human-approval"),
            _ => None,
        }
    }

    pub(crate) fn dispatch_kind(&self) -> DispatchKind {
        if self.capability.name == super::reconciliation::TOOL
            || AgentWrite::named(&self.capability.name).is_some_and(AgentWrite::asynchronous)
        {
            DispatchKind::Task
        } else if self.capability.read_only {
            DispatchKind::Read
        } else {
            DispatchKind::Write
        }
    }

    pub(crate) fn task_intent(
        &self,
        arguments: &str,
    ) -> std::result::Result<Option<crate::task_records::Reference>, &'static str> {
        if self.capability.name == super::reconciliation::TOOL {
            let mut reference = super::reconciliation::database_reference(arguments)
                .ok_or("数据库部署缺少固定任务身份")?;
            reference.id.clear();
            return Ok(Some(reference));
        }
        AgentWrite::named(&self.capability.name).map_or(Ok(None), |write| {
            WriteInput::parse(write, arguments).map(|args| args.reference)
        })
    }

    pub(crate) fn claims(&self, arguments: &Value) -> Vec<Claim> {
        let kind = self.policy.resource_type.as_deref().unwrap_or("docker");
        let access = if self.capability.read_only {
            "read"
        } else {
            "write"
        };
        if self.policy.domain == "website" {
            let key = match self.capability.name.as_str() {
                "website_deployments_list" => Some("/"),
                "website_deployment_get"
                | "website_deployment_logs"
                | "website_deployment_cancel" => arguments
                    .get("taskId")
                    .and_then(Value::as_str)
                    .filter(|id| !id.is_empty()),
                _ => None,
            };
            if let Some(key) = key {
                return vec![Claim {
                    kind: "task-control".into(),
                    authority: "website".into(),
                    key: key.into(),
                    access: access.into(),
                    subtree: key == "/",
                }];
            }
        }
        let target = self
            .policy
            .resource_key_argument
            .as_deref()
            .and_then(|argument| arguments.get(argument))
            .and_then(Value::as_str)
            .filter(|value| {
                !value.is_empty()
                    && value.len() <= 4000
                    && value.trim() == *value
                    && !value.contains(['\0', '\r', '\n', '\t'])
            });
        let mut claims = vec![Claim {
            kind: kind.into(),
            authority: "local".into(),
            key: target.map_or_else(|| "/".into(), |value| format!("/{value}")),
            access: access.into(),
            subtree: target.is_none(),
        }];
        if self.policy.domain == "website" {
            claims.insert(
                usize::from(kind < "filesystem"),
                Claim {
                    kind: "filesystem".into(),
                    authority: "local".into(),
                    key: "/".into(),
                    access: access.into(),
                    subtree: true,
                },
            );
        }
        claims
    }
}

pub(crate) fn frozen_builtin(raw: &RawValue, session: &str, name: &str) -> Result<FrozenBuiltin> {
    let mut snapshot: Snapshot = decode(raw)?;
    if snapshot.digest != snapshot_digest(raw)?
        || snapshot.environment.session_id != session
        || !snapshot.grants.as_deref().unwrap_or_default().is_empty()
        || !snapshot
            .environment
            .grants
            .as_deref()
            .unwrap_or_default()
            .is_empty()
    {
        return Err(changed());
    }
    let mut matched = None;
    for tool in snapshot.tools.take().unwrap_or_default() {
        if decode::<ToolName>(&tool)?.name == name && matched.replace(tool).is_some() {
            return Err(changed());
        }
    }
    let document = matched.ok_or_else(changed)?;
    let capability: Capability = decode(&document)?;
    if capability.source != "builtin" || !capability.reference.id.is_empty() {
        return Err(changed());
    }
    let (catalog, descriptor) = builtin_descriptor(name, &capability.catalog_digest)
        .ok_or("工具版本缺少匹配的已迁移处理器")?;
    let descriptor: Descriptor = decode(&descriptor)?;
    let policy: DescriptorPolicy = decode(&descriptor.metadata)?;
    if capability.description != descriptor.description
        || canonical(&capability.parameters)? != canonical(&descriptor.parameters)?
        || canonical(&capability.metadata)? != canonical(&descriptor.metadata)?
        || capability.read_only != policy.read_only
    {
        return Err(changed());
    }
    Ok(FrozenBuiltin {
        capability,
        snapshot,
        document,
        catalog,
        policy,
    })
}

/// During migration, a saved Run is eligible only when its entire fixed directory can run.
pub(crate) fn runnable_chat_digest(raw: &RawValue, session: &str) -> Option<String> {
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Extensions {
        skill_summaries: Option<Vec<Box<RawValue>>>,
        materials: Option<Vec<Box<RawValue>>>,
    }
    let snapshot: Snapshot = decode(raw).ok()?;
    let extensions: Extensions = decode(raw).ok()?;
    if snapshot.environment.session_id != session
        || snapshot.digest != snapshot_digest(raw).ok()?
        || snapshot.digest.is_empty()
        || snapshot.grants.is_some_and(|list| !list.is_empty())
        || snapshot
            .environment
            .grants
            .is_some_and(|list| !list.is_empty())
        || snapshot.resource_rules.is_some_and(|list| !list.is_empty())
        || extensions
            .skill_summaries
            .is_some_and(|list| !list.is_empty())
        || extensions.materials.is_some_and(|list| !list.is_empty())
    {
        return None;
    }
    let mut names = HashSet::new();
    for tool in snapshot.tools.unwrap_or_default() {
        let name = decode::<ToolName>(&tool).ok()?.name;
        let supported = if name == SEARCH_NAME {
            matches_descriptor(&tool) && decode::<SearchSnapshot>(raw).ok()?.search_ready()
        } else if let Some(local) = LocalTool::named(&name) {
            local.matches_descriptor(&tool)
        } else {
            let frozen = frozen_builtin(raw, session, &name).ok()?;
            frozen.direct_read() || frozen.write_decision().is_some()
        };
        if !supported || !names.insert(name) {
            return None;
        }
    }
    Some(snapshot.digest)
}

pub(crate) fn frozen_tool_search(raw: &RawValue, session: &str) -> Result<Box<RawValue>> {
    if runnable_chat_digest(raw, session).is_none() {
        return Err(changed());
    }
    decode::<Snapshot>(raw)?
        .tools
        .unwrap_or_default()
        .into_iter()
        .find(|tool| matches_descriptor(tool))
        .ok_or_else(changed)
}

pub(crate) fn frozen_local_tool(raw: &RawValue, session: &str, tool: LocalTool) -> bool {
    runnable_chat_digest(raw, session).is_some()
        && decode::<Snapshot>(raw).is_ok_and(|snapshot| {
            snapshot
                .tools
                .unwrap_or_default()
                .iter()
                .any(|raw| tool.matches_descriptor(raw))
        })
}

fn file_root(
    records: &DispatchRecords,
    operation: &Operation,
    mode: &str,
    capability: &Capability,
    arguments: &Value,
) -> Result<RootGrant> {
    let access = operation.access.as_ref().ok_or_else(changed)?;
    let decision = operation.authorization.as_ref().ok_or_else(changed)?;
    let identity: FileIdentity = decode(operation.file_root.as_deref().ok_or_else(changed)?)?;
    let directories: Vec<Directory> = decode(access.directories.as_deref().ok_or_else(changed)?)?;
    let required = if capability.read_only { "ro" } else { "rw" };
    if mode != "on-demand"
        || access.kind != "file"
        || access.revision < 1
        || access.scope_key.is_empty()
        || decision.id != operation.id
        || decision.digest != access.digest
        || decision.created_at.is_empty()
        || access_digest(operation, access)? != access.digest
        || arguments.get("root").and_then(Value::as_str) != Some(identity.path.as_str())
        || identity.writable == capability.read_only
        || directories
            != [Directory {
                path: identity.path.clone(),
                access: required.into(),
            }]
    {
        return Err(changed());
    }
    match decision.decision.as_str() {
        "once" if decision.session_authorization_id.is_empty() => (),
        "session" if access.session_allowed && !decision.session_authorization_id.is_empty() => {
            let a: SessionAuthorization =
                decode(records.authorization.as_deref().ok_or_else(changed)?)?;
            if a.id != decision.session_authorization_id
                || a.status != "active"
                || !a.revoked_at.is_empty()
                || a.session_id != records.session
                || a.tool != capability.name
                || a.access.scope_key != access.scope_key
                || a.access.kind != access.kind
                || a.access.directories.as_deref().map(canonical).transpose()?
                    != access.directories.as_deref().map(canonical).transpose()?
            {
                return Err(changed());
            }
        }
        _ => return Err(changed()),
    }
    RootGrant::from_persisted(
        identity.path,
        identity.writable,
        identity.device,
        identity.inode,
    )
}

fn access_digest(operation: &Operation, access: &Access) -> Result<String> {
    // Go hashes a struct with these exported names and projects Access with Digest cleared.
    #[derive(Serialize)]
    #[serde(rename_all = "PascalCase")]
    struct Bound<'a> {
        #[serde(rename = "ID")]
        id: &'a str,
        #[serde(rename = "RunID")]
        run_id: &'a str,
        arguments: &'a str,
        snapshot: &'a str,
        capability: &'a RawValue,
        execution: Option<&'a RawValue>,
        file_root: Option<&'a RawValue>,
        access: Access,
    }
    let bound = Bound {
        id: &operation.id,
        run_id: &operation.run_id,
        arguments: &operation.arguments_json,
        snapshot: &operation.snapshot_digest,
        capability: &operation.capability,
        execution: operation.execution.as_deref(),
        file_root: operation.file_root.as_deref(),
        access: Access {
            digest: String::new(),
            ..access.clone()
        },
    };
    let raw = serde_json::to_string(&bound).map_err(|error| error.to_string())?;
    Ok(digest(compact_json_for_go(&raw).as_bytes()))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Operation {
    id: String,
    run_id: String,
    dispatch_id: String,
    dispatched_at: String,
    snapshot_digest: String,
    arguments_json: String,
    capability: Box<RawValue>,
    access: Option<Access>,
    authorization: Option<Decision>,
    file_root: Option<Box<RawValue>>,
    execution: Option<Box<RawValue>>,
}

#[derive(Deserialize)]
struct ToolName {
    name: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Capability {
    name: String,
    description: String,
    parameters: Box<RawValue>,
    metadata: Box<RawValue>,
    source: String,
    #[serde(rename = "ref")]
    reference: Reference,
    catalog_digest: String,
    read_only: bool,
}

#[derive(Deserialize)]
struct Reference {
    id: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Snapshot {
    digest: String,
    environment: Environment,
    tools: Option<Vec<Box<RawValue>>>,
    grants: Option<Vec<Box<RawValue>>>,
    resource_rules: Option<Vec<Box<RawValue>>>,
    #[serde(default)]
    authorization_mode: String,
    #[serde(default)]
    permission_mode: String,
    #[serde(default)]
    policy_version: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Environment {
    session_id: String,
    grants: Option<Vec<Box<RawValue>>>,
}

#[derive(Deserialize)]
struct Descriptor {
    description: String,
    parameters: Box<RawValue>,
    metadata: Box<RawValue>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct DescriptorPolicy {
    domain: String,
    exposure: String,
    read_only: bool,
    resource_type: Option<String>,
    resource_key_argument: Option<String>,
}

impl DescriptorPolicy {
    fn direct_read(&self, capability: &Capability) -> bool {
        self.read_only
            && capability.read_only
            && self.exposure == "agent"
            && matches!(
                (self.domain.as_str(), capability.name.as_str()),
                (
                    "platform",
                    "platform_sample" | "platform_memory" | "platform_metrics"
                ) | (
                    "docker",
                    "docker_containers_list"
                        | "docker_images_list"
                        | "docker_context_view"
                        | "docker_policy_view"
                        | "docker_self_container"
                        | "docker_networks_list"
                        | "docker_volumes_list"
                        | "docker_host_capacity"
                        | "docker_container_stats"
                        | "docker_container_inspect"
                        | "docker_container_logs"
                        | "docker_image_inspect"
                        | "docker_registry_list"
                        | "docker_registry_probe"
                        | "registry_host_check"
                        | "docker_image_search"
                        | "docker_image_tags"
                ) | (
                    "security",
                    "security_snapshot" | "security_users" | "security_login_records"
                ) | (
                    "website",
                    "website_list"
                        | "caddy_config_current"
                        | "website_runtimes"
                        | "website_source_get"
                        | "website_source_analysis"
                        | "website_deployments_list"
                        | "website_deployment_get"
                        | "website_deployment_logs"
                        | "website_logs"
                ) | (
                    "database",
                    "database_instances"
                        | "database_list"
                        | "database_metadata"
                        | "database_metrics"
                        | "database_discover"
                        | "database_task_status"
                        | "database_task_logs"
                )
            )
    }
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct Access {
    revision: i64,
    digest: String,
    scope_key: String,
    kind: String,
    directories: Option<Box<RawValue>>,
    network: Option<Box<RawValue>>,
    private_cidrs: Option<Box<RawValue>>,
    resources: Option<Box<RawValue>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    runtime: Option<Box<RawValue>>,
    session_allowed: bool,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    reason: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Decision {
    id: String,
    digest: String,
    decision: String,
    #[serde(default)]
    session_authorization_id: String,
    created_at: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct SessionAuthorization {
    id: String,
    session_id: String,
    status: String,
    #[serde(default)]
    revoked_at: String,
    tool: String,
    access: Access,
}

#[derive(Deserialize)]
struct FileIdentity {
    path: String,
    writable: bool,
    device: u64,
    inode: u64,
}

#[derive(Deserialize, PartialEq)]
struct Directory {
    path: String,
    access: String,
}

fn decode<T: serde::de::DeserializeOwned>(raw: &RawValue) -> Result<T> {
    serde_json::from_str(raw.get()).map_err(|_| changed())
}

fn canonical(raw: &RawValue) -> Result<String> {
    parse(raw.get().as_bytes()).map(|value| value.encode())
}

pub(crate) fn snapshot_digest(raw: &RawValue) -> Result<String> {
    let mut document = String::from("{");
    for (index, (key, value)) in raw_members(raw.get().as_bytes())?.into_iter().enumerate() {
        if index > 0 {
            document.push(',');
        }
        document.push_str(&quote(&key));
        document.push(':');
        if key == "digest" {
            document.push_str("\"\"");
        } else {
            document.push_str(value.get());
        }
    }
    document.push('}');
    Ok(digest(compact_json_for_go(&document).as_bytes()))
}

fn changed() -> String {
    "派发操作与持久化授权不符".into()
}

async fn blocking<T: Send + 'static>(
    action: impl FnOnce() -> Result<T> + Send + 'static,
) -> Result<T> {
    tokio::task::spawn_blocking(action)
        .await
        .map_err(|_| "工具授权检查异常退出")?
}
