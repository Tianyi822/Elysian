use super::{Change, Error, Result};
use crate::{
    docker::{
        container_mutations::{Mutations, history},
        container_operations::{Active, DOMAIN},
    },
    task_records::{self, Identity, Reference, State, hex_id},
};
use serde::{Deserialize, Serialize};
use serde_json::{
    Map, Value,
    value::{RawValue, to_raw_value},
};
use sha2::{Digest, Sha256};
use std::{collections::BTreeMap, io, sync::Arc};
use time::{OffsetDateTime, format_description::well_known::Rfc3339};
use tokio_util::sync::CancellationToken;

#[derive(Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Task {
    pub(super) id: String,
    pub(super) request_id: String,
    pub(super) target: String,
    pub(super) digest: String,
    pub(super) state: State,
    pub(super) stage: String,
    pub(super) updated_at: String,
    pub(super) recreate: Record,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub(super) message: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub(super) error_code: String,
    #[serde(flatten)]
    pub(super) extra: Map<String, Value>,
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct Record {
    pub(super) name: String,
    pub(super) candidate_name: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub(super) candidate_id: String,
    pub(super) backup_name: String,
    pub(super) running: bool,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub(super) image_id: String,
    pub(super) restart_policy: Value,
    pub(super) changes: Vec<Change>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) observation: Option<Observation>,
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct Observation {
    pub(super) state: State,
    pub(super) observed_at: String,
}

impl Task {
    pub(crate) fn reference(&self) -> Reference {
        Reference {
            domain: DOMAIN.into(),
            id: self.id.clone(),
            request_id: self.request_id.clone(),
            target: self.target.clone(),
            digest: self.digest.clone(),
        }
    }

    pub(super) fn public(mut self) -> Self {
        self.extra.remove("resolution");
        self.extra.remove("attemptedVolumes");
        if self.state == State::Running && self.message.is_empty() {
            self.message = match self.stage.as_str() {
                "accepted" => "已受理重建",
                "dispatched" => "正在检查容器配置",
                "recreate-creating" => "正在创建候选容器",
                "recreate-candidate" => "已创建候选容器，正在核对配置",
                "recreate-switching" => "正在切换容器",
                "recreate-verifying" => "正在核对运行与健康状态",
                "recreate-committing" => "正在确认替换结果",
                "recreate-rolling-back" => "正在恢复原容器",
                _ => "",
            }
            .to_owned();
        }
        if self.state == State::Unknown
            && hex_id(&self.recreate.candidate_id)
            && let Some(observation) = &self.recreate.observation
            && OffsetDateTime::parse(&observation.observed_at, &Rfc3339).is_ok()
            && matches!(
                (observation.state, self.stage.as_str()),
                (
                    State::Succeeded,
                    "recreate-verifying" | "recreate-committing"
                ) | (State::Failed, "recreate-rolling-back")
            )
        {
            self.state = observation.state;
            self.stage = "recreate-observed".into();
            self.message = "已从 Docker Engine 核实重建结果".into();
            self.error_code = if self.state == State::Failed {
                "docker-recreate-rolled-back".into()
            } else {
                String::new()
            };
        }
        self
    }
}

pub(super) fn now() -> String {
    OffsetDateTime::now_utc()
        .format(&Rfc3339)
        .expect("current UTC time")
}

pub(super) fn operation_id(request_id: &str) -> String {
    format!(
        "{:x}",
        Sha256::digest(format!("{}:{request_id}", history::DOMAIN))
    )
}

impl Mutations {
    pub(super) async fn latest(self: &Arc<Self>, id: &str) -> Result<Option<Task>> {
        let (store, id) = (self.clone(), id.to_owned());
        access(move || {
            let active = store.history.lock().unwrap();
            let mut result: Option<Task> = None;
            history::visit(
                &store.operations,
                &active,
                &store.identities,
                |document, _, _| {
                    if let Some(task) = decode(&document)?
                        && (task.target == id || task.recreate.candidate_id == id)
                        && result
                            .as_ref()
                            .is_none_or(|previous| task.updated_at > previous.updated_at)
                    {
                        result = Some(task);
                    }
                    Ok(())
                },
            )?;
            Ok(result)
        })
        .await
    }

    pub(super) async fn recreate_task(self: &Arc<Self>, id: String) -> Result<Option<Task>> {
        let store = self.clone();
        access(move || {
            let active = store.history.lock().unwrap();
            let mut result = None;
            history::visit(
                &store.operations,
                &active,
                &store.identities,
                |document, identity, _| {
                    if identity.id == id {
                        result = decode(&document)?;
                    }
                    Ok(())
                },
            )?;
            Ok(result)
        })
        .await
    }

    pub(super) async fn prior(
        self: &Arc<Self>,
        id: &str,
        target: &str,
        digest: &str,
    ) -> Result<Option<Task>> {
        let (store, id, target, digest) = (
            self.clone(),
            id.to_owned(),
            target.to_owned(),
            digest.to_owned(),
        );
        access(move || {
            let active = store.history.lock().unwrap();
            let mut result = None;
            history::visit(
                &store.operations,
                &active,
                &store.identities,
                |document, identity, _| {
                    if identity.id == id {
                        result = Some(if identity.target != target || identity.digest != digest {
                            None
                        } else {
                            decode(&document)?
                        });
                    }
                    Ok(())
                },
            )?;
            Ok(result)
        })
        .await?
        .map(|task| task.ok_or_else(|| Error::invalid_request("requestId已用于其他容器操作")))
        .transpose()
    }

    pub(super) async fn record_recreate(self: &Arc<Self>, task: &Task) -> Result<Active> {
        let (store, task) = (self.clone(), task.clone());
        access(move || {
            let mut active = store.history.lock().unwrap();
            let path = store.operations.join(format!("{}.json", task.id));
            if active.contains(&task.id) || path.symlink_metadata().is_ok() {
                return Err(io::Error::other("重建任务已存在"));
            }
            save(&store, &task)?;
            store.identities.lock().unwrap().insert(
                task.id.clone(),
                Identity {
                    id: task.id.clone(),
                    request_id: task.request_id.clone(),
                    target: task.target.clone(),
                    digest: task.digest.clone(),
                },
            );
            let cancel = CancellationToken::new();
            store
                .cancellations
                .lock()
                .unwrap()
                .insert(task.id.clone(), cancel.clone());
            active.insert(task.id.clone());
            drop(active);
            Ok(Active {
                store,
                id: task.id,
                cancel,
            })
        })
        .await
    }

    pub(super) async fn update_recreate(self: &Arc<Self>, task: &Task) -> Result<()> {
        let (store, mut task) = (self.clone(), task.clone());
        access(move || {
            let active = store.history.lock().unwrap();
            if !active.contains(&task.id) {
                return Err(io::Error::other("重建任务已结束"));
            }
            if store
                .cancellations
                .lock()
                .unwrap()
                .get(&task.id)
                .is_some_and(CancellationToken::is_cancelled)
            {
                task.extra.insert("cancelRequested".into(), true.into());
            }
            save(&store, &task)
        })
        .await
    }

    pub(super) async fn add_recreate_observation(
        self: &Arc<Self>,
        expected: Task,
        state: State,
    ) -> Result<Task> {
        let store = self.clone();
        access(move || {
            let active = store.history.lock().unwrap();
            let mut matched = None;
            history::visit(
                &store.operations,
                &active,
                &store.identities,
                |document, identity, _| {
                    if identity.id == expected.id {
                        matched = decode(&document)?.map(|task| (document, task));
                    }
                    Ok(())
                },
            )?;
            let (document, mut current) =
                matched.ok_or_else(|| io::Error::other("无法核实重建记录"))?;
            if !active.contains(&current.id)
                && current.state == State::Unknown
                && current.stage == expected.stage
                && current.digest == expected.digest
                && current.target == expected.target
                && current.recreate.candidate_id == expected.recreate.candidate_id
                && current.recreate.observation.is_none()
                && current.extra.get("resolution").is_none_or(Value::is_null)
            {
                let observation = Observation {
                    state,
                    observed_at: now(),
                };
                let mut fields: BTreeMap<String, Box<RawValue>> = document.decode()?;
                let mut recreate: BTreeMap<String, Box<RawValue>> =
                    serde_json::from_str(fields["recreate"].get())?;
                recreate.insert("observation".into(), to_raw_value(&observation)?);
                fields.insert("recreate".into(), to_raw_value(&recreate)?);
                let path = store.operations.join(format!("{}.json", current.id));
                task_records::write(&path, &serde_json::to_vec(&fields)?)?;
                current.recreate.observation = Some(observation);
            }
            Ok(current)
        })
        .await
    }
}

fn decode(document: &task_records::Document) -> io::Result<Option<Task>> {
    #[derive(Deserialize)]
    struct Projection {
        recreate: Option<Box<RawValue>>,
    }
    if document.decode::<Projection>()?.recreate.is_some() {
        document.decode().map(Some)
    } else {
        Ok(None)
    }
}

fn save(store: &Mutations, task: &Task) -> io::Result<()> {
    task_records::write(
        &store.operations.join(format!("{}.json", task.id)),
        &serde_json::to_vec(task)?,
    )
}

async fn access<T: Send + 'static>(
    action: impl FnOnce() -> io::Result<T> + Send + 'static,
) -> Result<T> {
    tokio::task::spawn_blocking(action)
        .await
        .map_err(|_| Error::message("重建任务记录读取失败"))?
        .map_err(|error| Error::message(format!("重建任务记录访问失败：{error}")))
}
