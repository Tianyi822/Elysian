use super::state::batch_execution::Failure;
pub use crate::task_records::Reference;
use crate::tools::digest;
use elysian_go_compat::escape_json_for_go;
use serde::{Deserialize, Serialize};
use serde_json::value::RawValue;
use std::{future::Future, io, pin::Pin, sync::Arc};
use tokio_util::sync::CancellationToken;

mod monitor;
mod recovery;
pub(crate) use monitor::{ObservedProgress, watch};
pub(crate) use recovery::{cancel, reconcile, verify};

pub(crate) const TOOL: &str = "database_provision";
pub(crate) const DOMAIN: &str = "database-provision";

#[derive(Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct Intent {
    pub(crate) id: String,
    pub(crate) operation_id: String,
    pub(crate) task: Reference,
    pub(crate) arguments_digest: String,
    pub(crate) decision: String,
    pub(crate) evidence: String,
    pub(crate) tool: String,
}

pub struct Review {
    pub(crate) barrier: Box<RawValue>,
    pub(crate) action: Option<(Intent, String)>,
}

pub(crate) type DomainFuture<'a, T> = Pin<Box<dyn Future<Output = io::Result<T>> + Send + 'a>>;

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct TaskProgress {
    pub(crate) state: &'static str,
    pub(crate) message: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub(crate) updated_at: String,
}

pub enum TaskOutcome {
    Running,
    Succeeded,
    Failed(Failure),
    Unknown(Failure),
}

pub struct TaskObservation {
    pub(crate) reference: Reference,
    pub(crate) outcome: TaskOutcome,
    pub(crate) receipt: Option<Box<RawValue>>,
    pub(crate) progress: Option<TaskProgress>,
}

pub(crate) trait DomainTasks: Send + Sync {
    fn inspect(&self, reference: &Reference) -> io::Result<Option<TaskObservation>>;
    fn cancel<'a>(&'a self, reference: &'a Reference) -> DomainFuture<'a, ()>;
    fn seal<'a>(
        &'a self,
        reference: &'a Reference,
        arguments: &'a RawValue,
        cancel: &'a CancellationToken,
    ) -> DomainFuture<'a, Reference>;
    fn reconcile(
        self: Arc<Self>,
        intent: Intent,
        arguments: Box<RawValue>,
    ) -> DomainFuture<'static, ()>;
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Operation {
    pub(crate) id: String,
    pub(crate) run_id: String,
    pub(crate) status: String,
    #[serde(default)]
    pub(crate) dispatch_id: String,
    #[serde(default)]
    pub(crate) arguments_json: String,
    #[serde(default)]
    pub(crate) call_id: String,
    #[serde(default)]
    pub(crate) task_observation_failed_at: String,
    pub(crate) recovery: Option<Recovery>,
    capability: Capability,
    pub(crate) task: Option<Reference>,
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Recovery {
    pub(crate) operation_id: String,
    pub(crate) tool: String,
    pub(crate) started_at: String,
    pub(crate) deadline: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub(crate) next_check_at: String,
    #[serde(default)]
    pub(crate) checks: u32,
    pub(crate) status: String,
    pub(crate) message: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Capability {
    name: String,
    source: String,
    catalog_digest: String,
    metadata: Metadata,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Metadata {
    version: String,
    #[serde(default, rename = "async")]
    asynchronous: bool,
    #[serde(default)]
    task_domain: String,
}

impl Operation {
    pub(crate) fn tool(&self) -> &str {
        &self.capability.name
    }

    pub(crate) fn synchronous_website_write(&self) -> bool {
        self.task.is_none()
            && !self.dispatch_id.is_empty()
            && self.capability.source == "builtin"
            && self.capability.metadata.version == "1"
            && !self.capability.metadata.asynchronous
            && crate::tools::builtin_descriptor(self.tool(), &self.capability.catalog_digest)
                .is_some()
            && crate::websites::AgentWrite::named(self.tool()).is_some_and(|write| {
                !write.asynchronous()
                    && crate::websites::WriteInput::parse(write, &self.arguments_json).is_ok()
            })
    }

    pub(crate) fn database_task(&self) -> Option<&Reference> {
        let task = self.task.as_ref()?;
        (self.capability.name == TOOL
            && self.capability.source == "builtin"
            && self.capability.metadata.version == "1"
            && self.capability.metadata.asynchronous
            && self.capability.metadata.task_domain == DOMAIN
            && crate::tools::builtin_descriptor(TOOL, &self.capability.catalog_digest).is_some()
            && task.domain == DOMAIN
            && crate::task_records::hex_id(&task.request_id)
            && !self.dispatch_id.is_empty())
        .then_some(task)
    }

    pub(crate) fn domain_task(&self) -> Option<Reference> {
        if let Some(task) = self.database_task() {
            return Some(task.clone());
        }
        let task = self.task.as_ref()?;
        if self.capability.source != "builtin"
            || self.capability.metadata.version != "1"
            || !self.capability.metadata.asynchronous
            || self.capability.metadata.task_domain != "website"
            || crate::tools::builtin_descriptor(self.tool(), &self.capability.catalog_digest)
                .is_none()
            || self.dispatch_id.is_empty()
        {
            return None;
        }
        let write = crate::websites::AgentWrite::named(self.tool())?;
        let intent = crate::websites::WriteInput::parse(write, &self.arguments_json)
            .ok()?
            .reference?;
        crate::websites::website_task_binding(intent, task)
    }

    pub(crate) fn matches_observation(&self, observed: &Reference) -> bool {
        if self
            .task
            .as_ref()
            .is_some_and(|task| task.domain == "website")
        {
            return self
                .domain_task()
                .is_some_and(|task| crate::websites::website_task_matches(&task, observed));
        }
        self.database_task().is_some_and(|task| {
            observed.domain == task.domain
                && observed.request_id == task.request_id
                && observed.id
                    == crate::task_records::id_for_request(&task.domain, &task.request_id)
                && crate::task_records::hex_id(&observed.digest)
                && !observed.target.is_empty()
                && (task.id.is_empty() || task.id == observed.id)
                && (task.target.is_empty() || task.target == observed.target)
                && (task.digest.is_empty() || task.digest == observed.digest)
                && (!task.id.is_empty()
                    || database_reference(&self.arguments_json).as_ref() == Some(observed))
        })
    }
}

pub(crate) fn database_reference(arguments: &str) -> Option<Reference> {
    let arguments = serde_json::from_str::<&RawValue>(arguments).ok()?;
    crate::database::containers::ProvisionInput::parse(arguments)
        .ok()?
        .task_reference()
}

pub(crate) fn arguments_digest(args: &str) -> io::Result<String> {
    Ok(digest(
        escape_json_for_go(&serde_json::to_string(args)?).as_bytes(),
    ))
}
