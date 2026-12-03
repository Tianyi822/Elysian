use super::{
    Entry, Error, GLOBAL_BYTES, TASK_BYTES, VIEW_BYTES, Version,
    archive::{self, Content, Entries},
    check_cancel, valid_task, validate_path,
};
use crate::harness::state::tool_execution::FileContent;
use nix::{
    dir::Dir,
    errno::Errno,
    fcntl::{AtFlags, Flock, FlockArg, OFlag, open, openat, renameat},
    sys::stat::{Mode, fchmod, fstatat, mkdirat},
    unistd::{UnlinkatFlags, geteuid, unlinkat},
};
use std::{
    ffi::OsStr,
    fs::File,
    io::{self, Read, Seek, Write},
    os::{fd::OwnedFd, unix::fs::MetadataExt},
    path::{Component, Path, PathBuf},
    time::Duration,
};
use tokio_util::sync::CancellationToken;

const LOCK: &str = ".lock";
const DIRECTORY: OFlag = OFlag::O_RDONLY
    .union(OFlag::O_DIRECTORY)
    .union(OFlag::O_CLOEXEC)
    .union(OFlag::O_NOFOLLOW);
const DIR_MODE: Mode = Mode::S_IRWXU;
const FILE_MODE: Mode = Mode::S_IRUSR.union(Mode::S_IWUSR);

pub struct Store {
    root: PathBuf,
}

pub(super) enum Change<'a> {
    Write(&'a str, &'a mut dyn Read),
    Delete(&'a str),
    Copy {
        source: &'a str,
        target: &'a str,
        remove_source: bool,
    },
    Import(&'a File),
}

impl Store {
    pub fn new(root: PathBuf) -> Self {
        Self { root }
    }

    pub(crate) fn path(&self) -> &Path {
        &self.root
    }

    pub(crate) fn temporary(&self, cancel: &CancellationToken) -> io::Result<File> {
        let (root, _lock) = self.lock(cancel)?;
        anonymous_stage(&root)
    }

    pub(crate) fn export(
        &self,
        current: Option<&Version>,
        cancel: &CancellationToken,
    ) -> io::Result<File> {
        let (root, _lock) = self.lock(cancel)?;
        let mut output = anonymous_stage(&root)?;
        if let Some(current) = current {
            let file = version_file(&root, current)?;
            let (_, entries) = load(&file, current, cancel)?;
            archive::write(&mut output, &entries, None, cancel)?;
        } else {
            archive::write(&mut output, &Entries::new(), None, cancel)?;
        }
        output.rewind()?;
        Ok(output)
    }

    pub(crate) fn prepare_import(
        &self,
        task: &str,
        current: Option<&Version>,
        input: &File,
        cancel: &CancellationToken,
    ) -> io::Result<Version> {
        self.prepare(task, current, Change::Import(input), cancel)
    }

    pub(crate) fn clone_workflow_parent(
        &self,
        parent: &Version,
        child: &str,
        cancel: &CancellationToken,
    ) -> io::Result<Version> {
        if !valid_task(child) || child == parent.task_id {
            return Err(Error::conflict().into());
        }
        let (root, _lock) = self.lock(cancel)?;
        let version = version_file(&root, parent)?;
        let (_, entries) = load(&version, parent, cancel)?;
        let (_, last) = usage(&root, child, cancel)?;
        if last != 0 {
            return Err(Error::conflict().into());
        }
        let result = publish(&root, child, None, &entries, last, cancel);
        if result.is_err() {
            unlink_if_present(&root, &format!("{child}.sequence"))?;
            nix::unistd::fsync(&root)?;
        }
        result
    }

    pub(crate) fn merge_workflow_branches(
        &self,
        task: &str,
        parent: Option<&Version>,
        node: &str,
        children: &[(i64, Version)],
        cancel: &CancellationToken,
    ) -> io::Result<Option<Version>> {
        if children.is_empty() {
            return Ok(None);
        }
        if !valid_task(task) || !valid_task(node) || parent.is_some_and(|v| v.task_id != task) {
            return Err(Error::conflict().into());
        }
        let (root, _lock) = self.lock(cancel)?;
        let base = parent.map(|v| version_file(&root, v)).transpose()?;
        let mut merged = match (base.as_ref(), parent) {
            (Some(file), Some(version)) => load(file, version, cancel)?.1,
            _ => Entries::new(),
        };
        let baseline: std::collections::HashMap<_, _> = merged
            .iter()
            .map(|(path, content)| (path.clone(), content.entry.digest.clone()))
            .collect();
        let versions: Vec<_> = children
            .iter()
            .map(|(_, version)| version_file(&root, version))
            .collect::<io::Result<_>>()?;
        for ((ordinal, version), file) in children.iter().zip(&versions) {
            let (_, entries) = load(file, version, cancel)?;
            for (path, mut content) in entries {
                if baseline.get(&path) == Some(&content.entry.digest) {
                    continue;
                }
                let target = format!(".workflow/{node}/{ordinal}/{path}");
                validate_path(&target)?;
                content.entry.path = target.clone();
                if merged.insert(target, content).is_some() {
                    return Err(Error::new(
                        400,
                        "workspace_path_conflict",
                        "工作流分支文件与已有路径冲突",
                    )
                    .into());
                }
            }
            archive::verify_entries(&merged)?;
        }
        if merged.len() == baseline.len() {
            return Ok(None);
        }
        let (_, last) = usage(&root, task, cancel)?;
        publish(&root, task, parent, &merged, last, cancel).map(Some)
    }

    // Only the caller that prepared a version and observed a definite rollback may discard it.
    pub(crate) fn discard_workflow_candidate(
        &self,
        version: &Version,
        fresh_task: bool,
    ) -> io::Result<()> {
        if !version.valid() {
            return Err(Error::conflict().into());
        }
        let (root, _lock) = self.lock(&CancellationToken::new())?;
        let archive = version_name(version);
        unlink_if_present(&root, &archive)?;
        if fresh_task {
            unlink_if_present(&root, &format!("{}.sequence", version.task_id))?;
        }
        nix::unistd::fsync(&root)?;
        Ok(())
    }

    pub(super) fn read(
        &self,
        task: &str,
        current: Option<&Version>,
        path: &str,
        cancel: &CancellationToken,
    ) -> io::Result<(Version, Vec<Entry>, Vec<u8>)> {
        let Some(current) = current else {
            if !path.is_empty() {
                return Err(Error::missing_file().into());
            }
            return Ok((
                archive::describe(task, 0, 0, &Entries::new()),
                vec![],
                vec![],
            ));
        };
        let (root, _lock) = self.lock(cancel)?;
        let file = version_file(&root, current)?;
        let (version, entries) = load(&file, current, cancel)?;
        if path.is_empty() {
            let files = entries.into_values().map(|content| content.entry).collect();
            return Ok((version, files, vec![]));
        }
        let entry = entries.get(path).ok_or_else(Error::missing_file)?;
        if entry.entry.size > VIEW_BYTES {
            return Err(Error::quota("工作区文件超过单次读取上限").into());
        }
        Ok((version, vec![], archive::file_bytes(entry, cancel)?))
    }

    pub(super) fn preview(
        &self,
        current: Option<&Version>,
        path: &str,
        cancel: &CancellationToken,
    ) -> io::Result<Option<FileContent>> {
        let Some(current) = current else {
            return Ok(None);
        };
        let (root, _lock) = self.lock(cancel)?;
        let file = version_file(&root, current)?;
        let (_, entries) = load(&file, current, cancel)?;
        let Some(content) = entries.get(path) else {
            return Ok(None);
        };
        let entry = &content.entry;
        if entry.size > FileContent::TEXT_LIMIT {
            return Ok(Some(FileContent {
                bytes: Some(entry.size),
                digest: entry.digest.clone(),
                text: None,
            }));
        }
        let body = archive::file_bytes(content, cancel)?;
        Ok(Some(FileContent::from_bytes(&body)))
    }

    pub(super) fn prepare(
        &self,
        task: &str,
        current: Option<&Version>,
        change: Change<'_>,
        cancel: &CancellationToken,
    ) -> io::Result<Version> {
        if !valid_task(task) || current.is_some_and(|version| version.task_id != task) {
            return Err(
                Error::new(400, "workspace_invalid_version", "工作区任务标识或版本无效").into(),
            );
        }
        let (root, _lock) = self.lock(cancel)?;
        let base = current
            .map(|version| version_file(&root, version))
            .transpose()?;
        let mut entries = match (base.as_ref(), current) {
            (Some(base), Some(current)) => load(base, current, cancel)?.1,
            _ => Entries::new(),
        };
        let (used, last) = usage(&root, task, cancel)?;
        let mut upload;
        match change {
            Change::Write(path, body) => {
                upload = Stage::new(&root)?;
                let (size, digest) = archive::copy(
                    body,
                    &mut upload.file,
                    TASK_BYTES.min(GLOBAL_BYTES - used),
                    cancel,
                )?;
                entries.insert(
                    path.to_owned(),
                    Content {
                        entry: Entry {
                            path: path.to_owned(),
                            size,
                            digest,
                        },
                        file: &upload.file,
                        offset: 0,
                    },
                );
            }
            Change::Delete(path) => {
                if entries.remove(path).is_none() {
                    return Err(Error::missing_file().into());
                }
            }
            Change::Copy {
                source,
                target,
                remove_source,
            } => {
                if source == target {
                    return Err(
                        Error::new(400, "workspace_same_path", "源路径与目标路径相同").into(),
                    );
                }
                if entries.contains_key(target) {
                    return Err(Error::new(409, "workspace_target_exists", "目标文件已存在").into());
                }
                let mut content = if remove_source {
                    entries.remove(source)
                } else {
                    entries.get(source).cloned()
                }
                .ok_or_else(Error::missing_file)?;
                content.entry.path = target.to_owned();
                entries.insert(target.to_owned(), content);
            }
            Change::Import(input) => {
                if input.metadata()?.len() > (TASK_BYTES + (18 << 20)).min(GLOBAL_BYTES - used) {
                    return Err(Error::quota("工作区导入归档过大").into());
                }
                entries = archive::import(input, cancel)?;
            }
        }
        publish(&root, task, current, &entries, last, cancel)
    }

    fn lock(&self, cancel: &CancellationToken) -> io::Result<(OwnedFd, Flock<File>)> {
        check_cancel(cancel)?;
        let root = open_root(&self.root)?;
        let mut file = safe_open(&root, LOCK, OFlag::O_RDWR | OFlag::O_CREAT)?;
        let lock = loop {
            check_cancel(cancel)?;
            match Flock::lock(file, FlockArg::LockExclusiveNonblock) {
                Ok(lock) => break lock,
                Err((returned, Errno::EWOULDBLOCK)) => {
                    file = returned;
                    std::thread::sleep(Duration::from_millis(20));
                }
                Err((_, error)) => return Err(error.into()),
            }
        };
        let metadata = lock.metadata()?;
        let current = fstatat(&root, LOCK, AtFlags::AT_SYMLINK_NOFOLLOW).ok();
        if metadata.nlink() != 1
            || !current.is_some_and(|stat| {
                stat.st_ino == metadata.ino() && stat.st_dev as u64 == metadata.dev()
            })
        {
            return Err(Error::new(
                409,
                "workspace_lock_changed",
                "工作区锁文件已变化，请重新打开存储",
            )
            .into());
        }
        Ok((root, lock))
    }
}

fn unlink_if_present(root: &OwnedFd, name: &str) -> io::Result<()> {
    match unlinkat(root, name, UnlinkatFlags::NoRemoveDir) {
        Ok(()) | Err(Errno::ENOENT) => Ok(()),
        Err(error) => Err(error.into()),
    }
}

fn publish(
    root: &OwnedFd,
    task: &str,
    current: Option<&Version>,
    entries: &Entries<'_>,
    last: i64,
    cancel: &CancellationToken,
) -> io::Result<Version> {
    archive::verify_entries(entries)?;
    let revision = last.checked_add(1).ok_or_else(|| {
        Error::new(
            409,
            "workspace_revision_exhausted",
            "工作区版本数量已达到上限",
        )
    })?;
    let version = archive::describe(
        task,
        revision,
        current.map_or(0, |version| version.revision),
        entries,
    );
    let (used, _) = usage(root, task, cancel)?;
    let counter = revision.to_string();
    if counter.len() as u64 > GLOBAL_BYTES - used {
        return Err(Error::quota("工作区总存储已达到上限").into());
    }
    let mut sequence = Stage::new(root)?;
    sequence.file.write_all(counter.as_bytes())?;
    sequence.file.sync_all()?;
    renameat(
        root,
        sequence.name.as_str(),
        root,
        format!("{task}.sequence").as_str(),
    )?;
    nix::unistd::fsync(root)?;
    let (used, _) = usage(root, task, cancel)?;
    let mut stage = Stage::new(root)?;
    archive::write(
        BoundedWriter {
            file: &mut stage.file,
            remaining: GLOBAL_BYTES - used,
        },
        entries,
        Some(&version),
        cancel,
    )?;
    stage.file.sync_all()?;
    check_cancel(cancel)?;
    crate::files::rename_noreplace(
        root,
        OsStr::new(&stage.name),
        root,
        OsStr::new(&version_name(&version)),
    )?;
    if let Err(error) = nix::unistd::fsync(root) {
        // A failed publication has no caller that could commit its pointer.
        unlink_if_present(root, &version_name(&version))?;
        return Err(error.into());
    }
    Ok(version)
}

fn version_name(version: &Version) -> String {
    format!("{}.{}.tar", version.task_id, version.revision)
}

fn version_file(root: &OwnedFd, version: &Version) -> io::Result<File> {
    match safe_open(root, &version_name(version), OFlag::O_RDONLY) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Err(Error::new(
            409,
            "workspace_revision_not_found",
            "工作区基础版本不存在或已清理",
        )
        .into()),
        other => other,
    }
}

fn load<'a>(
    file: &'a File,
    current: &Version,
    cancel: &CancellationToken,
) -> io::Result<(Version, Entries<'a>)> {
    if file.metadata()?.len() > GLOBAL_BYTES {
        return Err(Error::quota("工作区归档超过总存储上限").into());
    }
    let (version, entries) = archive::read(file, &current.task_id, current.revision, cancel)?;
    if &version != current {
        return Err(io::Error::other("工作区归档与数据库指针不一致"));
    }
    Ok((version, entries))
}

fn open_root(path: &Path) -> io::Result<OwnedFd> {
    if !path.is_absolute() || path == Path::new("/") {
        return Err(Error::new(
            400,
            "workspace_invalid_root",
            "工作区根目录必须是规范的绝对路径",
        )
        .into());
    }
    let unsafe_root = || {
        Error::new(
            400,
            "workspace_unsafe_root",
            "工作区根目录含链接或无法安全访问的路径",
        )
    };
    let mut dir = open("/", DIRECTORY, Mode::empty())?;
    for component in path.components().skip(1) {
        let Component::Normal(name) = component else {
            return Err(unsafe_root().into());
        };
        dir = match openat(&dir, name, DIRECTORY, Mode::empty()) {
            Ok(next) => next,
            Err(Errno::ENOENT) => {
                match mkdirat(&dir, name, DIR_MODE) {
                    Ok(()) | Err(Errno::EEXIST) => (),
                    Err(error) => return Err(error.into()),
                }
                openat(&dir, name, DIRECTORY, Mode::empty()).map_err(|_| unsafe_root())?
            }
            Err(_) => return Err(unsafe_root().into()),
        };
    }
    fchmod(&dir, DIR_MODE)?;
    Ok(dir)
}

fn safe_open(root: &OwnedFd, name: &str, flags: OFlag) -> io::Result<File> {
    let fd = openat(
        root,
        name,
        flags | OFlag::O_NOFOLLOW | OFlag::O_NONBLOCK | OFlag::O_CLOEXEC,
        FILE_MODE,
    )?;
    let file = File::from(fd);
    let info = file.metadata()?;
    if !info.is_file()
        || info.nlink() != 1
        || info.mode() & 0o777 != 0o600
        || info.uid() != geteuid().as_raw()
    {
        return Err(Error::new(
            409,
            "workspace_unsafe_file",
            "工作区只允许当前用户拥有的独立 0600 普通文件",
        )
        .into());
    }
    Ok(file)
}

fn usage(root: &OwnedFd, task: &str, cancel: &CancellationToken) -> io::Result<(u64, i64)> {
    let mut entries = Dir::openat(root, ".", DIRECTORY, Mode::empty())?;
    let prefix = format!("{task}.");
    let sequence = format!("{task}.sequence");
    let mut used = 0;
    let mut last = 0;
    for entry in entries.iter() {
        check_cancel(cancel)?;
        let entry = entry?;
        let unexpected = || {
            Error::new(
                409,
                "workspace_unexpected_file",
                "工作区根目录包含无法识别的文件",
            )
        };
        let name = entry.file_name().to_str().map_err(|_| unexpected())?;
        if matches!(name, "." | ".." | LOCK) {
            continue;
        }
        if !(name.ends_with(".tar") || name.ends_with(".sequence") || name.starts_with(".stage-")) {
            return Err(unexpected().into());
        }
        let file = safe_open(root, name, OFlag::O_RDONLY)?;
        let count = file.metadata()?.len();
        if count > GLOBAL_BYTES - used {
            return Err(Error::quota("工作区总存储已达到上限").into());
        }
        used += count;
        let number = if name == sequence {
            let mut value = String::new();
            file.take(32).read_to_string(&mut value)?;
            Some(parse_revision(&value).ok_or_else(|| {
                Error::new(409, "workspace_invalid_sequence", "工作区版本计数无效")
            })?)
        } else if let Some(number) = name
            .strip_prefix(&prefix)
            .and_then(|suffix| suffix.strip_suffix(".tar"))
        {
            Some(parse_revision(number).ok_or_else(|| {
                Error::new(409, "workspace_invalid_archive", "工作区版本文件名无效")
            })?)
        } else {
            None
        };
        if let Some(number) = number {
            last = last.max(number);
        }
    }
    Ok((used, last))
}

fn parse_revision(number: &str) -> Option<i64> {
    number.parse().ok().filter(|&value| value > 0)
}

struct Stage<'a> {
    root: &'a OwnedFd,
    name: String,
    file: File,
}

impl<'a> Stage<'a> {
    fn new(root: &'a OwnedFd) -> io::Result<Self> {
        let (name, file) = create_stage(root)?;
        Ok(Self { root, name, file })
    }
}

fn create_stage(root: &OwnedFd) -> io::Result<(String, File)> {
    let name = format!(".stage-{}", crate::random_id::uuid_v4()?);
    let file = safe_open(root, &name, OFlag::O_RDWR | OFlag::O_CREAT | OFlag::O_EXCL)?;
    Ok((name, file))
}

fn anonymous_stage(root: &OwnedFd) -> io::Result<File> {
    let (name, file) = create_stage(root)?;
    unlinkat(root, name.as_str(), UnlinkatFlags::NoRemoveDir)?;
    Ok(file)
}

impl Drop for Stage<'_> {
    fn drop(&mut self) {
        let _ = unlinkat(self.root, self.name.as_str(), UnlinkatFlags::NoRemoveDir);
    }
}

struct BoundedWriter<'a> {
    file: &'a mut File,
    remaining: u64,
}

impl Write for BoundedWriter<'_> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if bytes.len() as u64 > self.remaining {
            return Err(Error::quota("工作区总存储已达到上限").into());
        }
        let count = self.file.write(bytes)?;
        self.remaining -= count as u64;
        Ok(count)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.file.flush()
    }
}
