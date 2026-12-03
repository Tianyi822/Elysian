use super::{
    batch::pool::DispatchGate,
    chat_context::catalog::{SEARCH_NAME, Snapshot as SearchSnapshot, matches_descriptor},
    file_operations::{self, Arguments as FileArguments, ConfiguredGrant, Directory},
    sessionstore::{CommitReceipt, DispatchRecords, SessionStore},
    skill_script,
    state::{
        chat::{RevisionRef, encode},
        local_tool::LocalTool,
        tool_execution::{Access, Approval, Claim, DispatchKind, Operation as StoredOperation},
    },
};
use crate::{
    execution_config::{self, Record},
    files::RootGrant,
    tools::{Authority, Binding, Ticket, builtin_descriptor, digest, legacy_file_descriptor},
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
    collections::{BTreeMap, HashSet},
    io,
    sync::{Arc, Mutex},
};
use tokio_util::sync::CancellationToken;

#[derive(Clone)]
pub struct DispatchAuthorizer {
    store: Arc<dyn SessionStore>,
    admit: DispatchGate,
    authority: Authority,
    issued: Arc<Mutex<HashSet<(String, String)>>>,
    execution_config: Option<Arc<crate::execution_config::Store>>,
    configured_roots: Arc<BTreeMap<String, RootGrant>>,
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
            execution_config: None,
            configured_roots: Arc::default(),
        }
    }

    pub(super) fn set_execution_config(
        &mut self,
        config: Option<Arc<crate::execution_config::Store>>,
    ) {
        self.execution_config = config;
    }

    pub(super) fn capture_configured_roots(&mut self) {
        let Some(config) = &self.execution_config else {
            return;
        };
        let Ok(roots) = config.configured_file_roots() else {
            return;
        };
        self.configured_roots = Arc::new(
            roots
                .into_iter()
                .filter_map(|(path, writable)| {
                    let root = RootGrant::configured(path.clone(), writable).ok()?;
                    Some((path, root))
                })
                .collect(),
        );
    }

    pub(super) fn verify_configured_grants(&self, raw: &RawValue) -> Result<()> {
        let snapshot: Snapshot = decode(raw)?;
        let grants = snapshot.configured_grants().ok_or_else(changed)?;
        if grants.is_empty() {
            return Ok(());
        }
        self.execution_config
            .as_ref()
            .ok_or("执行授权配置不可用")?
            .check_frozen_grants(
                grants
                    .iter()
                    .map(|grant| (grant.id.as_str(), grant.revision)),
            )
            .map_err(|error| error.message.into())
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
        let authorizer = self.clone();
        let (records, checked) = blocking(move || {
            let op: Operation = decode(&operation)?;
            let current = read(&*store, &op.id)?;
            if current.operation.get() != operation.get()
                || !(current.intent_watermark..=current.watermark).contains(&receipt.watermark)
            {
                return Err(changed());
            }
            authorizer.verify_configured_grants(&current.snapshot)?;
            let checked = check(&current, op, &authorizer.configured_roots)?;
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
        let authorizer = self.clone();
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
            issued.retain(|(operation, dispatch)| {
                !matches!(store.dispatch_is_active(operation, dispatch), Ok(false))
            });
            let dispatch = (binding.operation.clone(), binding.dispatch.clone());
            if issued.contains(&dispatch) {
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
                authorizer.verify_configured_grants(&current.snapshot)
            };
            let ticket = authority.issue_with(binding.clone(), Some(Box::new(guard)), root)?;
            issued.insert(dispatch);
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

fn check(
    records: &DispatchRecords,
    operation: Operation,
    configured_roots: &BTreeMap<String, RootGrant>,
) -> Result<Checked> {
    let name: ToolName = decode(&operation.capability)?;
    if let Some(frozen) = frozen_mcp(&records.snapshot, &records.session, &name.name) {
        return check_mcp(records, operation, frozen);
    }
    if let Some(frozen) = frozen_script(&records.snapshot, &records.session, &name.name) {
        let stored: StoredOperation = decode(&records.operation)?;
        let approval: Option<Approval> = records.approval.as_deref().map(decode).transpose()?;
        let arguments = canonical(&records.model_arguments)?;
        if operation.dispatch_id.is_empty()
            || operation.dispatched_at.is_empty()
            || operation.arguments_json != arguments
            || frozen.on_demand()
                && stored
                    .preparation
                    .as_ref()
                    .is_none_or(|prep| prep.state != "ready")
            || !frozen.authorized(&stored)
            || !frozen.approved(&stored, approval.as_ref())
            || approval.as_ref().is_some_and(|approval| {
                approval.status != "consumed"
                    || approval.decision != "approved"
                    || !approval.binds(&records.operation)
            })
        {
            return Err(changed());
        }
        let catalog = digest(frozen.document.get().as_bytes());
        return Ok(Checked {
            binding: Binding {
                run: operation.run_id,
                operation: operation.id,
                dispatch: operation.dispatch_id,
                tool: name.name,
                arguments_digest: digest(arguments.as_bytes()),
                snapshot_digest: frozen.digest,
                catalog,
            },
            arguments_json: RawValue::from_string(arguments).map_err(|error| error.to_string())?,
            root: None,
        });
    }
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
    let checked_file = if frozen.policy.domain == "files" {
        let stored: StoredOperation = decode(&records.operation)?;
        let decision = frozen.file_decision().ok_or_else(changed)?;
        if !frozen.checks_file(&stored) || stored.task.is_some() {
            return Err(changed());
        }
        if stored.approval_id.is_empty() {
            let expected = if !frozen.file_on_demand() && decision != "human-approval" {
                decision
            } else if decision == "human-approval"
                && stored
                    .authorization
                    .as_ref()
                    .is_some_and(|a| a.decision == "session")
            {
                "session-authorization"
            } else if decision != "human-approval"
                && stored
                    .authorization
                    .as_ref()
                    .is_some_and(|a| a.decision == "once")
            {
                decision
            } else {
                return Err(changed());
            };
            if stored.decision_source != expected || stored.policy != expected {
                return Err(changed());
            }
        } else {
            let approval: Approval = decode(records.approval.as_deref().ok_or_else(changed)?)?;
            if decision != "human-approval"
                || stored.decision_source != decision
                || stored.policy != "approval-required"
                || approval.status != "consumed"
                || approval.decision != "approved"
                || !approval.binds(&records.operation)
            {
                return Err(changed());
            }
        }
        let root = if frozen.file_on_demand() {
            file_root(records, &stored, &frozen.capability, &arguments)?
        } else {
            configured_roots
                .get(arguments["root"].as_str().ok_or_else(changed)?)
                .filter(|grant| frozen.capability.read_only || grant.identity().1)
                .cloned()
                .ok_or("业务目录尚未授权")?
        };
        Some(root)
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

    let root = if checked_file.is_some() {
        checked_file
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

fn check_mcp(
    records: &DispatchRecords,
    operation: Operation,
    frozen: FrozenMcp,
) -> Result<Checked> {
    let stored: StoredOperation = decode(&records.operation)?;
    let approval: Option<Approval> = records.approval.as_deref().map(decode).transpose()?;
    let demand = frozen.snapshot.authorization_mode == "on-demand";
    let decision = if demand
        && (stored.runtime_reapproval()
            || stored
                .access
                .as_ref()
                .is_some_and(|access| access.session_allowed))
    {
        if stored.decision_source == "session-authorization" {
            "session-authorization"
        } else {
            "human-approval"
        }
    } else {
        frozen.decision.unwrap_or("trusted-read-only")
    };
    let approved = if decision == "human-approval" {
        stored.policy == "approval-required"
            && approval.as_ref().is_some_and(|approval| {
                approval.status == "consumed"
                    && approval.decision == "approved"
                    && approval.binds(&records.operation)
            })
    } else {
        stored.policy == decision && stored.approval_id.is_empty() && approval.is_none()
    };
    if demand {
        check_mcp_access(
            &records.session,
            records.authorization.as_deref(),
            &stored,
            &frozen,
            approval.as_ref(),
        )?;
    } else if operation.access.is_some() || operation.authorization.is_some() {
        return Err(changed());
    }
    let arguments = parse(operation.arguments_json.as_bytes())?;
    let encoded = arguments.encode();
    if !approved
        || stored.decision_source != decision
        || stored.permission_mode != frozen.snapshot.permission_mode
        || stored.policy_version != frozen.snapshot.policy_version
        || operation.dispatch_id.is_empty()
        || operation.dispatched_at.is_empty()
        || operation.snapshot_digest != frozen.snapshot.digest
        || canonical(&operation.capability)? != canonical(&frozen.document)?
        || operation.file_root.is_some()
        || !frozen.matches_operation(&stored)
        || !matches!(arguments, Json::Object(_))
        || encoded != canonical(&records.model_arguments)?
    {
        return Err(changed());
    }
    let arguments_json = RawValue::from_string(encoded).map_err(|error| error.to_string())?;
    frozen
        .tool
        .check_arguments(&arguments_json)
        .map_err(|()| changed())?;
    Ok(Checked {
        binding: Binding {
            run: operation.run_id,
            operation: operation.id,
            dispatch: operation.dispatch_id,
            tool: frozen.tool.name,
            arguments_digest: digest(arguments_json.get().as_bytes()),
            snapshot_digest: frozen.snapshot.digest,
            catalog: frozen.tool.catalog_digest,
        },
        arguments_json,
        root: None,
    })
}

pub(crate) fn check_mcp_access(
    session: &str,
    authorization: Option<&RawValue>,
    operation: &StoredOperation,
    frozen: &FrozenMcp,
    approval: Option<&Approval>,
) -> Result<()> {
    let access = operation.access.as_ref().ok_or_else(changed)?;
    let authority = operation.authorization.as_ref().ok_or_else(changed)?;
    let container =
        super::mcp_tool::ContainerAccess::from_operation(operation).map_err(|_| changed())?;
    let profile = container
        .as_ref()
        .map(|container| container.environment.profile.clone());
    let empty =
        |array: Option<&RawValue>| array.is_some_and(|raw| canonical(raw).as_deref() == Ok("[]"));
    if access.kind != "mcp"
        || access.revision < 1
        || access.session_allowed != (frozen.snapshot.policy_version != "permission-modes/v2")
        || container.is_none()
            && [&access.directories, &access.network, &access.private_cidrs]
                .into_iter()
                .any(|value| !empty(value.as_deref()))
        || !empty(access.resources.as_deref())
        || frozen
            .tool
            .access_scope_key(&operation.arguments_json, access, profile.clone())
            .ok()
            .as_deref()
            != Some(access.scope_key.as_str())
        || mcp_access_digest(operation, access)? != access.digest
        || authority.id != operation.id
        || authority.digest != access.digest
        || authority.created_at.is_empty()
    {
        return Err(changed());
    }
    if let Some(approval) = approval {
        let confirmed = approval.access.as_ref().ok_or_else(changed)?;
        let input = approval.access_decision.as_ref().ok_or_else(changed)?;
        if confirmed.digest != access.digest
            || mcp_access_digest(operation, confirmed)? != access.digest
            || input.expected_revision != access.revision
            || input.expected_digest != access.digest
            || input.decision != authority.decision
            || !super::state::valid_request_id(&input.request_id)
        {
            return Err(changed());
        }
    }
    match authority.decision.as_str() {
        "once"
            if authority.session_authorization_id.is_empty()
                && operation.decision_source != "session-authorization" =>
        {
            Ok(())
        }
        "session" if access.session_allowed => {
            let saved: SessionAuthorization = decode(authorization.ok_or_else(changed)?)?;
            let allowed_profile = match (&profile, &saved.execution_profile) {
                (None, None) => true,
                (Some(required), Some(saved)) => required.timeout_seconds <= saved.timeout_seconds,
                _ => false,
            };
            let requires_download =
                container.is_some_and(|container| container.environment.requires_download);
            let download_allowed = saved.access.runtime.as_deref().and_then(|runtime| {
                decode::<Value>(runtime)
                    .ok()
                    .and_then(|value| value["requiresDownload"].as_bool())
            }) == Some(true);
            if !authority.session_authorization_id.is_empty()
                && saved.id == authority.session_authorization_id
                && saved.status == "active"
                && saved.revoked_at.is_empty()
                && saved.session_id == session
                && saved.tool == frozen.tool.name
                && saved.access.kind == access.kind
                && saved.access.scope_key == access.scope_key
                && allowed_profile
                && (!requires_download || download_allowed)
                && frozen
                    .tool
                    .access_scope_key(
                        &operation.arguments_json,
                        &saved.access,
                        saved.execution_profile,
                    )
                    .ok()
                    .as_deref()
                    == Some(access.scope_key.as_str())
            {
                Ok(())
            } else {
                Err(changed())
            }
        }
        _ => Err(changed()),
    }
}

pub(crate) struct FrozenBuiltin {
    capability: Capability,
    snapshot: Snapshot,
    pub(crate) document: Box<RawValue>,
    pub(crate) catalog: String,
    policy: DescriptorPolicy,
}

impl FrozenBuiltin {
    pub(crate) fn supports_read_retry(&self) -> bool {
        self.dispatch_kind() == DispatchKind::Read
            && matches!(
                self.snapshot.recovery_policy.as_str(),
                "evidence-recovery/v1" | "evidence-recovery/v2"
            )
    }

    pub(crate) fn can_dispatch(&self) -> bool {
        self.direct_read() || self.write_decision().is_some() || self.file_decision().is_some()
    }

    pub(crate) fn file_decision(&self) -> Option<&'static str> {
        if self.policy.domain != "files"
            || !matches!(self.snapshot.authorization_mode.as_str(), "" | "on-demand")
            || self.policy.exposure != "agent"
        {
            return None;
        }
        if self.file_on_demand() && self.snapshot.policy_version != "permission-modes/v2" {
            return matches!(
                self.snapshot.permission_mode.as_str(),
                "" | "ask" | "assist" | "full"
            )
            .then_some("human-approval");
        }
        if self.capability.read_only {
            return Some("trusted-read-only");
        }
        match self.snapshot.permission_mode.as_str() {
            "" | "ask" | "assist" => Some("human-approval"),
            "full" => Some("full-authorized"),
            _ => None,
        }
    }

    pub(crate) fn file_on_demand(&self) -> bool {
        self.snapshot.authorization_mode == "on-demand"
    }

    pub(crate) fn file_scope(&self, args: &FileArguments) -> bool {
        if self.file_on_demand() {
            args.within_root()
        } else {
            self.snapshot
                .configured_grants()
                .is_some_and(|grants| args.scoped(grants, !self.capability.read_only))
        }
    }

    pub(crate) fn checks_file(&self, operation: &StoredOperation) -> bool {
        self.file_decision().is_some()
            && operation.snapshot_digest == self.snapshot.digest
            && canonical(&operation.capability)
                .is_ok_and(|value| canonical(&self.document).as_ref() == Ok(&value))
            && operation.policy_version == self.snapshot.policy_version
            && operation.permission_mode == self.snapshot.permission_mode
            && (self.file_on_demand()
                || (operation.access.is_none()
                    && operation.authorization.is_none()
                    && operation.file_root.is_none()))
            && serde_json::from_str(&operation.arguments_json)
                .is_ok_and(|args| self.file_scope(&args))
            && RawValue::from_string(operation.arguments_json.clone())
                .is_ok_and(|args| super::schema::check(self.parameters(), &args).is_ok())
            && serde_json::from_str(&operation.arguments_json).is_ok_and(|args| {
                operation.resource_claims == self.claims(&args)
                    && encode(&operation.resource_claims)
                        .is_ok_and(|value| digest(value.as_bytes()) == operation.claims_digest)
            })
    }

    pub(crate) fn direct_read(&self) -> bool {
        self.policy.direct_read(&self.capability)
    }

    pub(crate) fn digest(&self) -> &str {
        &self.snapshot.digest
    }

    pub(crate) fn parameters(&self) -> &RawValue {
        &self.capability.parameters
    }

    pub(crate) fn write_decision(&self) -> Option<&'static str> {
        if self.policy.domain == "files" {
            return (!self.capability.read_only)
                .then(|| self.file_decision())
                .flatten();
        }
        let enabled = self.capability.name == super::reconciliation::TOOL
            || (self.snapshot.authorization_mode == "on-demand"
                && ((self.policy.domain == "website"
                    && AgentWrite::named(&self.capability.name).is_some())
                    || (self.policy.domain == "container-app"
                        && crate::tools::container_apps::write_tool(&self.capability.name))))
            || (matches!(self.snapshot.authorization_mode.as_str(), "" | "on-demand")
                && self.policy.domain == "docker"
                && (crate::tools::docker::lifecycle::write_tool(&self.capability.name)
                    || crate::tools::docker::images::write_tool(&self.capability.name)))
            || (self.policy.domain == "database"
                && crate::tools::retired_database_write(&self.capability.name))
            || (self.policy.domain == "firewall"
                && crate::tools::firewall_write(&self.capability.name));
        if !enabled || self.capability.read_only {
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
            || crate::tools::container_apps::asynchronous(&self.capability.name)
            || crate::tools::docker::images::asynchronous(&self.capability.name)
            || crate::tools::docker::lifecycle::asynchronous(
                &self.capability.name,
                &self.policy.version,
            )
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
        if crate::tools::container_apps::asynchronous(&self.capability.name) {
            return crate::tools::container_apps::task_intent(&self.capability.name, arguments)
                .map(Some);
        }
        if crate::tools::docker::images::asynchronous(&self.capability.name) {
            return crate::tools::docker::images::task_intent(&self.capability.name, arguments)
                .map(Some);
        }
        if crate::tools::docker::lifecycle::asynchronous(
            &self.capability.name,
            &self.policy.version,
        ) {
            let mut reference = crate::tools::docker::lifecycle::operation_reference(
                &self.capability.name,
                &self.policy.version,
                arguments,
            )?;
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
        if self.capability.name == "build_cancel"
            && let Some(id) = arguments["task"].as_str()
            && crate::container_apps::valid_build_id(id)
        {
            return vec![Claim {
                kind: "task-control".into(),
                authority: crate::container_apps::TOOL_DOMAIN.into(),
                key: id.into(),
                access: access.into(),
                subtree: false,
            }];
        }
        if crate::tools::docker::images::task_lookup(&self.capability.name)
            && let Some(id) = arguments["taskId"]
                .as_str()
                .filter(|id| crate::task_records::hex_id(id))
        {
            return vec![Claim {
                kind: "task-control".into(),
                authority: crate::docker::image_tasks::DOMAIN.into(),
                key: id.into(),
                access: access.into(),
                subtree: false,
            }];
        }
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
            key: target.map_or_else(
                || "/".into(),
                |value| {
                    if kind == "filesystem" && value.starts_with('/') {
                        value.into()
                    } else {
                        format!("/{value}")
                    }
                },
            ),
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
        || snapshot.configured_grants().is_none()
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
        .or_else(|| {
            (snapshot.authorization_mode.is_empty())
                .then(|| {
                    legacy_file_descriptor(name, &capability.parameters, &capability.catalog_digest)
                })
                .flatten()
        })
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
    let mut snapshot: Snapshot = decode(raw).ok()?;
    if snapshot.environment.session_id != session
        || snapshot.digest != snapshot_digest(raw).ok()?
        || snapshot.digest.is_empty()
        || snapshot.configured_grants().is_none()
        || super::resource_rules::frozen(raw).is_err()
    {
        return None;
    }
    let mut names = HashSet::new();
    let tools = snapshot.tools.take().unwrap_or_default();
    for tool in &tools {
        let name = decode::<ToolName>(tool).ok()?.name;
        let supported = if name == SEARCH_NAME {
            matches_descriptor(tool) && decode::<SearchSnapshot>(raw).ok()?.search_ready()
        } else if let Some(local) = LocalTool::named(&name) {
            local.matches_descriptor(tool)
        } else if super::skill_loading::owns_name(&name) {
            super::skill_loading::frozen(raw, tool).is_some()
        } else if skill_script::Tool::owns(&name) {
            snapshot.script_tool(raw, tool).is_some()
        } else if let Some(workspace) = super::workspace::tool::Tool::named(&name) {
            workspace.matches(tool) && workspace.decision(&snapshot.permission_mode).is_some()
        } else if super::mcp_tool::Tool::owns_name(&name) {
            mcp_in_snapshot(&snapshot, tool, false).is_some()
        } else {
            let frozen = frozen_builtin(raw, session, &name).ok()?;
            frozen.can_dispatch()
        };
        if !supported || !names.insert(name) {
            return None;
        }
    }
    for material in snapshot.materials.as_deref().unwrap_or_default() {
        let (tool, _) = mcp_in_snapshot(&snapshot, material, true)?;
        if !names.insert(tool.name) {
            return None;
        }
    }
    Some(snapshot.digest)
}

pub(crate) struct FrozenMcp {
    pub(crate) document: Box<RawValue>,
    pub(crate) tool: super::mcp_tool::Tool,
    snapshot: Snapshot,
    rules: Vec<super::resource_rules::Rule>,
    legacy_grants: Vec<execution_config::Grant>,
    pub(crate) decision: Option<&'static str>,
}

impl FrozenMcp {
    pub(crate) fn digest(&self) -> &str {
        &self.snapshot.digest
    }

    pub(crate) fn on_demand(&self) -> bool {
        self.snapshot.authorization_mode == "on-demand"
    }

    pub(crate) fn claims(
        &self,
        arguments: &str,
        container: Option<(&super::mcp_tool::ContainerAccess, &str)>,
    ) -> io::Result<(Vec<Claim>, Vec<super::state::chat::RevisionRef>)> {
        let complete = container.is_some_and(|(c, _)| c.network.endpoints().is_empty());
        let base = if let Some((container, operation)) = container {
            if !complete && self.rules.is_empty() {
                vec![super::resource_rules::global()]
            } else {
                container.claims(operation)
            }
        } else if self.rules.is_empty() {
            self.tool.claims()
        } else {
            Vec::new()
        };
        super::resource_rules::claims(&self.rules, &self.document, arguments, base, complete)
    }

    pub(crate) fn fixed_plan(
        &self,
        spec: crate::mcp::LegacyStdio,
    ) -> Option<super::mcp_tool::LegacyPlan> {
        if !self.snapshot.authorization_mode.is_empty() {
            return None;
        }
        let grant = match &spec.grant {
            Some((id, revision)) => Some(
                self.legacy_grants
                    .iter()
                    .find(|grant| grant.enabled() && grant.key() == (id.as_str(), *revision))?
                    .clone(),
            ),
            None => None,
        };
        Some(super::mcp_tool::LegacyPlan::new(spec, grant))
    }

    pub(crate) fn fixed_claims(
        &self,
        args: &str,
        id: &str,
        plan: &super::mcp_tool::LegacyPlan,
    ) -> io::Result<(Vec<Claim>, Vec<super::state::chat::RevisionRef>)> {
        let (base, offline) = plan.claims(id)?;
        // The whole network Grant applies to the process, regardless of rule mappings.
        let (claims, refs) =
            super::resource_rules::claims(&self.rules, &self.document, args, base, true)?;
        Ok((
            if offline {
                claims
            } else {
                vec![super::resource_rules::global()]
            },
            refs,
        ))
    }

    pub(crate) fn matches_operation(&self, operation: &StoredOperation) -> bool {
        if !self.on_demand()
            && let Some(raw) = &operation.execution
        {
            let Ok(plan) = super::mcp_tool::LegacyPlan::read(raw) else {
                return false;
            };
            return self.snapshot.authorization_mode.is_empty()
                && operation.access.is_none()
                && operation.authorization.is_none()
                && operation.preparation.is_none()
                && plan
                    .grant()
                    .is_none_or(|grant| self.legacy_grants.contains(grant))
                && operation.task.is_none()
                && self
                    .fixed_claims(&operation.arguments_json, &operation.id, &plan)
                    .is_ok_and(|(claims, rules)| matches_claims(operation, &claims, &rules));
        }
        let container = if operation.execution.is_some() {
            let Ok(Some(container)) = super::mcp_tool::ContainerAccess::from_operation(operation)
            else {
                return false;
            };
            Some(container)
        } else {
            None
        };
        operation.task.is_none()
            && self
                .claims(
                    &operation.arguments_json,
                    container.as_ref().map(|c| (c, operation.id.as_str())),
                )
                .is_ok_and(|(claims, rules)| matches_claims(operation, &claims, &rules))
    }
}

fn matches_claims(
    operation: &StoredOperation,
    claims: &[Claim],
    rules: &[super::state::chat::RevisionRef],
) -> bool {
    operation.resource_claims == claims
        && operation.resource_rules == rules
        && encode(&operation.resource_claims)
            .is_ok_and(|raw| digest(raw.as_bytes()) == operation.claims_digest)
}

pub(crate) fn frozen_mcp(raw: &RawValue, session: &str, name: &str) -> Option<FrozenMcp> {
    if !super::mcp_tool::Tool::owns_name(name) {
        return None;
    }
    runnable_chat_digest(raw, session)?;
    let mut snapshot: Snapshot = decode(raw).ok()?;
    let material = name.starts_with("prompt_");
    let documents = if material {
        &mut snapshot.materials
    } else {
        &mut snapshot.tools
    };
    let document = documents
        .take()?
        .into_iter()
        .find(|tool| decode::<ToolName>(tool).is_ok_and(|tool| tool.name == name))?;
    let (tool, decision) = mcp_in_snapshot(&snapshot, &document, material)?;
    #[derive(Deserialize)]
    struct Grants {
        grants: Option<Vec<execution_config::Grant>>,
    }
    let legacy_grants = if snapshot.authorization_mode.is_empty() {
        snapshot.configured_grants()?;
        decode::<Grants>(raw).ok()?.grants.unwrap_or_default()
    } else {
        Vec::new()
    };
    Some(FrozenMcp {
        document,
        tool,
        snapshot,
        rules: super::resource_rules::frozen(raw).ok()?,
        legacy_grants,
        decision,
    })
}

fn mcp_in_snapshot(
    snapshot: &Snapshot,
    document: &RawValue,
    material: bool,
) -> Option<(super::mcp_tool::Tool, Option<&'static str>)> {
    use super::mcp_tool::Kind;
    let tool = super::mcp_tool::Tool::frozen(document)?;
    let automatic = snapshot.automatic.as_ref().is_some_and(|automatic| {
        automatic.source == "enabled" && automatic.servers.contains(&tool.reference)
    });
    let manual = snapshot
        .environment
        .servers
        .as_ref()
        .is_some_and(|refs| refs.contains(&tool.reference));
    if (tool.kind == Kind::Prompt) != material
        || match tool.kind {
            Kind::Tool => !automatic && !manual,
            Kind::Resource => {
                !manual
                    || !snapshot
                        .environment
                        .resources
                        .as_ref()
                        .is_some_and(|resources| {
                            resources.iter().any(|r| {
                                r.server_id == tool.reference.id && r.uri == tool.original_name
                            })
                        })
            }
            Kind::Prompt => !manual,
        }
    {
        return None;
    }
    let decision = if tool.read_only {
        if !manual
            || !snapshot
                .environment
                .trusted_read_only
                .as_ref()
                .is_some_and(|names| names.contains(&tool.name))
        {
            return None;
        }
        None
    } else {
        Some(match snapshot.permission_mode.as_str() {
            "full" if snapshot.policy_version == "permission-modes/v2" => "full-authorized",
            "" | "ask" | "assist" | "full" => "human-approval",
            _ => return None,
        })
    };
    Some((tool, decision))
}

pub(crate) fn frozen_skill(
    raw: &RawValue,
    session: &str,
    name: &str,
) -> Option<(Box<RawValue>, String)> {
    if !super::skill_loading::owns_name(name) {
        return None;
    }
    let digest = runnable_chat_digest(raw, session)?;
    let tool = decode::<Snapshot>(raw)
        .ok()?
        .tools?
        .into_iter()
        .find(|tool| decode::<ToolName>(tool).is_ok_and(|tool| tool.name == name))?;
    Some((tool, digest))
}

pub(crate) struct FrozenScript {
    pub(crate) tool: skill_script::Tool,
    pub(crate) document: Box<RawValue>,
    pub(crate) digest: String,
    permission_mode: String,
    policy_version: String,
    config: Option<execution_config::Selection>,
    rules: Vec<super::resource_rules::Rule>,
}

pub(crate) fn frozen_script(raw: &RawValue, session: &str, name: &str) -> Option<FrozenScript> {
    if !skill_script::Tool::owns(name) {
        return None;
    }
    let digest = runnable_chat_digest(raw, session)?;
    let mut snapshot: Snapshot = decode(raw).ok()?;
    let mut tools = snapshot
        .tools
        .take()?
        .into_iter()
        .filter(|doc| decode::<ToolName>(doc).is_ok_and(|tool| tool.name == name));
    let document = tools.next()?;
    let tool = snapshot.script_tool(raw, &document)?;
    if tools.next().is_some() {
        return None;
    }
    Some(FrozenScript {
        tool,
        document,
        digest,
        permission_mode: snapshot.permission_mode,
        policy_version: snapshot.policy_version,
        config: snapshot.configured_execution,
        rules: super::resource_rules::frozen(raw).ok()?,
    })
}

impl FrozenScript {
    pub(crate) fn on_demand(&self) -> bool {
        self.config.is_none()
    }

    pub(crate) fn configured_plan(
        &self,
        arguments: &skill_script::Arguments,
    ) -> io::Result<Option<skill_script::ConfiguredPlan>> {
        self.config
            .as_ref()
            .map(|config| skill_script::ConfiguredPlan::select(config, arguments))
            .transpose()
    }

    pub(crate) fn decision(
        &self,
        arguments: &skill_script::Arguments,
    ) -> io::Result<Option<&'static str>> {
        Ok(match self.configured_plan(arguments)? {
            Some(plan) => plan.decision(&self.permission_mode),
            None => arguments.decision(&self.permission_mode),
        })
    }

    pub(crate) fn claims(
        &self,
        arguments: &skill_script::Arguments,
        raw: &str,
        task: &str,
        operation: &str,
    ) -> io::Result<(Vec<Claim>, Vec<super::state::chat::RevisionRef>)> {
        let (mut claims, complete) = if let Some(plan) = self.configured_plan(arguments)? {
            (
                plan.claims(&self.tool, task, operation)?,
                !plan.has_network(),
            )
        } else {
            (
                arguments.claims(task, &self.tool, operation),
                !arguments.has_network(),
            )
        };
        if !complete && self.rules.is_empty() {
            claims = vec![super::resource_rules::global()];
        }
        super::resource_rules::claims(&self.rules, &self.document, raw, claims, complete)
    }

    pub(crate) fn authorized(&self, operation: &StoredOperation) -> bool {
        if operation.snapshot_digest != self.digest
            || canonical(&operation.capability).ok() != canonical(&self.document).ok()
            || operation.policy_version != self.policy_version
            || operation.permission_mode != self.permission_mode
            || operation.task.is_some()
            || operation.file_root.is_some()
            || operation.workspace_revision < 0
        {
            return false;
        }
        RawValue::from_string(operation.arguments_json.clone())
            .ok()
            .and_then(|raw| self.tool.arguments(&raw).ok())
            .is_some_and(|arguments| {
                let Ok((claims, rules)) = self.claims(
                    &arguments,
                    &operation.arguments_json,
                    &operation.task_id,
                    &operation.id,
                ) else {
                    return false;
                };
                let decision = if self.on_demand() && operation.runtime_reapproval() {
                    Some("human-approval")
                } else {
                    self.decision(&arguments).ok().flatten()
                };
                decision == Some(operation.decision_source.as_str())
                    && matches_claims(operation, &claims, &rules)
                    && match self.configured_plan(&arguments) {
                        Ok(Some(mut expected)) => {
                            skill_script::ConfiguredPlan::from_operation(operation, &arguments)
                                .is_ok_and(|recorded| {
                                    expected.script_digest.clone_from(&recorded.script_digest);
                                    expected == recorded
                                })
                        }
                        Ok(None) => skill_script::plan(operation, &arguments).is_ok(),
                        Err(_) => false,
                    }
            })
    }

    pub(crate) fn approved(
        &self,
        operation: &StoredOperation,
        approval: Option<&Approval>,
    ) -> bool {
        if self.on_demand() {
            return skill_script::approved(operation, approval);
        }
        if operation.decision_source == "human-approval" {
            operation.policy == "approval-required"
                && approval.is_some_and(|approval| {
                    approval.id == operation.approval_id
                        && approval.access.is_none()
                        && approval.access_decision.is_none()
                })
        } else {
            operation.policy == operation.decision_source
                && operation.approval_id.is_empty()
                && approval.is_none()
        }
    }
}

pub(crate) struct FrozenWorkspace {
    pub(crate) tool: super::workspace::tool::Tool,
    pub(crate) document: Box<RawValue>,
    pub(crate) digest: String,
    pub(crate) decision: &'static str,
}

pub(crate) fn frozen_workspace(
    raw: &RawValue,
    session: &str,
    name: &str,
) -> Option<FrozenWorkspace> {
    let tool = super::workspace::tool::Tool::named(name)?;
    let digest = runnable_chat_digest(raw, session)?;
    let snapshot = decode::<Snapshot>(raw).ok()?;
    let decision = tool.decision(&snapshot.permission_mode)?;
    let document = snapshot
        .tools?
        .into_iter()
        .find(|document| tool.matches(document))?;
    Some(FrozenWorkspace {
        tool,
        document,
        digest,
        decision,
    })
}

impl FrozenWorkspace {
    pub(crate) fn authorized(&self, operation: &StoredOperation) -> bool {
        self.digest == operation.snapshot_digest
            && self.tool.matches(&operation.capability)
            && operation.decision_source == self.decision
            && operation.authorization.is_none()
            && operation.access.is_none()
            && operation.execution.is_none()
            && operation.task.is_none()
            && RawValue::from_string(operation.arguments_json.clone())
                .ok()
                .and_then(|raw| self.tool.arguments(&raw).ok())
                .is_some_and(|arguments| {
                    let claims = self.tool.claims(&operation.task_id, &arguments);
                    claims == operation.resource_claims
                        && encode(&claims)
                            .is_ok_and(|value| digest(value.as_bytes()) == operation.claims_digest)
                })
    }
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
    operation: &StoredOperation,
    capability: &Capability,
    arguments: &Value,
) -> Result<RootGrant> {
    let access = operation.access.as_ref().ok_or_else(changed)?;
    let decision = operation.authorization.as_ref().ok_or_else(changed)?;
    let identity = operation.file_root.as_ref().ok_or_else(changed)?;
    let directories: Vec<Directory> = decode(access.directories.as_deref().ok_or_else(changed)?)?;
    if access.kind != "file"
        || access.revision < 1
        || access.scope_key.is_empty()
        || decision.id != operation.id
        || decision.digest != access.digest
        || decision.created_at.is_empty()
        || file_operations::access_digest(operation, access)? != access.digest
        || arguments.get("root").and_then(Value::as_str) != Some(identity.path.as_str())
        || identity.writable == capability.read_only
        || directories != [Directory::from(identity)]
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
    identity.grant()
}

pub(crate) fn operation_access_digest(
    operation: &StoredOperation,
    access: &Access,
) -> Result<String> {
    match access.kind.as_str() {
        "file" => file_operations::access_digest(operation, access),
        "mcp" => mcp_access_digest(operation, access),
        "script" => skill_script::access_digest(operation, access),
        _ => Err(changed()),
    }
}

pub(crate) fn mcp_access_digest(operation: &StoredOperation, access: &Access) -> Result<String> {
    let tool = super::mcp_tool::Tool::frozen(&operation.capability).ok_or_else(changed)?;
    let capability =
        RawValue::from_string(encode(&tool).map_err(|_| changed())?).map_err(|_| changed())?;
    bound_access_digest(
        &operation.id,
        &operation.run_id,
        &operation.arguments_json,
        &operation.snapshot_digest,
        &capability,
        operation.execution.as_deref(),
        None,
        access,
    )
}

#[allow(clippy::too_many_arguments)]
pub(super) fn bound_access_digest(
    id: &str,
    run_id: &str,
    arguments: &str,
    snapshot: &str,
    capability: &RawValue,
    execution: Option<&RawValue>,
    file_root: Option<&RawValue>,
    access: &Access,
) -> Result<String> {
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
        id,
        run_id,
        arguments,
        snapshot,
        capability,
        execution,
        file_root,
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
    authorization: Option<Box<RawValue>>,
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
    materials: Option<Vec<Box<RawValue>>>,
    grants: Option<Vec<ConfiguredGrant>>,
    #[serde(skip)]
    configured_execution: Option<execution_config::Selection>,
    #[serde(default)]
    recovery_policy: String,
    automatic: Option<AutomaticExtensions>,
    #[serde(default)]
    authorization_mode: String,
    #[serde(default)]
    permission_mode: String,
    #[serde(default)]
    policy_version: String,
}

impl Snapshot {
    fn script_tool(&mut self, raw: &RawValue, document: &RawValue) -> Option<skill_script::Tool> {
        if self.authorization_mode == "on-demand" {
            if self.policy_version != "permission-modes/v2" {
                return None;
            }
        } else if self.authorization_mode.is_empty() {
            if self.configured_execution.is_none() {
                #[derive(Deserialize)]
                #[serde(rename_all = "camelCase")]
                struct Records {
                    execution_profiles: Option<Vec<execution_config::Profile>>,
                    grants: Option<Vec<execution_config::Grant>>,
                }
                let records: Records = decode(raw).ok()?;
                let profiles = records.execution_profiles.unwrap_or_default();
                let refs = self
                    .environment
                    .execution_profiles
                    .as_deref()
                    .unwrap_or_default();
                if profiles.len() != refs.len()
                    || !profiles.iter().zip(refs).all(|(profile, reference)| {
                        profile.enabled()
                            && reference.revision > 0
                            && profile.identity().key()
                                == (reference.id.as_str(), reference.revision)
                    })
                {
                    return None;
                }
                self.configured_execution = Some(execution_config::Selection {
                    profiles,
                    grants: records.grants.unwrap_or_default(),
                });
            }
        } else {
            return None;
        }
        let tool =
            skill_script::Tool::frozen_with_config(document, self.configured_execution.as_ref())?;
        if self.configured_execution.is_some()
            && !tool.is_skill()
            && !self
                .environment
                .tools
                .as_ref()
                .is_some_and(|tools| tools.contains(&tool.name))
        {
            return None;
        }
        tool.selected(raw).then_some(tool)
    }

    fn configured_grants(&self) -> Option<&[ConfiguredGrant]> {
        let grants = self.grants.as_deref().unwrap_or_default();
        let refs = self.environment.grants.as_deref().unwrap_or_default();
        if grants.is_empty() && refs.is_empty() {
            return Some(grants);
        }
        (self.authorization_mode.is_empty()
            && grants.len() == refs.len()
            && grants
                .iter()
                .zip(refs)
                .all(|(grant, reference)| grant.matches(reference)))
        .then_some(grants)
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Environment {
    session_id: String,
    servers: Option<Vec<super::state::chat::RevisionRef>>,
    resources: Option<Vec<super::state::chat::ResourceRef>>,
    trusted_read_only: Option<Vec<String>>,
    grants: Option<Vec<RevisionRef>>,
    execution_profiles: Option<Vec<RevisionRef>>,
    tools: Option<Vec<String>>,
}

#[derive(Deserialize)]
struct AutomaticExtensions {
    source: String,
    servers: Vec<super::state::chat::RevisionRef>,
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
    #[serde(default)]
    version: String,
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
                    "platform_sample"
                        | "platform_memory"
                        | "platform_metrics"
                        | "platform_dependencies"
                ) | (
                    "panel",
                    "panel_info" | "panel_update_check" | "panel_update_history"
                ) | ("firewall", "firewall_snapshot")
                    | ("web", "web_fetch")
                    | ("logs", "logs_read")
                    | (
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
                            | "docker_container_recreate_preview"
                            | "docker_image_inspect"
                            | "docker_registry_list"
                            | "docker_registry_probe"
                            | "registry_host_check"
                            | "docker_image_search"
                            | "docker_image_tags"
                            | "docker_image_pull_get"
                            | "docker_image_pull_logs"
                    )
                    | (
                        "security",
                        "security_snapshot" | "security_users" | "security_login_records"
                    )
                    | (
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
                    )
                    | (
                        "container-app",
                        "app_list"
                            | "app_lookup"
                            | "app_directory"
                            | "workspace_list_files"
                            | "workspace_read_file"
                            | "compose_check"
                            | "build_list"
                            | "build_get"
                            | "app_build_preview"
                            | "app_build_logs"
                            | "app_workspace_snapshot"
                    )
                    | (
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
    execution_profile: Option<elysian_execution::engine::runtime::RuntimeProfile>,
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
