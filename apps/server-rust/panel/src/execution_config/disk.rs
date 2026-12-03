use super::{
    Document, Error, Identity, Record, Result, Selection, find, latest, validation::canonical,
    verify,
};
use nix::{
    errno::Errno,
    fcntl::{AtFlags, OFlag, open, openat, renameat},
    sys::stat::{Mode, fchmod, fstat, fstatat, mkdirat},
    unistd::{UnlinkatFlags, geteuid, unlinkat},
};
use std::{
    ffi::{OsStr, OsString},
    fs::File,
    io::{Read, Write},
    os::unix::fs::MetadataExt,
    path::{Component, Path, PathBuf},
    sync::Mutex,
    time::{Duration, Instant},
};

const LIMIT: usize = 8 << 20;
const STORAGE: Error = Error::new(500, "execution_config_storage", "执行配置存储操作失败");
const DIRECTORY: OFlag = OFlag::O_RDONLY
    .union(OFlag::O_DIRECTORY)
    .union(OFlag::O_CLOEXEC);
const CHILD_DIRECTORY: OFlag = DIRECTORY.union(OFlag::O_NOFOLLOW);

pub(crate) struct Store {
    directory: File,
    lock: Mutex<File>,
    name: OsString,
    lock_name: OsString,
    mount_root: PathBuf,
}

impl Store {
    pub(crate) fn selection<'a>(
        &self,
        profiles: impl IntoIterator<Item = (&'a str, i64)>,
        grants: impl IntoIterator<Item = (&'a str, i64)>,
    ) -> Result<Selection> {
        self.with_document(|document, _| {
            let mut selection = Selection::default();
            for (id, revision) in profiles {
                if revision < 1 {
                    return Err(Error::new(
                        400,
                        "revision-required",
                        "执行配置必须固定具体修订",
                    ));
                }
                let selected = find(&document.profiles, id, revision)?;
                let latest = find(&document.profiles, id, 0)?;
                if !selected.input.enabled || !latest.input.enabled {
                    return Err(Error::new(
                        409,
                        "execution_profile_disabled",
                        "执行环境已停用，不能用于新的操作",
                    ));
                }
                selection.profiles.push(selected);
            }
            for (id, revision) in grants {
                if revision < 1 {
                    return Err(Error::new(400, "revision-required", "授权必须固定具体修订"));
                }
                let selected = find(&document.grants, id, revision)?;
                let latest = find(&document.grants, id, 0)?;
                active_grant(&selected, &latest, &self.mount_root)?;
                selection.grants.push(selected);
            }
            Ok(selection)
        })
    }

    pub(crate) fn validate_agent_directory(&self, path: &str) -> Result<()> {
        super::validation::validate_directory(path, &self.mount_root)
    }

    pub(crate) fn configured_file_roots(&self) -> Result<std::collections::BTreeMap<String, bool>> {
        let mut roots = std::collections::BTreeMap::new();
        for grant in self
            .list::<super::Grant>()?
            .into_iter()
            .filter(|g| g.input.enabled)
        {
            for directory in grant.input.directories {
                let writable = roots.entry(directory.path).or_insert(false);
                *writable |= directory.access == "rw";
            }
        }
        Ok(roots)
    }

    pub(crate) fn check_frozen_grants<'a>(
        &self,
        refs: impl IntoIterator<Item = (&'a str, i64)>,
    ) -> Result<()> {
        self.with_document(|document, _| {
            for (id, revision) in refs {
                let selected = find(&document.grants, id, revision)?;
                let latest = find(&document.grants, id, 0)?;
                active_grant(&selected, &latest, &self.mount_root)?;
            }
            Ok(())
        })
    }

    pub(crate) fn open_in_panel(panel_root: &Path, mount_root: &Path) -> Result<Self> {
        let directory = panel_root.join("config/agent");
        std::fs::create_dir_all(&directory).map_err(|_| STORAGE)?;
        let directory = directory.canonicalize().map_err(|_| STORAGE)?;
        Self::open(&directory.join("execution.json"), mount_root)
    }

    pub(crate) fn open(path: &Path, mount_root: &Path) -> Result<Self> {
        let parent = path.parent().filter(|parent| *parent != Path::new("/"));
        let Some((parent, name)) = parent.zip(path.file_name()).filter(|_| canonical(path)) else {
            return Err(Error::new(
                400,
                "execution_invalid_path",
                "执行配置必须位于私有目录内并使用规范的绝对路径",
            ));
        };
        if !canonical(mount_root) || mount_root == Path::new("/") {
            return Err(Error::new(
                400,
                "execution_invalid_mount_root",
                "业务挂载根必须是规范的绝对目录且不能是系统根目录",
            ));
        }
        open_directory(mount_root, false).map_err(|_| {
            Error::new(
                400,
                "execution_invalid_mount_root",
                "业务挂载根不存在或含符号链接",
            )
        })?;
        let directory = open_directory(parent, true).map_err(|_| STORAGE)?;
        let mut lock_name = name.to_owned();
        lock_name.push(".lock");
        let lock =
            open_file(&directory, &lock_name, OFlag::O_RDWR | OFlag::O_CREAT).map_err(|error| {
                match error {
                    FileError::Unsafe => Error::new(
                        409,
                        "execution_unsafe_config_file",
                        "执行配置只能使用当前用户拥有的独立 0600 普通文件",
                    ),
                    FileError::System(_) => STORAGE,
                }
            })?;
        let store = Self {
            directory,
            lock: Mutex::new(lock),
            name: name.to_owned(),
            lock_name,
            mount_root: mount_root.to_owned(),
        };
        store.with_document(|_, _| Ok(()))?;
        Ok(store)
    }

    pub(crate) fn list<R: Record>(&self) -> Result<Vec<R>> {
        self.with_document(|document, _| Ok(latest(R::rows(document))))
    }

    pub(crate) fn get<R: Record>(&self, id: &str, revision: i64) -> Result<R> {
        self.with_document(|document, _| find(R::rows(document), id, revision))
    }

    pub(crate) fn probe_access(
        &self,
        id: &str,
        revision: i64,
    ) -> Result<(Vec<elysian_execution::engine::DirectoryGrant>, super::Scope)> {
        self.with_document(|document, _| {
            let grant = find(&document.grants, id, revision)?;
            let latest = find(&document.grants, id, 0)?;
            grant.probe_access(&latest)
        })
    }

    pub(crate) fn put<R: Record>(&self, id: &str, expected: i64, input: R::Input) -> Result<R> {
        let mut item = R::from_input(input, &self.mount_root)?;
        self.with_document(|document, lock| {
            let rows = R::rows(document);
            let (id, revision) = if id.is_empty() {
                if expected != 0 {
                    return Err(Error::new(
                        409,
                        "execution_revision_conflict",
                        if R::PREFIX == "profile-" {
                            "新建执行环境的预期修订必须为零"
                        } else {
                            "新建执行授权的预期修订必须为零"
                        },
                    ));
                }
                (random_name(R::PREFIX)?, 1)
            } else {
                let previous: R = find(rows, id, 0)?;
                (id.to_owned(), next_revision(&previous, expected)?)
            };
            *item.identity_mut() = Identity {
                id,
                revision,
                created_at: stamp()?,
            };
            rows.push(item.clone());
            self.write(document, lock)?;
            Ok(item)
        })
    }

    pub(crate) fn set_enabled<R: Record>(
        &self,
        id: &str,
        expected: i64,
        enabled: bool,
    ) -> Result<R> {
        self.with_document(|document, lock| {
            let rows = R::rows(document);
            let mut item: R = find(rows, id, 0)?;
            let revision = next_revision(&item, expected)?;
            item.set_enabled(enabled, &self.mount_root)?;
            item.identity_mut().revision = revision;
            item.identity_mut().created_at = stamp()?;
            rows.push(item.clone());
            self.write(document, lock)?;
            Ok(item)
        })
    }

    fn with_document<T>(&self, f: impl FnOnce(&mut Document, &File) -> Result<T>) -> Result<T> {
        let file = self.lock.lock().map_err(|_| STORAGE)?;
        let deadline = Instant::now() + Duration::from_secs(5);
        self.check_lock(&file)?;
        loop {
            match file.try_lock() {
                Ok(()) => break,
                Err(std::fs::TryLockError::WouldBlock) if Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(10));
                }
                Err(std::fs::TryLockError::WouldBlock) => {
                    return Err(Error::new(
                        503,
                        "execution_config_busy",
                        "执行配置正在由其他进程修改，请稍后重试",
                    ));
                }
                Err(std::fs::TryLockError::Error(_)) => return Err(STORAGE),
            }
        }
        let guard = Unlock(&file);
        self.check_lock(&file)?;
        let result = f(&mut self.read()?, &file);
        drop(guard);
        result
    }

    fn check_lock(&self, lock: &File) -> Result<()> {
        let opened = fstat(lock).map_err(|_| STORAGE)?;
        if fstatat(
            &self.directory,
            self.lock_name.as_os_str(),
            AtFlags::AT_SYMLINK_NOFOLLOW,
        )
        .is_ok_and(|current| {
            current.st_ino == opened.st_ino
                && current.st_dev == opened.st_dev
                && opened.st_nlink == 1
        }) {
            return Ok(());
        }
        Err(Error::new(
            409,
            "execution_config_lock_changed",
            "执行配置锁文件已变化，请重新打开存储",
        ))
    }

    fn read(&self) -> Result<Document> {
        let file = match open_file(&self.directory, &self.name, OFlag::O_RDONLY) {
            Ok(file) => file,
            Err(FileError::System(Errno::ENOENT)) => {
                return Ok(Document {
                    schema: 1,
                    ..Document::default()
                });
            }
            Err(_) => return Err(STORAGE),
        };
        let mut bytes = Vec::new();
        file.take((LIMIT + 1) as u64)
            .read_to_end(&mut bytes)
            .map_err(|_| STORAGE)?;
        if bytes.len() > LIMIT {
            return Err(STORAGE);
        }
        let invalid = Error::new(503, "execution_config_invalid", "执行配置文件格式无效");
        let document: Document = serde_json::from_slice(&bytes).map_err(|_| invalid)?;
        if document.schema != 1 {
            return Err(invalid);
        }
        verify(&document.profiles, &self.mount_root)?;
        verify(&document.grants, &self.mount_root)?;
        Ok(document)
    }

    fn write(&self, document: &Document, lock: &File) -> Result<()> {
        let bytes = serde_json::to_vec(document).map_err(|_| STORAGE)?;
        if bytes.len() > LIMIT {
            return Err(Error::new(
                413,
                "execution_config_limit",
                "执行配置与历史修订达到存储上限",
            ));
        }
        let name = random_name(".execution-")?;
        let name = OsStr::new(&name);
        let mut file = open_file(
            &self.directory,
            name,
            OFlag::O_WRONLY | OFlag::O_CREAT | OFlag::O_EXCL,
        )
        .map_err(|_| STORAGE)?;
        let result = (|| {
            file.write_all(&bytes)
                .and_then(|()| file.sync_all())
                .map_err(|_| STORAGE)?;
            self.check_lock(lock)?;
            renameat(
                &self.directory,
                name,
                &self.directory,
                self.name.as_os_str(),
            )
            .map_err(|_| STORAGE)?;
            Ok(())
        })();
        if result.is_err() {
            let _ = unlinkat(&self.directory, name, UnlinkatFlags::NoRemoveDir);
        }
        result?;
        self.directory.sync_all().map_err(|_| {
            Error::new(
                500,
                "execution_config_unconfirmed",
                "执行配置已写入，但持久化结果尚未确认，请重新读取",
            )
        })
    }
}

fn active_grant(selected: &super::Grant, latest: &super::Grant, mount_root: &Path) -> Result<()> {
    if !selected.input.enabled || !latest.input.enabled {
        return Err(Error::new(
            409,
            "execution_grant_disabled",
            "执行授权已停用，不能用于新的操作",
        ));
    }
    selected.input.validate_current(mount_root)
}

struct Unlock<'a>(&'a File);

impl Drop for Unlock<'_> {
    fn drop(&mut self) {
        let _ = self.0.unlock();
    }
}

fn next_revision<R: Record>(row: &R, expected: i64) -> Result<i64> {
    let current = row.identity().revision;
    if current != expected {
        return Err(Error::new(
            409,
            "execution_revision_conflict",
            if R::PREFIX == "profile-" {
                "执行环境已被修改，请重新读取后重试"
            } else {
                "执行授权已被修改，请重新读取后重试"
            },
        ));
    }
    current.checked_add(1).ok_or_else(|| {
        Error::new(
            409,
            "execution_revision_limit",
            if R::PREFIX == "profile-" {
                "执行环境修订数量达到上限"
            } else {
                "执行授权修订数量达到上限"
            },
        )
    })
}

fn random_name(prefix: &str) -> Result<String> {
    crate::harness::state::random_id()
        .map(|suffix| format!("{prefix}{suffix}"))
        .map_err(|_| STORAGE)
}

fn stamp() -> Result<String> {
    crate::harness::state::stamp().map_err(|_| STORAGE)
}

pub(super) fn open_directory(path: &Path, create: bool) -> nix::Result<File> {
    let mut dir = open("/", DIRECTORY, Mode::empty())?;
    for component in path.components() {
        match component {
            Component::RootDir => (),
            Component::Normal(name) => {
                dir = match openat(&dir, name, CHILD_DIRECTORY, Mode::empty()) {
                    Err(Errno::ENOENT) if create => {
                        match mkdirat(&dir, name, Mode::from_bits_truncate(0o700)) {
                            Ok(()) | Err(Errno::EEXIST) => (),
                            Err(error) => return Err(error),
                        }
                        openat(&dir, name, CHILD_DIRECTORY, Mode::empty())?
                    }
                    result => result?,
                }
            }
            _ => return Err(Errno::EINVAL),
        }
    }
    if create {
        fchmod(&dir, Mode::from_bits_truncate(0o700))?;
    }
    Ok(File::from(dir))
}

enum FileError {
    Unsafe,
    System(Errno),
}

fn open_file(directory: &File, name: &OsStr, flags: OFlag) -> std::result::Result<File, FileError> {
    let fd = openat(
        directory,
        name,
        flags | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC | OFlag::O_NONBLOCK,
        Mode::from_bits_truncate(0o600),
    )
    .map_err(FileError::System)?;
    let file = File::from(fd);
    let info = file.metadata().map_err(|_| FileError::System(Errno::EIO))?;
    if !info.is_file()
        || info.nlink() != 1
        || info.mode() & 0o777 != 0o600
        || info.uid() != geteuid().as_raw()
    {
        return Err(FileError::Unsafe);
    }
    Ok(file)
}
