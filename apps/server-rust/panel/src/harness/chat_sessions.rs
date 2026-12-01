use super::{
    model::{self, Profile},
    sessionstore::{FactPage, SessionStore, Transaction, UpdateError},
    state::{ActivityCursor, Session, SessionOrder, number_cursor, random_id, stamp},
};
use serde::{Deserialize, Serialize};
use std::{borrow::Cow, fmt, io};
use tokio_util::sync::CancellationToken;

#[derive(Debug)]
pub struct Error {
    pub status: u16,
    pub code: &'static str,
    pub message: Cow<'static, str>,
}

impl Error {
    fn new(status: u16, code: &'static str, message: &'static str) -> Self {
        Self {
            status,
            code,
            message: message.into(),
        }
    }

    fn unavailable() -> Self {
        Self::new(
            503,
            "storage-unavailable",
            "任务存储不可用，无法确认运行状态",
        )
    }

    fn read(error: io::Error) -> Self {
        if let Some(problem) = error
            .get_ref()
            .and_then(|source| source.downcast_ref::<model::Problem>())
        {
            return problem.clone().into();
        }
        error
            .into_inner()
            .and_then(|source| source.downcast::<Self>().ok())
            .map_or_else(Self::unavailable, |cause| *cause)
    }
}

impl fmt::Display for Error {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl std::error::Error for Error {}

impl From<model::Problem> for Error {
    fn from(error: model::Problem) -> Self {
        Self {
            status: error.status,
            code: error.code,
            message: error.message,
        }
    }
}

#[derive(Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct Input {
    pub model_profile_id: String,
    pub model_revision: i64,
    pub title: String,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ModelSwitch {
    #[serde(flatten)]
    session: Session,
    #[serde(skip_serializing_if = "Option::is_none")]
    model_change: Option<ModelChange>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    notices: Vec<&'static str>,
}

#[derive(Serialize)]
struct ModelChange {
    #[serde(skip_serializing_if = "Option::is_none")]
    before: Option<Profile>,
    after: Profile,
    differences: Vec<&'static str>,
    notices: [&'static str; 3],
}

fn find(store: &dyn super::sessionstore::ReadView, id: &str) -> io::Result<Session> {
    store
        .session(id)?
        .ok_or_else(|| io::Error::other(Error::new(404, "session-not-found", "Agent 会话不存在")))
}

pub fn get(store: &dyn SessionStore, id: &str) -> Result<Session, Error> {
    find(store, id).map_err(Error::read)
}

pub fn list(
    store: &dyn SessionStore,
    sort: &str,
    cursor: &str,
    limit: i64,
) -> Result<FactPage, Error> {
    let order = match sort {
        "" => SessionOrder::Created(
            number_cursor(cursor).map_err(|_| Error::new(400, "invalid-cursor", "分页游标无效"))?,
        ),
        "activity" if cursor.is_empty() => SessionOrder::Activity(None),
        "activity" => {
            SessionOrder::Activity(Some(ActivityCursor::parse(cursor).ok_or_else(|| {
                Error::new(400, "invalid-cursor", "会话活动分页游标无效，请刷新列表")
            })?))
        }
        _ => return Err(Error::new(400, "invalid-sort", "会话排序方式无效")),
    };
    store.list_sessions(&order, limit).map_err(Error::read)
}

pub fn messages(
    store: &dyn SessionStore,
    id: &str,
    after: &str,
    limit: i64,
) -> Result<FactPage, Error> {
    let after =
        number_cursor(after).map_err(|_| Error::new(400, "invalid-cursor", "分页游标无效"))?;
    store
        .session_messages(id, after, limit)
        .map_err(|error| match error.kind() {
            io::ErrorKind::NotFound => Error::new(404, "session-not-found", "Agent 会话不存在"),
            io::ErrorKind::InvalidInput => {
                Error::new(400, "future-cursor", "消息游标超过当前会话进度")
            }
            _ => Error::read(error),
        })
}

pub fn tasks(
    store: &dyn SessionStore,
    session: &str,
    cursor: &str,
    limit: i64,
) -> Result<FactPage, Error> {
    let cursor =
        number_cursor(cursor).map_err(|_| Error::new(400, "invalid-cursor", "分页游标无效"))?;
    store
        .list_tasks(session, cursor, limit)
        .map_err(Error::read)
}

pub fn task(store: &dyn SessionStore, id: &str) -> Result<Box<serde_json::value::RawValue>, Error> {
    store.task_details(id).map_err(Error::read)
}

pub fn memory(
    store: &dyn SessionStore,
    id: &str,
    revision: &str,
) -> Result<Box<serde_json::value::RawValue>, Error> {
    let revision = number_cursor(revision)
        .ok()
        .filter(|value| revision.is_empty() || (1..=i64::from(i32::MAX)).contains(value))
        .ok_or_else(|| Error::new(400, "invalid-revision", "工作记忆版本必须为正整数"))?;
    store.task_memory(id, revision).map_err(Error::read)
}

pub fn create(
    store: &dyn SessionStore,
    profiles: &model::Store,
    input: Input,
    cancel: &CancellationToken,
) -> Result<Session, Error> {
    validate_selection(&input)?;
    validate_title(&input.title)?;
    let title = input.title.trim();
    let title = if title.is_empty() { "新会话" } else { title };
    selectable(profiles, &input, |profile| {
        let now = stamp().map_err(Error::read)?;
        let session = Session {
            id: random_id().map_err(Error::read)?,
            title: title.into(),
            created_at: now.clone(),
            last_activity_at: now,
            model_profile_id: profile.id.clone(),
            model_revision: profile.revision,
            last_seq: "0".into(),
            ..Session::default()
        };
        update(store, cancel, |tx| tx.save_session(&session))?;
        Ok(session)
    })
}

pub fn rename(
    store: &dyn SessionStore,
    id: &str,
    title: &str,
    cancel: &CancellationToken,
) -> Result<Session, Error> {
    let trimmed = title.trim();
    if trimmed.is_empty() {
        return Err(Error::new(400, "invalid-title", "会话标题不能为空"));
    }
    validate_title(title)?;
    update(store, cancel, |tx| {
        let mut session = find(tx, id)?;
        session.title = trimmed.into();
        tx.save_session(&session)?;
        Ok(session)
    })
}

pub fn switch_model(
    store: &dyn SessionStore,
    profiles: &model::Store,
    id: &str,
    input: Input,
    cancel: &CancellationToken,
) -> Result<ModelSwitch, Error> {
    validate_selection(&input)?;
    let (session, previous, next) = selectable(profiles, &input, |next| {
        update(store, cancel, |tx| {
            let mut session = find(tx, id)?;
            if !session.active_run_id.is_empty() || !session.active_workflow_id.is_empty() {
                return Err(io::Error::other(Error::new(
                    409,
                    "session-busy",
                    "会话仍有任务排队或运行，请结束后再切换模型",
                )));
            }
            if session.model_profile_id == next.id && session.model_revision == next.revision {
                return Ok((session, None, next.clone()));
            }
            let previous = (
                std::mem::replace(&mut session.model_profile_id, next.id.clone()),
                session.model_revision,
            );
            session.model_revision = next.revision;
            session.last_activity_at = stamp()?;
            tx.save_session(&session)?;
            Ok((session, Some(previous), next.clone()))
        })
    })?;
    let mut reply = ModelSwitch {
        session,
        model_change: None,
        notices: Vec::new(),
    };
    if let Some((id, revision)) = previous {
        let before = profiles
            .resolve(&id, revision, true)
            .ok()
            .map(|old| old.profile);
        let differences = model_differences(before.as_ref(), &next);
        reply.model_change = Some(ModelChange {
            before,
            after: next,
            differences,
            notices: [
                "模型能力可能变化，请核对文本、工具调用和上下文容量",
                "切换后的首轮缓存命中率可能下降，实际取决于模型与供应商",
                "切换可能改变响应速度与调用成本，实际取决于模型与供应商",
            ],
        });
        reply
            .notices
            .push("模型能力可能变化；切换后的首轮缓存命中率可能下降，实际取决于模型与供应商");
    }
    Ok(reply)
}

fn model_differences(before: Option<&Profile>, after: &Profile) -> Vec<&'static str> {
    let Some(before) = before else {
        return vec!["原模型配置不可读取"];
    };
    let mut differences = Vec::new();
    for (changed, description) in [
        (before.capabilities != after.capabilities, "模型能力声明"),
        (
            before.context_tokens != after.context_tokens,
            "上下文 token 容量",
        ),
        (
            before.output_tokens != after.output_tokens,
            "单次输出 token 上限",
        ),
        (
            (
                &before.model,
                &before.base_url,
                &before.provider,
                &before.api_format,
            ) != (
                &after.model,
                &after.base_url,
                &after.provider,
                &after.api_format,
            ),
            "模型、供应商、API 格式或服务地址",
        ),
    ] {
        if changed {
            differences.push(description);
        }
    }
    differences
}

fn selectable<T>(
    profiles: &model::Store,
    input: &Input,
    work: impl FnOnce(&Profile) -> Result<T, Error>,
) -> Result<T, Error> {
    profiles.with_active_profile(&input.model_profile_id, input.model_revision, |profile| {
        if !profile.capabilities.text || !profile.capabilities.tools {
            return Err(Error::new(
                400,
                "model-capability",
                "所选模型必须支持文本与工具调用",
            ));
        }
        work(profile)
    })?
}

fn validate_selection(input: &Input) -> Result<(), Error> {
    if input.model_revision < 1 || input.model_profile_id.is_empty() {
        return Err(Error::new(
            400,
            "invalid-model",
            "必须选择模型配置与明确版本",
        ));
    }
    Ok(())
}

fn validate_title(title: &str) -> Result<(), Error> {
    if title.len() > 200 {
        return Err(Error::new(
            400,
            "invalid-title",
            "会话标题不能超过 200 字节",
        ));
    }
    Ok(())
}

fn update<T>(
    store: &dyn SessionStore,
    cancel: &CancellationToken,
    work: impl FnOnce(&mut dyn Transaction) -> io::Result<T>,
) -> Result<T, Error> {
    let mut output = None;
    let mut work = Some(work);
    match store.update(cancel, &mut |tx| {
        output = Some(work
            .take()
            .expect("transaction callback executes at most once")(
            tx
        )?);
        Ok(())
    }) {
        Ok(_) => output.ok_or_else(Error::unavailable),
        Err(UpdateError::NotCommitted(error)) if error.kind() == io::ErrorKind::Interrupted => {
            Err(Error::new(
                408,
                "request-cancelled",
                "请求已取消或超时，可使用原请求标识查询结果",
            ))
        }
        Err(UpdateError::NotCommitted(error)) => Err(Error::read(error)),
        Err(UpdateError::CommitUnknown(_)) => Err(Error::new(
            503,
            "storage-commit-unconfirmed",
            "保存结果尚未确认，已暂停执行；请使用原请求标识核实，不能重复提交操作",
        )),
    }
}
