use crate::task_records::{self, Identity, Resolution, State};
use serde::Deserialize;
use std::{collections::HashSet, io, path::Path};
use time::{OffsetDateTime, format_description::well_known::Rfc3339};

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(in crate::docker) struct Operation {
    state: State,
    stage: String,
    resolution: Option<Resolution>,
    #[serde(default)]
    exec_id: String,
    #[serde(default)]
    exec_observed_running: bool,
    observation: Option<ExecObservation>,
    recreate: Option<Recreate>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ExecObservation {
    task_id: String,
    request_id: String,
    target: String,
    digest: String,
    exec_id: String,
    exit_code: i32,
    observed_at: String,
    #[serde(default)]
    output_recovered: bool,
}

impl ExecObservation {
    fn matches(&self, identity: &Identity, operation: &Operation) -> bool {
        operation.state == State::Unknown
            && operation.exec_observed_running
            && !operation.exec_id.is_empty()
            && self.exec_id == operation.exec_id
            && self.task_id == identity.id
            && self.request_id == identity.request_id
            && self.target == identity.target
            && self.digest == identity.digest
            && (0..=255).contains(&self.exit_code)
            && !self.observed_at.is_empty()
            && !self.output_recovered
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Recreate {
    name: String,
    candidate_name: String,
    #[serde(default)]
    candidate_id: String,
    backup_name: String,
    observation: Option<RecreateObservation>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RecreateObservation {
    state: State,
    observed_at: String,
}

impl Recreate {
    fn confirmed(&self, operation: &Operation) -> bool {
        self.observation.as_ref().is_some_and(|observed| {
            operation.state == State::Unknown
                && task_records::hex_id(&self.candidate_id)
                && OffsetDateTime::parse(&observed.observed_at, &Rfc3339).is_ok()
                && matches!(
                    (observed.state, operation.stage.as_str()),
                    (State::Failed, "recreate-rolling-back")
                        | (
                            State::Succeeded,
                            "recreate-verifying" | "recreate-committing"
                        )
                )
        })
    }
}

pub(in crate::docker) const DOMAIN: &str = "docker-container-operation";

pub(in crate::docker) fn visit(
    path: &Path,
    active: &HashSet<String>,
    mut visitor: impl FnMut(task_records::Document, Identity, Operation) -> io::Result<()>,
) -> io::Result<()> {
    task_records::visit(path, 4 << 20, |mut document| {
        let identity: Identity = document.decode()?;
        let mut operation: Operation = document.decode()?;
        document.check_id(DOMAIN, &identity.id, &identity.request_id)?;
        if !operation.exec_id.is_empty() && !task_records::hex_id(&operation.exec_id) {
            return Err(io::Error::other("容器操作任务记录损坏"));
        }
        if operation.resolution.as_ref().is_some_and(|resolution| {
            operation.state == State::Running || !resolution.matches(&identity)
        }) {
            return Err(io::Error::other("容器操作核实记录身份无效"));
        }
        if operation
            .observation
            .as_ref()
            .is_some_and(|observation| !observation.matches(&identity, &operation))
        {
            return Err(io::Error::other("容器操作观察证据身份无效"));
        }
        if operation.state == State::Running && !active.contains(&identity.id) {
            document.mark_interrupted(
                "docker-container-operation-interrupted",
                "面板重启中断了容器操作，结果未确认，禁止自动重投",
            )?;
            operation.state = State::Unknown;
        }
        visitor(document, identity, operation)
    })
}

pub(super) fn blocks(
    path: &Path,
    active: &HashSet<String>,
    id: &str,
    name: &str,
) -> io::Result<bool> {
    let mut blocked = false;
    let mut needs_name = false;
    let named_target = format!("name:{name}");
    visit(path, active, |_, identity, operation| {
        let recreate = operation.recreate.as_ref();
        if matches!(operation.state, State::Running | State::Unknown)
            && operation.resolution.is_none()
            && !operation
                .observation
                .as_ref()
                .is_some_and(|observation| observation.exit_code == 0)
            && !recreate.is_some_and(|recreate| recreate.confirmed(&operation))
        {
            blocked |= !id.is_empty() && identity.target == id
                || !name.is_empty() && identity.target == named_target
                || recreate.is_some_and(|recreate| {
                    !id.is_empty() && recreate.candidate_id == id
                        || !name.is_empty()
                            && [
                                recreate.name.as_str(),
                                &recreate.candidate_name,
                                &recreate.backup_name,
                            ]
                            .contains(&name)
                });
            needs_name |= recreate.is_some() || identity.target.starts_with("name:");
        }
        Ok(())
    })?;
    if !blocked && name.is_empty() && needs_name {
        return Err(io::Error::other("容器名称身份不可核验"));
    }
    Ok(blocked)
}
