use crate::task_records::{
    self, ContainerProvisionGuard, Document, Identity, Reference, Reservation, Reservations,
    Resolution, State, hex_id,
};
use serde::{Deserialize, Serialize};
use serde_json::value::{RawValue, to_raw_value};
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    fs, io,
    os::unix::fs::DirBuilderExt,
    path::PathBuf,
    sync::{Arc, Mutex, Weak},
};
use time::{OffsetDateTime, format_description::well_known::Rfc3339};
use tokio::sync::{Mutex as AsyncMutex, OwnedMutexGuard};
use tokio_util::sync::CancellationToken;

pub(crate) const DOMAIN: &str = "database-provision";
const LIMIT: u64 = 1 << 20;

#[cfg(test)]
mod tests;

pub(crate) struct ProvisionBarrier {
    path: PathBuf,
    targets: Reservations,
    submissions: Mutex<HashMap<String, Weak<AsyncMutex<()>>>>,
    ledger: Mutex<Ledger>,
}

#[derive(Default)]
struct Ledger {
    active: HashMap<String, CancellationToken>,
    observed: HashSet<String>,
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct Task {
    #[serde(flatten)]
    pub(super) identity: Identity,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub(super) instance_id: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub(super) instance_name: String,
    pub(super) state: State,
    #[serde(default)]
    pub(super) stage: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub(super) effect: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub(super) error_code: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub(super) message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) result: Option<Box<RawValue>>,
    #[serde(default)]
    pub(super) updated_at: String,
    #[serde(default, skip_serializing_if = "is_false")]
    cancel_requested: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(super) writes: Vec<Write>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) resolution: Option<Resolution>,
    #[serde(flatten)]
    extra: BTreeMap<String, serde_json::Value>,
}

fn is_false(value: &bool) -> bool {
    !*value
}

#[derive(Clone, Default, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Write {
    pub(crate) stage: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub(crate) instance_id: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub(crate) volume: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub(crate) exec_id: String,
    #[serde(default, skip_serializing_if = "is_false")]
    pub(crate) finished: bool,
}

impl Task {
    pub(super) fn accepted(identity: Identity, instance_id: String, instance_name: String) -> Self {
        Self {
            identity,
            instance_id,
            instance_name,
            state: State::Running,
            stage: "accepted".into(),
            effect: String::new(),
            error_code: String::new(),
            message: String::new(),
            result: None,
            updated_at: stamp(),
            cancel_requested: false,
            writes: Vec::new(),
            resolution: None,
            extra: BTreeMap::new(),
        }
    }

    pub(super) fn public(&self) -> Self {
        let mut receipt = self.clone();
        receipt.writes.clear();
        receipt.resolution = None;
        receipt.extra.clear();
        receipt
    }

    pub(super) fn blocks(&self, id: &str, name: &str) -> bool {
        self.resolution.is_none()
            && matches!(self.state, State::Running | State::Unknown)
            && (!id.is_empty() && self.instance_id == id
                || !name.is_empty() && self.instance_name == name)
    }
}

pub(super) enum Admission {
    Existing(Task),
    Accepted(Active, Task),
}

pub(super) struct Active {
    barrier: Arc<ProvisionBarrier>,
    id: String,
    cancel: CancellationToken,
}

impl Active {
    pub(super) fn stage(&self, stage: &str) -> io::Result<()> {
        self.update(true, |task| task.stage = stage.into())
    }

    pub(super) fn write(&self, write: Write) -> io::Result<()> {
        self.update(!write.finished, |task| {
            if !write.instance_id.is_empty() {
                task.instance_id.clone_from(&write.instance_id);
            }
            // A new stage appends; its completion replaces the corresponding start record.
            if let Some(previous) = task
                .writes
                .last_mut()
                .filter(|last| last.stage == write.stage)
            {
                *previous = write;
            } else {
                task.writes.push(write);
            }
        })
    }

    pub(super) fn has_writes(&self) -> io::Result<bool> {
        self.barrier
            .find(&mut self.barrier.ledger.lock().unwrap(), &self.id)?
            .map(|(task, _)| !task.writes.is_empty())
            .ok_or_else(|| io::Error::other("数据库部署任务不存在"))
    }

    pub(super) fn creation_rolled_back(&self) -> bool {
        self.barrier
            .find(&mut self.barrier.ledger.lock().unwrap(), &self.id)
            .ok()
            .flatten()
            .is_some_and(|(task, _)| {
                task.writes
                    .last()
                    .is_some_and(|last| last.stage == "rollback-instance" && last.finished)
            })
    }

    pub(super) fn finish(
        &self,
        result: Result<serde_json::Value, (&str, &str, &str)>,
    ) -> io::Result<()> {
        let result = match result {
            Ok(result) => Ok(to_raw_value(&result)?),
            Err(error) => Err(error),
        };
        self.update(false, |task| match result {
            Ok(raw) => {
                task.state = State::Succeeded;
                task.stage = "completed".into();
                task.result = Some(raw);
            }
            Err((effect, code, message)) => {
                task.state = if effect.is_empty() {
                    State::Unknown
                } else {
                    State::Failed
                };
                if effect == "not-dispatched" {
                    task.stage = "preflight-rejected".into();
                }
                task.effect = effect.into();
                task.error_code = code.into();
                task.message = message.into();
            }
        })
    }

    pub(super) fn check_running(&self) -> io::Result<()> {
        if self.cancel.is_cancelled() {
            Err(io::ErrorKind::Interrupted.into())
        } else {
            Ok(())
        }
    }

    pub(super) async fn cancelled(&self) {
        self.cancel.cancelled().await;
    }

    pub(super) fn request_cancel(&self) -> io::Result<()> {
        let mut ledger = self.barrier.ledger.lock().unwrap();
        // A local shutdown still stops the next write if persisting the flag fails.
        let result = self.barrier.cancel_locked(&mut ledger, &self.id);
        self.cancel.cancel();
        result
    }

    fn update(&self, starting: bool, update: impl FnOnce(&mut Task)) -> io::Result<()> {
        let mut ledger = self.barrier.ledger.lock().unwrap();
        if starting {
            self.check_running()?;
        }
        let (mut task, _) = self
            .barrier
            .find(&mut ledger, &self.id)?
            .filter(|(task, _)| task.state == State::Running && task.resolution.is_none())
            .ok_or_else(|| io::Error::other("数据库部署任务不可更新"))?;
        update(&mut task);
        task.updated_at = stamp();
        self.barrier.save(&task)
    }
}

impl Drop for Active {
    fn drop(&mut self) {
        self.barrier.ledger.lock().unwrap().active.remove(&self.id);
    }
}

impl ProvisionBarrier {
    pub(crate) fn new(path: PathBuf) -> Self {
        Self {
            path,
            targets: Reservations::default(),
            submissions: Mutex::default(),
            ledger: Mutex::default(),
        }
    }

    pub(crate) fn initialize(&self) -> io::Result<()> {
        let ledger = self.ledger.lock().unwrap();
        if !self.path.try_exists()? && ledger.observed.is_empty() {
            fs::DirBuilder::new()
                .mode(0o700)
                .recursive(true)
                .create(&self.path)?;
        }
        task_records::visit(&self.path, LIMIT, |_| Ok(()))
    }

    pub(super) async fn serialize_submission(
        &self,
        id: &str,
        cancel: &CancellationToken,
    ) -> io::Result<OwnedMutexGuard<()>> {
        let lock = {
            let mut pending = self.submissions.lock().unwrap();
            pending.retain(|_, lock| lock.strong_count() > 0);
            let lock = pending.entry(id.into()).or_default();
            lock.upgrade().unwrap_or_else(|| {
                let created = Arc::new(AsyncMutex::new(()));
                *lock = Arc::downgrade(&created);
                created
            })
        };
        tokio::select! {
            biased;
            _ = cancel.cancelled() => Err(io::ErrorKind::Interrupted.into()),
            guard = lock.lock_owned() => Ok(guard),
        }
    }

    pub(super) fn existing(&self, identity: &Identity) -> io::Result<Option<Task>> {
        Ok(self
            .find(&mut self.ledger.lock().unwrap(), &identity.id)?
            .map(|(task, _)| task))
    }

    pub(super) fn admit(
        self: &Arc<Self>,
        task: Task,
        cancel: &CancellationToken,
    ) -> io::Result<Admission> {
        let mut ledger = self.ledger.lock().unwrap();
        let mut previous = None;
        let mut conflict = false;
        self.visit(&mut ledger, |current, _| {
            if current.identity.id == task.identity.id {
                previous = Some(current);
            } else {
                conflict |= current.blocks(&task.instance_id, &task.instance_name);
            }
        })?;
        if let Some(previous) = previous {
            return Ok(Admission::Existing(previous));
        }
        if cancel.is_cancelled() {
            return Err(io::ErrorKind::Interrupted.into());
        }
        if conflict {
            return Err(io::ErrorKind::WouldBlock.into());
        }
        self.save(&task)?;
        ledger.observed.insert(task.identity.id.clone());
        // The invocation token only authorizes admission. The accepted task
        // has its own cancellation token after the receipt is durable.
        let cancel = CancellationToken::new();
        ledger
            .active
            .insert(task.identity.id.clone(), cancel.clone());
        let execution = Active {
            barrier: self.clone(),
            id: task.identity.id.clone(),
            cancel,
        };
        Ok(Admission::Accepted(execution, task))
    }

    pub(super) fn inspect(&self, reference: &Reference) -> io::Result<Option<Task>> {
        let id = self.reference_id(reference)?;
        self.checked_task(&mut self.ledger.lock().unwrap(), &id, reference)
    }

    pub(super) fn cancel(&self, reference: &Reference) -> io::Result<()> {
        let id = self.reference_id(reference)?;
        let mut ledger = self.ledger.lock().unwrap();
        if reference.request_id.is_empty()
            || self.checked_task(&mut ledger, &id, reference)?.is_none()
        {
            return Err(io::Error::from(io::ErrorKind::InvalidInput));
        }
        self.cancel_locked(&mut ledger, &id)
    }

    pub(super) fn seal(&self, mut task: Task) -> io::Result<Task> {
        let mut ledger = self.ledger.lock().unwrap();
        let reference = task.identity.reference(DOMAIN);
        if let Some(previous) = self.checked_task(&mut ledger, &task.identity.id, &reference)? {
            return Ok(previous);
        }
        // A missing ledger cannot provide negative evidence. It must have
        // been initialized by the owner and passed the complete scan above.
        if !self.path.symlink_metadata()?.is_dir() {
            return Err(io::Error::other("数据库部署任务目录身份无效"));
        }
        task.state = State::Failed;
        task.stage = "not-accepted".into();
        task.effect = "not-dispatched".into();
        task.error_code = "database-provision-not-accepted".into();
        task.message =
            "已核实原提交未被受理、业务变更未执行；原请求已封存，请修正参数后使用新的请求编号"
                .into();
        self.save(&task)?;
        ledger.observed.insert(task.identity.id.clone());
        Ok(task)
    }

    pub(super) fn publish_resolution(
        &self,
        expected: &Task,
        mut resolution: Resolution,
        effect: String,
    ) -> io::Result<()> {
        let mut ledger = self.ledger.lock().unwrap();
        let (task, mut document) = self
            .find(&mut ledger, &expected.identity.id)?
            .ok_or(io::ErrorKind::NotFound)?;
        if !resolution.matches(&task.identity)
            || task.state != expected.state
            || task.updated_at != expected.updated_at
            || ledger.active.contains_key(&task.identity.id)
        {
            return Err(io::Error::from(io::ErrorKind::WouldBlock));
        }
        if let Some(saved) = task.resolution {
            resolution.effect.clone_from(&saved.effect);
            return if resolution == saved {
                Ok(())
            } else {
                Err(io::Error::from(io::ErrorKind::AlreadyExists))
            };
        }
        resolution.effect = effect;
        document.patch([("resolution", resolution)])
    }

    fn reference_id(&self, reference: &Reference) -> io::Result<String> {
        if reference.domain != DOMAIN
            || (!reference.request_id.is_empty() && !hex_id(&reference.request_id))
        {
            return Err(io::Error::from(io::ErrorKind::InvalidInput));
        }
        if reference.id.is_empty() && !reference.request_id.is_empty() {
            return Ok(task_records::id_for_request(DOMAIN, &reference.request_id));
        }
        if !hex_id(&reference.id) {
            return Err(io::Error::from(io::ErrorKind::InvalidInput));
        }
        Ok(reference.id.clone())
    }

    fn checked_task(
        &self,
        ledger: &mut Ledger,
        id: &str,
        reference: &Reference,
    ) -> io::Result<Option<Task>> {
        let task = self.find(ledger, id)?.map(|(task, _)| task);
        if task
            .as_ref()
            .is_some_and(|task| !task.identity.matches(reference))
        {
            return Err(io::Error::from(io::ErrorKind::InvalidInput));
        }
        Ok(task)
    }

    fn cancel_locked(&self, ledger: &mut Ledger, id: &str) -> io::Result<()> {
        let (task, mut document) = self.find(ledger, id)?.ok_or(io::ErrorKind::NotFound)?;
        if !task.cancel_requested {
            document.patch([
                ("cancelRequested", serde_json::json!(true)),
                ("updatedAt", serde_json::json!(stamp())),
            ])?;
        }
        if let Some(cancel) = ledger.active.get(id) {
            cancel.cancel();
        }
        Ok(())
    }

    fn find(&self, ledger: &mut Ledger, id: &str) -> io::Result<Option<(Task, Document)>> {
        let mut found = None;
        self.visit(ledger, |task, document| {
            if task.identity.id == id {
                found = Some((task, document));
            }
        })?;
        Ok(found)
    }

    fn visit(&self, ledger: &mut Ledger, mut visit: impl FnMut(Task, Document)) -> io::Result<()> {
        let mut observed = HashSet::new();
        task_records::visit(&self.path, LIMIT, |mut document| {
            let mut task: Task = document.decode()?;
            document.check_id(DOMAIN, &task.identity.id, &task.identity.request_id)?;
            if !hex_id(&task.identity.digest)
                || !task.instance_id.is_empty() && !hex_id(&task.instance_id)
                || task.resolution.as_ref().is_some_and(|resolution| {
                    task.state == State::Running || !resolution.matches(&task.identity)
                })
            {
                return Err(io::Error::other("数据库部署任务或核实证据身份无效"));
            }
            if task.state == State::Running && !ledger.active.contains_key(&task.identity.id) {
                document.mark_interrupted(
                    "database-provision-interrupted",
                    "面板重启中断了数据库部署，结果未确认，禁止自动重投",
                )?;
                task = document.decode()?;
            }
            observed.insert(task.identity.id.clone());
            visit(task, document);
            Ok(())
        })?;
        if !ledger.observed.is_subset(&observed) {
            return Err(io::Error::other("数据库部署任务目录不完整"));
        }
        ledger.observed = observed;
        Ok(())
    }

    fn save(&self, task: &Task) -> io::Result<()> {
        let body = serde_json::to_vec(task)?;
        if body.len() as u64 > LIMIT {
            return Err(io::Error::other("数据库部署记录过长"));
        }
        task_records::write(&self.path.join(format!("{}.json", task.identity.id)), &body)
    }
}

impl ContainerProvisionGuard for ProvisionBarrier {
    fn try_reserve(&self, id: &str, name: &str) -> Option<Reservation<'_>> {
        let mut keys = Vec::new();
        if !id.is_empty() {
            keys.push(format!("id:{id}"));
        }
        if !name.is_empty() {
            keys.push(format!("name:{name}"));
        }
        self.targets.try_acquire(keys)
    }

    fn blocks(&self, id: &str, name: &str) -> io::Result<bool> {
        let mut blocked = false;
        self.visit(&mut self.ledger.lock().unwrap(), |task, _| {
            blocked |= task.blocks(id, name);
        })?;
        Ok(blocked)
    }
}

fn stamp() -> String {
    OffsetDateTime::now_utc()
        .format(&Rfc3339)
        .expect("current UTC time")
}
