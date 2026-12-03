use super::{
    CONFLICT, Error, INTERRUPTED, ImportTask, Input, LARGE, PACKAGE_LIMIT, Result, STORAGE, Skill,
    State, TIMEOUT, TIMEOUT_ERROR, fs, git,
    package::{Budget, Builder},
};
use nix::fcntl::{Flock, renameat};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    ffi::{OsStr, OsString},
    fs::{self as disk, File},
    io::ErrorKind,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, MutexGuard},
    time::{Duration, SystemTime},
};
use tokio::{
    sync::Semaphore,
    time::{Instant, sleep_until},
};
use tokio_util::{sync::CancellationToken, task::TaskTracker};

const CONFIG_LIMIT: usize = 16 << 20;
const HISTORY: usize = 128;
const QUEUE: usize = 32;
const CAPACITY: Error = Error::new(409, "skill-config-limit", "技能登记容量达到上限");
const INVALID: Error = Error::new(503, "invalid-skill-config", "技能配置文件格式或版本无效");
const MISSING: Error = Error::new(404, "import-not-found", "技能导入任务不存在");
const CLOSED: Error = Error::new(503, "skill-store-closed", "技能存储已关闭");

#[derive(Clone, Serialize, Deserialize)]
struct SavedImport {
    #[serde(flatten)]
    task: ImportTask,
    input: Input,
    canonical: String,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Document {
    version: u8,
    skills: Vec<Skill>,
    imports: Vec<SavedImport>,
}

impl Document {
    fn validate(&mut self) -> Result<()> {
        if self.version != 1 {
            return Err(INVALID);
        }
        let mut revisions = HashMap::new();
        for skill in &self.skills {
            let last = revisions.entry(skill.id.as_str()).or_insert(0i64);
            if !fs::valid_id(&skill.id, "skill-")
                || last.checked_add(1) != Some(skill.revision)
                || !fs::hex(&skill.digest, 64)
            {
                return Err(Error::new(
                    503,
                    "invalid-skill-config",
                    "技能配置包含无效修订",
                ));
            }
            *last = skill.revision;
        }
        let mut ids = HashSet::new();
        let mut requests = HashSet::new();
        for saved in &mut self.imports {
            let task = &saved.task;
            if !fs::valid_id(&task.id, "import-")
                || !crate::harness::state::valid_request_id(&task.request_id)
                || !ids.insert(task.id.as_str())
                || !requests.insert(task.request_id.as_str())
            {
                return Err(Error::new(503, "invalid-skill-config", "技能导入记录无效"));
            }
            saved.input.credential.clear();
        }
        Ok(())
    }

    fn get(&self, id: &str, revision: i64) -> Result<&Skill> {
        let latest = self
            .skills
            .iter()
            .rev()
            .find(|skill| skill.id == id)
            .ok_or_else(|| Error::new(404, "skill-not-found", "技能不存在"))?;
        if revision == 0 || revision == latest.revision {
            return Ok(latest);
        }
        self.skills
            .iter()
            .find(|skill| skill.id == id && skill.revision == revision)
            .ok_or_else(|| Error::new(404, "skill-revision-not-found", "技能修订不存在"))
    }

    fn import(&self, id: &str) -> Result<usize> {
        self.imports
            .iter()
            .position(|item| item.task.id == id)
            .ok_or(MISSING)
    }
}

struct Inner {
    doc: Document,
    lock: Option<Flock<File>>,
    closed: bool,
    faulted: bool,
    jobs: HashMap<String, CancellationToken>,
}

pub(crate) struct Store {
    config: File,
    name: OsString,
    root: PathBuf,
    inner: Mutex<Inner>,
    slot: Semaphore,
    tasks: TaskTracker,
}

struct Stage {
    id: String,
    path: PathBuf,
}
impl Drop for Stage {
    fn drop(&mut self) {
        let _ = disk::remove_dir_all(&self.path);
    }
}

pub(crate) struct Archive {
    stage: Stage,
    pub(crate) file: File,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Page {
    items: Vec<ImportTask>,
    next_cursor: String,
    has_more: bool,
}

impl Store {
    pub(crate) fn open(config: &Path, root: &Path) -> Result<Self> {
        let name = config.file_name().ok_or(INVALID)?.to_owned();
        let directory = fs::directory(config.parent().ok_or(INVALID)?, true)?;
        for path in [
            root.to_owned(),
            root.join(".staging"),
            root.join("packages"),
        ] {
            fs::directory(&path, true)?;
        }
        let mut lock_name = name.clone();
        lock_name.push(".lock");
        let lock = fs::lock(&directory, &lock_name)?;
        let mut doc = match fs::regular(&directory, &name) {
            Ok(file) => {
                let raw = fs::read(file, CONFIG_LIMIT).map_err(|_| STORAGE)?;
                serde_json::from_slice::<Document>(&raw).map_err(|_| INVALID)?
            }
            Err(error) if error.kind() == ErrorKind::NotFound => Document {
                version: 1,
                skills: vec![],
                imports: vec![],
            },
            Err(_) => return Err(STORAGE),
        };
        doc.validate()?;
        let mut recovered = false;
        for entry in &mut doc.imports {
            if entry.task.pending() {
                entry.task.fail(
                    State::Interrupted,
                    Error::new(
                        503,
                        "import-interrupted",
                        "技能导入因面板重启中断，请重新提交",
                    ),
                );
                entry.task.ended_at = stamp()?;
                recovered = true;
            }
        }
        if recovered {
            write(&directory, &name, &doc)?;
        }
        if let Ok(entries) = disk::read_dir(root.join(".staging")) {
            for entry in entries.flatten() {
                if entry
                    .file_name()
                    .to_str()
                    .is_some_and(|name| fs::valid_id(name, "import-"))
                    && entry.file_type().is_ok_and(|kind| kind.is_dir())
                {
                    let _ = disk::remove_dir_all(entry.path());
                }
            }
        }
        Ok(Self {
            config: directory,
            name,
            root: root.to_owned(),
            inner: Mutex::new(Inner {
                doc,
                lock: Some(lock),
                closed: false,
                faulted: false,
                jobs: HashMap::new(),
            }),
            slot: Semaphore::new(1),
            tasks: TaskTracker::new(),
        })
    }

    fn ready(&self) -> Result<MutexGuard<'_, Inner>> {
        let inner = self.inner.lock().map_err(|_| STORAGE)?;
        if inner.closed {
            return Err(CLOSED);
        }
        if inner.faulted {
            return Err(STORAGE);
        }
        Ok(inner)
    }

    pub(crate) fn list(&self) -> Result<Vec<Skill>> {
        let inner = self.ready()?;
        let latest: BTreeMap<_, _> = inner
            .doc
            .skills
            .iter()
            .map(|skill| (&skill.id, skill))
            .collect();
        let mut skills: Vec<_> = latest.into_values().cloned().collect();
        skills.sort_by(|a, b| a.manifest.name.cmp(&b.manifest.name));
        Ok(skills)
    }

    pub(crate) fn get(&self, id: &str, revision: i64) -> Result<Skill> {
        self.ready()?.doc.get(id, revision).cloned()
    }

    pub(crate) fn enabled_revision(&self, id: &str, revision: i64) -> Result<Skill> {
        let inner = self.ready()?;
        if !inner.doc.get(id, 0)?.enabled {
            return Err(Error::new(409, "skill-disabled", "技能已停用"));
        }
        inner.doc.get(id, revision).cloned()
    }

    pub(crate) fn change(&self, id: &str, expected: i64, enabled: Option<bool>) -> Result<Skill> {
        let mut inner = self.ready()?;
        let mut skill = inner.doc.get(id, 0)?.clone();
        if skill.revision != expected {
            return Err(CONFLICT);
        }
        let mut next = inner.doc.clone();
        match enabled {
            Some(enabled) if enabled == skill.enabled => return Ok(skill),
            Some(enabled) => {
                skill.revision = skill.revision.checked_add(1).ok_or(CAPACITY)?;
                skill.created_at = stamp()?;
                skill.enabled = enabled;
                next.skills.push(skill.clone());
            }
            None => next.skills.retain(|skill| skill.id != id),
        }
        self.save(&mut inner, next)?;
        Ok(skill)
    }

    pub(crate) fn read_file(
        &self,
        id: &str,
        revision: i64,
        name: &str,
        limit: usize,
    ) -> Result<Vec<u8>> {
        fs::relative(name)?;
        if limit == 0 || limit > PACKAGE_LIMIT {
            return Err(Error::new(400, "invalid-limit", "技能读取限额无效"));
        }
        let skill = self.get(id, revision)?;
        let entry = skill
            .files
            .iter()
            .find(|file| file.path == name)
            .ok_or_else(|| Error::new(404, "skill-file-not-found", "技能文件不存在"))?;
        if entry.size > limit as u64 {
            return Err(LARGE);
        }
        let path = self.root.join("packages").join(skill.digest).join(name);
        let raw = fs::open_file(&path)
            .and_then(|file| fs::read(file, limit))
            .map_err(|_| STORAGE)?;
        if format!("{:x}", Sha256::digest(&raw)) != entry.digest {
            return Err(Error::new(
                503,
                "skill-content-changed",
                "技能包内容与不可变修订不一致",
            ));
        }
        Ok(raw)
    }

    pub(crate) fn imports(&self, cursor: &str, limit: usize) -> Result<Page> {
        let inner = self.ready()?;
        let offset = if cursor.is_empty() {
            0
        } else {
            cursor
                .parse::<usize>()
                .ok()
                .filter(|&value| value <= inner.doc.imports.len())
                .ok_or_else(|| Error::new(400, "invalid-cursor", "技能导入分页游标无效"))?
        };
        let has_more = inner.doc.imports.len() - offset > limit;
        let items = inner
            .doc
            .imports
            .iter()
            .rev()
            .skip(offset)
            .take(limit)
            .map(|item| item.task.clone())
            .collect();
        Ok(Page {
            items,
            next_cursor: if has_more {
                (offset + limit).to_string()
            } else {
                String::new()
            },
            has_more,
        })
    }

    pub(crate) fn get_import(&self, id: &str) -> Result<ImportTask> {
        let inner = self.ready()?;
        Ok(inner.doc.imports[inner.doc.import(id)?].task.clone())
    }

    pub(crate) fn delete_import(&self, id: &str) -> Result<ImportTask> {
        let mut inner = self.ready()?;
        let index = inner.doc.import(id)?;
        if inner.doc.imports[index].task.pending() {
            return Err(Error::new(
                409,
                "import-not-finished",
                "导入任务尚未结束，不能删除记录",
            ));
        }
        let mut next = inner.doc.clone();
        let item = next.imports.remove(index).task;
        self.save(&mut inner, next)?;
        Ok(item)
    }

    pub(crate) fn cancel_import(&self, id: &str) -> Result<ImportTask> {
        let mut inner = self.ready()?;
        let index = inner.doc.import(id)?;
        let mut task = inner.doc.imports[index].task.clone();
        if task.pending() && task.cancel_requested_at.is_empty() {
            task.cancel_requested_at = stamp()?;
            if task.state == State::Queued {
                task.state = State::Cancelled;
                task.ended_at.clone_from(&task.cancel_requested_at);
            }
            let mut next = inner.doc.clone();
            next.imports[index].task = task.clone();
            self.save(&mut inner, next)?;
        }
        if let Some(job) = inner.jobs.get(id) {
            job.cancel();
        }
        Ok(task)
    }

    fn stage(&self) -> Result<Stage> {
        let id = fs::id("import-")?;
        let path = self.root.join(".staging").join(&id);
        fs::directory(&path, true)?;
        Ok(Stage { id, path })
    }

    pub(crate) fn archive(&self) -> Result<Archive> {
        let stage = self.stage()?;
        let file = fs::create_file(&stage.path.join("source.zip"))?;
        Ok(Archive { stage, file })
    }

    pub(crate) fn start(
        self: &Arc<Self>,
        mut input: Input,
        archive: Option<(Archive, String)>,
        request_cancel: CancellationToken,
    ) -> Result<(ImportTask, bool)> {
        input.validate()?;
        if request_cancel.is_cancelled() {
            return Err(INTERRUPTED);
        }
        let (stage, digest) = match (input.is_zip(), archive) {
            (true, Some((archive, digest))) => (archive.stage, digest),
            (true, None) => return Err(Error::new(400, "missing-zip", "ZIP 导入必须提供上传内容")),
            (false, Some(_)) => {
                return Err(Error::new(
                    400,
                    "unexpected-zip",
                    "该导入类型不接受 ZIP 上传",
                ));
            }
            (false, None) => (self.stage()?, String::new()),
        };
        let credential = std::mem::take(&mut input.credential);
        let canonical = canonical(&input, &digest)?;
        let mut inner = self.ready()?;
        if request_cancel.is_cancelled() {
            return Err(INTERRUPTED);
        }
        if let Some(saved) = inner
            .doc
            .imports
            .iter()
            .find(|saved| saved.task.request_id == input.request_id)
        {
            if saved.canonical != canonical {
                return Err(Error::new(
                    409,
                    "request-conflict",
                    "该请求标识已用于不同的技能导入",
                ));
            }
            return Ok((saved.task.clone(), true));
        }
        if inner
            .doc
            .imports
            .iter()
            .filter(|saved| saved.task.pending())
            .count()
            >= QUEUE
        {
            return Err(Error::new(429, "import-queue-full", "技能导入队列已满"));
        }
        if !input.skill_id.is_empty()
            && inner.doc.get(&input.skill_id, 0)?.revision != input.expected_revision
        {
            return Err(CONFLICT);
        }
        let task = ImportTask {
            id: stage.id.clone(),
            request_id: input.request_id.clone(),
            state: State::Queued,
            source: input.source.clone(),
            created_at: stamp()?,
            started_at: String::new(),
            ended_at: String::new(),
            cancel_requested_at: String::new(),
            skill_id: input.skill_id.clone(),
            revision: 0,
            error: None,
        };
        let mut next = inner.doc.clone();
        next.imports.push(SavedImport {
            task: task.clone(),
            input,
            canonical,
        });
        self.save(&mut inner, next)?;
        let budget = Budget {
            cancelled: CancellationToken::new(),
            deadline: Instant::now() + TIMEOUT,
        };
        inner
            .jobs
            .insert(stage.id.clone(), budget.cancelled.clone());
        let store = self.clone();
        self.tasks.spawn(async move {
            let result = store.run(&stage, credential, budget).await;
            let _ = tokio::task::spawn_blocking(move || store.finish(&stage, result)).await;
        });
        Ok((task, false))
    }

    async fn run(&self, stage: &Stage, credential: String, budget: Budget) -> Result<Skill> {
        let _slot = tokio::select! {
            biased;
            () = budget.cancelled.cancelled() => return Err(INTERRUPTED),
            () = sleep_until(budget.deadline) => return Err(TIMEOUT_ERROR),
            slot = self.slot.acquire() => slot.map_err(|_| CLOSED)?,
        };
        let input = {
            let mut inner = self.ready()?;
            let index = inner.doc.import(&stage.id)?;
            let mut next = inner.doc.clone();
            let item = &mut next.imports[index];
            if item.task.state != State::Queued || !item.task.cancel_requested_at.is_empty() {
                return Err(INTERRUPTED);
            }
            item.task.state = State::Running;
            item.task.started_at = stamp()?;
            let input = item.input.clone();
            self.save(&mut inner, next)?;
            input
        };
        budget.check()?;
        let mut source = input.source;
        let checkout = stage.path.join("checkout");
        if source.kind == "git" {
            source.commit = git::fetch(&source, &credential, &checkout, &budget).await?;
        }
        drop(credential);
        let stage = stage.path.clone();
        tokio::task::spawn_blocking(move || {
            let destination = stage.join("package");
            fs::directory(&destination, true)?;
            let mut builder = Builder::default();
            if source.kind == "zip" {
                builder.archive(&stage.join("source.zip"), &destination, &budget)?;
            } else {
                let selected = if source.kind == "git" {
                    checkout
                } else {
                    PathBuf::from(&source.path)
                };
                builder.directory(&selected.join(&source.subdirectory), &destination, &budget)?;
            }
            let (manifest, digest) = builder.finish(&destination, &budget)?;
            budget.check()?;
            let (id, revision) = if input.skill_id.is_empty() {
                (fs::id("skill-")?, 1)
            } else {
                (
                    input.skill_id,
                    input.expected_revision.checked_add(1).ok_or(CAPACITY)?,
                )
            };
            Ok(Skill {
                id,
                revision,
                created_at: stamp()?,
                enabled: input.enabled,
                source,
                manifest,
                digest,
                bytes: builder.bytes as u64,
                files: builder.files,
            })
        })
        .await
        .map_err(|_| Error::new(500, "import-failed", "技能导入异常终止"))?
    }

    fn finish(&self, stage: &Stage, result: Result<Skill>) {
        let Ok(mut inner) = self.inner.lock() else {
            return;
        };
        inner.jobs.remove(&stage.id);
        if inner.faulted {
            return;
        }
        let Ok(index) = inner.doc.import(&stage.id) else {
            return;
        };
        let mut next = inner.doc.clone();
        let entry = &mut next.imports[index];
        if !entry.task.pending() {
            return;
        }
        let Ok(at) = stamp() else {
            inner.faulted = true;
            return;
        };
        entry.task.ended_at = at;
        if !entry.task.cancel_requested_at.is_empty() {
            entry.task.state = State::Cancelled;
        } else if inner.closed {
            entry.task.fail(State::Interrupted, INTERRUPTED);
        } else {
            match result {
                Err(error) => entry.task.fail(State::Failed, error),
                Ok(skill)
                    if !entry.input.skill_id.is_empty()
                        && !inner.doc.get(&skill.id, 0).is_ok_and(|latest| {
                            latest.revision == entry.input.expected_revision
                        }) =>
                {
                    entry.task.fail(
                        State::Failed,
                        Error::new(
                            409,
                            "skill-revision-conflict",
                            "导入期间技能修订已变化，请重新导入",
                        ),
                    );
                }
                Ok(skill) => match self.publish_package(stage, &skill.digest) {
                    Ok(()) => {
                        entry.task.state = State::Succeeded;
                        entry.task.skill_id.clone_from(&skill.id);
                        entry.task.source = skill.source.clone();
                        entry.task.revision = skill.revision;
                        next.skills.push(skill);
                    }
                    Err(error) => entry.task.fail(State::Failed, error),
                },
            }
        }
        if self
            .save(&mut inner, next)
            .is_err_and(|error| error.code == CAPACITY.code)
        {
            let mut failed = inner.doc.clone();
            let task = &mut failed.imports[index].task;
            task.fail(State::Failed, CAPACITY);
            task.ended_at = stamp().unwrap_or_default();
            let _ = self.save(&mut inner, failed);
        }
    }

    // Call while holding inner so retention cannot remove a reused package before registration.
    fn publish_package(&self, stage: &Stage, digest: &str) -> Result<()> {
        let parent = fs::directory(&self.root.join("packages"), false)?;
        if fs::subdirectory(&parent, OsStr::new(digest), false).is_err() {
            let source = fs::directory(&stage.path, false)?;
            renameat(&source, "package", &parent, digest).map_err(|_| STORAGE)?;
        }
        parent.sync_all().map_err(|_| STORAGE)
    }

    fn save(&self, inner: &mut Inner, mut next: Document) -> Result<()> {
        while next.imports.len() > HISTORY && !next.imports[0].task.pending() {
            next.imports.remove(0);
        }
        match write(&self.config, &self.name, &next) {
            Ok(()) => {
                self.prune_packages(&next);
                inner.doc = next;
                Ok(())
            }
            Err(error) => {
                if error.code == "skill-storage-uncertain" {
                    inner.doc = next;
                }
                if error.code != CAPACITY.code {
                    inner.faulted = true;
                }
                Err(error)
            }
        }
    }

    fn prune_packages(&self, doc: &Document) {
        let referenced: HashSet<_> = doc
            .skills
            .iter()
            .map(|skill| skill.digest.as_str())
            .collect();
        let root = self.root.join("packages");
        if fs::directory(&root, false).is_err() {
            return;
        }
        let Ok(entries) = disk::read_dir(root) else {
            return;
        };
        for entry in entries.flatten() {
            let name = entry.file_name();
            if !name
                .to_str()
                .is_some_and(|name| fs::hex(name, 64) && !referenced.contains(name))
            {
                continue;
            }
            if disk::symlink_metadata(entry.path())
                .ok()
                .filter(|info| info.is_dir())
                .and_then(|info| info.modified().ok())
                .and_then(|time| SystemTime::now().duration_since(time).ok())
                .is_some_and(|age| age >= Duration::from_secs(3600))
            {
                let _ = disk::remove_dir_all(entry.path());
            }
        }
    }

    pub(crate) async fn close(&self) {
        if let Ok(mut inner) = self.inner.lock() {
            inner.closed = true;
            for job in inner.jobs.values() {
                job.cancel();
            }
            self.tasks.close();
        }
        self.tasks.wait().await;
        if let Ok(mut inner) = self.inner.lock() {
            inner.lock.take();
        }
    }
}

fn canonical(input: &Input, digest: &str) -> Result<String> {
    #[derive(Serialize)]
    struct Canonical<'a> {
        input: &'a Input,
        #[serde(rename = "zipDigest", skip_serializing_if = "str::is_empty")]
        digest: &'a str,
    }
    let encoded = serde_json::to_string(&Canonical { input, digest }).map_err(|_| STORAGE)?;
    Ok(elysian_go_compat::escape_json_for_go(&encoded))
}

fn stamp() -> Result<String> {
    crate::harness::state::stamp().map_err(|_| STORAGE)
}

fn write(dir: &File, name: &OsStr, doc: &Document) -> Result<()> {
    let bytes = serde_json::to_vec(doc).map_err(|_| CAPACITY)?;
    if bytes.len() > CONFIG_LIMIT {
        return Err(CAPACITY);
    }
    fs::replace(dir, name, &bytes).map_err(|error| match error {
        fs::ReplaceError::BeforeRename(error) => error,
        fs::ReplaceError::DirectorySync => Error::new(
            503,
            "skill-storage-uncertain",
            "技能配置写入后的同步未确认，请重新读取状态",
        ),
    })
}

#[cfg(test)]
mod tests;
