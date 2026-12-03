use super::{
    model::{Problem, Profile, Store},
    sessionstore::{AcceptedRequest, EnvironmentRevision, ReadView, SessionStore, UpdateError},
    state::{
        Session,
        batch::{BatchLimits, BatchRejection},
        chat::{Input, QueuedChat, RECOVERY_POLICY, Target},
        random_id, stamp,
    },
};
use serde::Deserialize;
use serde_json::value::RawValue;
use std::{io, sync::Arc};
use tokio_util::sync::CancellationToken;

mod snapshot;
pub(crate) use snapshot::{Environment, ExtensionCatalogs, ToolCatalogResolver, current_resolver};

pub type SnapshotResolver = Arc<
    dyn Fn(
            &Session,
            &Profile,
            &Input,
            Option<&EnvironmentRevision>,
        ) -> Result<Box<RawValue>, Problem>
        + Send
        + Sync,
>;

pub(crate) type EnvironmentResolver =
    Arc<dyn Fn(&str, Option<Environment>) -> Result<Environment, Problem> + Send + Sync>;

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct EnvironmentUpdate {
    #[serde(default)]
    expected_revision: i64,
    environment: Environment,
}

pub(crate) fn environment(
    store: &dyn SessionStore,
    resolve: &EnvironmentResolver,
    id: &str,
    input: Option<EnvironmentUpdate>,
    cancel: &CancellationToken,
) -> Result<Box<RawValue>, Problem> {
    let session = |view: &dyn ReadView| {
        view.session(id)?
            .ok_or_else(|| rejection(404, "session-not-found", "Agent 会话不存在"))
    };
    let existing = |view: &dyn ReadView| view.environment(id);
    let current = session(store).map_err(problem)?;
    let saved = existing(store).map_err(problem)?;
    let Some(input) = input else {
        return match saved {
            Some(saved) => Ok(saved.document),
            None => encode_environment(&resolve(id, None)?),
        };
    };
    let idle = |session: &Session| {
        if !session.active_run_id.is_empty() || !session.active_workflow_id.is_empty() {
            return Err(rejection(409, "session-busy", "会话忙碌时不能修改环境"));
        }
        Ok(())
    };
    let expected = |saved: Option<EnvironmentRevision>| {
        if saved.map_or(0, |saved| saved.revision) != input.expected_revision {
            return Err(rejection(409, "revision-conflict", "会话环境版本已变化"));
        }
        Ok(())
    };
    idle(&current).map_err(problem)?;
    expected(saved).map_err(problem)?;
    let mut candidate = input.environment;
    candidate.session_id = id.into();
    candidate.revision = input
        .expected_revision
        .checked_add(1)
        .ok_or_else(unavailable)?;
    let fixed = resolve(id, Some(candidate))?;
    let document = encode_environment(&fixed)?;
    store
        .update(cancel, &mut |tx| {
            idle(&session(tx)?)?;
            expected(existing(tx)?)?;
            super::resource_rules::current(
                tx,
                fixed.resource_rules.as_deref().unwrap_or_default(),
            )?;
            tx.insert_environment(id, fixed.revision, &document)
        })
        .map_err(|error| match error {
            UpdateError::NotCommitted(error) => problem(error),
            UpdateError::CommitUnknown(_) => unavailable(),
        })?;
    Ok(document)
}

fn encode_environment(environment: &Environment) -> Result<Box<RawValue>, Problem> {
    let document = super::state::chat::encode(environment).map_err(problem)?;
    RawValue::from_string(document).map_err(|_| unavailable())
}

pub struct Admission<'a> {
    pub store: &'a dyn SessionStore,
    pub profiles: &'a Store,
    pub limits: BatchLimits,
}

impl Admission<'_> {
    pub fn submit(
        &self,
        target: Target<'_>,
        mut input: Input,
        cancel: &CancellationToken,
        resolve_snapshot: impl FnOnce(
            &Session,
            &Profile,
            &Input,
            Option<&EnvironmentRevision>,
        ) -> Result<Box<RawValue>, Problem>,
    ) -> Result<(AcceptedRequest, bool), Problem> {
        let canonical = input.canonical(target)?;
        if let Some(existing) =
            duplicate(self.store, &input.request_id, &canonical).map_err(problem)?
        {
            return Ok((existing, true));
        }
        let (session_id, task_id) = match target {
            Target::Session(id) if input.replace_message_id.is_empty() => {
                (id.to_owned(), random_id().map_err(problem)?)
            }
            Target::Session(_) => {
                return Err(Problem::new(
                    400,
                    "invalid-replacement",
                    "编辑重发必须使用原聊天任务续轮",
                ));
            }
            Target::Task(id) => (
                task_session(self.store, id).map_err(problem)?,
                id.to_owned(),
            ),
        };
        let session = self
            .store
            .session(&session_id)
            .map_err(problem)?
            .ok_or_else(|| Problem::new(404, "session-not-found", "Agent 会话不存在"))?;
        let profile = self
            .profiles
            .resolve(&session.model_profile_id, session.model_revision, false)?
            .profile;
        input.check_profile(&profile)?;
        let environment = self.store.environment(&session_id).map_err(problem)?;
        let revision = environment
            .as_ref()
            .map_or(0, |environment| environment.revision);
        let snapshot = resolve_snapshot(&session, &profile, &input, environment.as_ref())?;
        verify_snapshot(&snapshot, &session, revision)?;
        let rules = super::resource_rules::frozen(&snapshot).map_err(problem)?;
        let rules: Vec<_> = rules
            .iter()
            .map(super::resource_rules::Rule::reference)
            .collect();
        super::skill_loading::selected_tools(
            &snapshot,
            input.skills.as_deref().unwrap_or_default(),
        )?;
        super::mcp_tool::selected_materials(
            &snapshot,
            input.resources.as_deref().unwrap_or_default(),
            input.prompts.as_deref().unwrap_or_default(),
        )?;
        let mut result = None;
        let run_id = random_id().map_err(problem)?;
        let message_id = random_id().map_err(problem)?;
        let at = stamp().map_err(problem)?;
        self.profiles
            .with_active_profile(&profile.id, profile.revision, |profile| {
                self.store.update(cancel, &mut |tx| {
                    if let Some(existing) = duplicate(tx, &input.request_id, &canonical)? {
                        result = Some((existing, true));
                        return Ok(());
                    }
                    if self.store.write_faulted() {
                        return Err(io::Error::other("运行存储已暂停写入"));
                    }
                    let current = tx.environment(&session_id)?;
                    if current
                        .as_ref()
                        .map_or(0, |environment| environment.revision)
                        != revision
                    {
                        return Err(rejection(409, "revision-conflict", "会话环境版本已变化"));
                    }
                    super::resource_rules::current(tx, &rules)?;
                    result = Some((
                        tx.insert_chat(&QueuedChat {
                            input: &input,
                            target,
                            canonical: &canonical,
                            session_id: &session_id,
                            task_id: &task_id,
                            run_id: &run_id,
                            message_id: &message_id,
                            at: &at,
                            model: profile,
                            snapshot: &snapshot,
                            limits: self.limits,
                        })?,
                        false,
                    ));
                    Ok(())
                })
            })?
            .map_err(|error| match error {
                UpdateError::NotCommitted(cause) => problem(cause),
                UpdateError::CommitUnknown(_) => unavailable(),
            })?;
        Ok(result.expect("successful admission produces a result"))
    }
}

fn verify_snapshot(snapshot: &RawValue, session: &Session, revision: i64) -> Result<(), Problem> {
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Header<'a> {
        digest: &'a str,
        recovery_policy: &'a str,
        environment: Environment<'a>,
    }
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Environment<'a> {
        session_id: &'a str,
        #[serde(default)]
        revision: i64,
    }
    let head: Header<'_> = serde_json::from_str(snapshot.get()).map_err(|_| unavailable())?;
    if head.digest.is_empty()
        || head.recovery_policy != RECOVERY_POLICY
        || head.environment.session_id != session.id
        || head.environment.revision != revision
    {
        return Err(unavailable());
    }
    Ok(())
}

pub(super) fn task_session(store: &dyn ReadView, id: &str) -> io::Result<String> {
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Task {
        kind: String,
        #[serde(default)]
        session_id: String,
    }
    let task = store
        .task(id)?
        .ok_or_else(|| rejection(404, "task-not-found", "Agent 任务不存在"))?;
    let task: Task = serde_json::from_str(task.get()).map_err(io::Error::other)?;
    if task.kind != "agent" || task.session_id.is_empty() {
        return Err(rejection(400, "invalid-task", "该任务不支持会话续轮"));
    }
    Ok(task.session_id)
}

fn duplicate(
    store: &dyn ReadView,
    id: &str,
    canonical: &str,
) -> io::Result<Option<AcceptedRequest>> {
    let Some(existing) = store.accepted_request(id)? else {
        return Ok(None);
    };
    if existing.canonical != canonical {
        return Err(rejection(
            409,
            "request-conflict",
            "请求标识已用于不同的任务输入",
        ));
    }
    Ok(Some(existing))
}

pub(super) fn rejection(status: u16, code: &'static str, message: &'static str) -> io::Error {
    io::Error::other(Problem::new(status, code, message))
}

fn problem(error: io::Error) -> Problem {
    if error.kind() == io::ErrorKind::Interrupted {
        return Problem::new(499, "request-cancelled", "任务提交已取消");
    }
    match error
        .into_inner()
        .map(|source| source.downcast::<Problem>())
    {
        Some(Ok(problem)) => *problem,
        Some(Err(source)) => source.downcast::<BatchRejection>().map_or_else(
            |_| unavailable(),
            |rejection| Problem::new(rejection.status, rejection.code, rejection.message),
        ),
        None => unavailable(),
    }
}

fn unavailable() -> Problem {
    Problem::new(
        503,
        "storage-unavailable",
        "任务存储不可用，无法确认运行状态",
    )
}
