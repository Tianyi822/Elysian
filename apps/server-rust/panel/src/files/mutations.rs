mod transfer;
mod upload;

pub(crate) use transfer::Transfer;
pub(crate) use upload::MAX_BYTES as UPLOAD_MAX_BYTES;
pub(crate) use upload::UploadRequest;
pub(super) use upload::Uploads;

use super::{
    Entry, Error, Files, Result, account_error, accounts, directory_error, entry, has_control,
    js_whitespace, missing, normalize, scan, stat_entry, utf16_len, virtual_path,
    walk::{Traversal, WalkError, is_dir, open_directory, open_directory_at},
};
use nix::{
    NixPath,
    errno::Errno,
    fcntl::{AtFlags, OFlag, openat},
    libc,
    sys::stat::{FileStat, Mode, SFlag, fchmod, fstat, fstatat},
    unistd::{Gid, Uid, fchown},
};
use std::{
    ffi::OsStr,
    fs, io,
    os::fd::{AsRawFd, OwnedFd},
    path::{Path, PathBuf},
};
use tokio_util::sync::CancellationToken;

pub(super) struct Protected {
    home: [PathBuf; 3],
}

impl Protected {
    pub(super) fn new(home: &Path) -> Self {
        Self {
            home: [home.join(".bun"), home.join(".ssh"), home.join(".Elysian")],
        }
    }

    pub(super) fn bun(&self) -> &Path {
        &self.home[0]
    }

    fn check(&self, path: &Path) -> Result<()> {
        if self.contains(path) {
            return Err(Error::Invalid(format!(
                "拒绝操作受保护路径：{}",
                path.display()
            )));
        }
        Ok(())
    }

    fn contains(&self, path: &Path) -> bool {
        virtual_path(path)
            || path.starts_with("/var/lib/elysian")
            || path.starts_with("/app")
            || self.home.iter().any(|prefix| path.starts_with(prefix))
    }

    fn check_resolved(&self, path: &Path) -> Result<()> {
        self.check(path)?;
        match fs::canonicalize(path) {
            Ok(resolved) => self.check(&resolved),
            Err(error) if missing_io(&error) => Ok(()),
            Err(error) => Err(Error::Failed(format!(
                "解析真实路径失败（{}）：{error}",
                path.display()
            ))),
        }
    }
}

impl Files {
    pub(crate) async fn rename(&self, path: String, name: String) -> Result<Entry> {
        let _lock = self.mutation.lock().await;
        let protected = self.protected.clone();
        let (name, stat) = scan(move |_| rename_entry(&protected, &path, &name)).await?;
        let owners = accounts::owners().await.map_err(account_error)?;
        Ok(entry(&name, &stat, &owners))
    }

    pub(crate) async fn chmod(
        &self,
        path: String,
        mode: String,
        owner: String,
        recursive: bool,
    ) -> Result<()> {
        let _lock = self.mutation.lock().await;
        let inputs = scan(move |_| Permissions::validate(&path, &mode, &owner, recursive)).await?;
        let (uid, gid) = accounts::owner(&inputs.owner)
            .await
            .map_err(|error| {
                Error::Failed(format!(
                    "getent 执行失败（getent passwd {}）：{error}",
                    inputs.owner
                ))
            })?
            .ok_or_else(|| Error::Invalid(format!("未找到系统账号：{}", inputs.owner)))?;
        let protected = self.protected.clone();
        scan(move |cancel| apply_permissions(&protected, inputs, (uid, gid), cancel)).await
    }
}

fn rename_entry(
    protected: &Protected,
    input: &str,
    new_name: &str,
) -> Result<(std::ffi::OsString, FileStat)> {
    let name = new_name.trim_matches(js_whitespace);
    if !valid_name(name) {
        return Err(Error::Invalid(format!("无效的名称：{new_name}")));
    }
    let path = normalize(input)?;
    let parent_path = path
        .parent()
        .ok_or_else(|| Error::Invalid("根目录不能重命名".into()))?;
    let leaf = path.file_name().expect("non-root path");
    let parent = Parent::open(parent_path)?;
    let missing_source = || Error::Invalid(format!("条目不存在：{input}"));
    let source = lstat(&parent.fd, leaf)
        .map_err(|_| Error::Internal)?
        .ok_or_else(missing_source)?;
    if leaf == name {
        let stats = stat_entry(&parent.fd, leaf)
            .map_err(|_| Error::Internal)?
            .ok_or_else(missing_source)?;
        return Ok((leaf.to_owned(), stats));
    }
    let occupied = || Error::Invalid(format!("同名条目已存在：{name}"));
    if lstat(&parent.fd, OsStr::new(name))
        .map_err(|_| Error::Internal)?
        .is_some()
    {
        return Err(occupied());
    }
    let target = parent_path.join(name);
    protected.check_resolved(&path)?;
    parent.check_writable(protected, name)?;
    parent.verify()?;
    if !lstat(&parent.fd, leaf)
        .map_err(|_| Error::Internal)?
        .is_some_and(|stat| same_node(&stat, &source))
    {
        return Err(changed(&path));
    }
    match rename_noreplace(&parent.fd, leaf, &parent.fd, OsStr::new(name)) {
        Ok(()) => (),
        Err(Errno::EEXIST) => return Err(occupied()),
        Err(error) => {
            return Err(Error::Failed(format!(
                "重命名失败（{} → {}）：{error}",
                path.display(),
                target.display()
            )));
        }
    }
    parent.verify()?;
    let published = lstat(&parent.fd, OsStr::new(name))
        .map_err(|_| Error::Internal)?
        .filter(|stat| same_node(stat, &source))
        .ok_or_else(|| changed(&target))?;
    // A final symlink is moved as an entry and displayed using its new target when available.
    let stats = if is_symlink(&published) {
        stat_entry(&parent.fd, OsStr::new(name))
            .map_err(|_| Error::Internal)?
            .ok_or_else(|| changed(&target))?
    } else {
        published
    };
    Ok((name.into(), stats))
}

fn valid_name(name: &str) -> bool {
    !matches!(name, "" | "." | "..")
        && !name.contains('/')
        && !has_control(name)
        && utf16_len(name.as_bytes()) <= 255
}

struct Parent<'a> {
    visible: &'a Path,
    resolved: PathBuf,
    fd: OwnedFd,
}

impl<'a> Parent<'a> {
    fn open(path: &'a Path) -> Result<Self> {
        let resolved = fs::canonicalize(path).map_err(|error| {
            directory_error(
                &path.to_string_lossy(),
                error
                    .raw_os_error()
                    .map(Errno::from_raw)
                    .unwrap_or(Errno::EIO),
            )
        })?;
        let fd = open_directory(&resolved)
            .map_err(|error| directory_error(&path.to_string_lossy(), error))?;
        Ok(Self {
            visible: path,
            resolved,
            fd,
        })
    }

    fn check_writable(&self, protected: &Protected, name: impl AsRef<OsStr>) -> Result<()> {
        let name = Path::new(&name);
        protected.check(self.visible)?;
        protected.check(&self.resolved)?;
        protected.check(&self.visible.join(name))?;
        protected.check(&self.resolved.join(name))
    }

    fn verify(&self) -> Result<()> {
        let current = fs::canonicalize(self.visible).map_err(|_| changed(self.visible))?;
        if current != self.resolved {
            return Err(changed(self.visible));
        }
        let current = open_directory(&current).map_err(|_| changed(self.visible))?;
        let before = fstat(&self.fd).map_err(|_| changed(self.visible))?;
        let now = fstat(&current).map_err(|_| changed(self.visible))?;
        if !same_node(&before, &now) {
            return Err(changed(self.visible));
        }
        Ok(())
    }
}

struct Permissions {
    path: PathBuf,
    input: String,
    original: FileStat,
    mode: Mode,
    owner: String,
    recursive: bool,
}

impl Permissions {
    fn validate(input: &str, mode: &str, owner: &str, recursive: bool) -> Result<Self> {
        let path = normalize(input)?;
        if path == Path::new("/") {
            return Err(Error::Invalid("根目录不能改权限".into()));
        }
        if mode.len() != 3 || !mode.bytes().all(|b| matches!(b, b'0'..=b'7')) {
            return Err(Error::Invalid(format!("无效的权限位：{mode}")));
        }
        let mode =
            Mode::from_bits_truncate(libc::mode_t::from_str_radix(mode, 8).expect("octal mode"));
        let owner = owner.trim_matches(js_whitespace);
        if owner.is_empty() {
            return Err(Error::Invalid("所有者不能为空".into()));
        }
        let original = match nix::sys::stat::lstat(&path) {
            Ok(original) => original,
            Err(error) => return Err(directory_error(input, error)),
        };
        if recursive && !is_dir(&original) {
            return Err(Error::Invalid("只有目录可以连同子目录一起改权限".into()));
        }
        if !valid_owner(owner) {
            return Err(Error::Invalid(format!("无效的所有者名：{owner}")));
        }
        Ok(Self {
            path,
            input: input.into(),
            original,
            mode,
            owner: owner.into(),
            recursive,
        })
    }
}

fn apply_permissions(
    protected: &Protected,
    request: Permissions,
    owner: (u32, u32),
    cancel: &CancellationToken,
) -> Result<()> {
    let Permissions {
        path,
        input,
        original,
        mode,
        recursive,
        ..
    } = request;
    protected.check_resolved(&path)?;
    if is_symlink(&original) {
        return Err(Error::Invalid(format!("不能对符号链接执行该操作：{input}")));
    }
    let parent = Parent::open(path.parent().expect("non-root path"))?;
    let name = path.file_name().expect("non-root path");
    let root = parent.resolved.join(name);
    protected.check(&root)?;
    parent.verify()?;
    let fd = open_entry(&parent.fd, name, &original).map_err(|error| chmod_error(&path, error))?;
    let mut targets = Vec::new();
    if recursive {
        let traversal =
            Traversal::new(cancel, |_| false).descendants(&fd, &root, |_, _, descendant, stat| {
                if !is_symlink(stat) {
                    targets.push((descendant.to_owned(), *stat));
                }
                Ok(true)
            });
        match traversal {
            Ok(()) => (),
            Err(WalkError::Limit) => {
                return Err(Error::Invalid(
                    "目录规模超出操作上限（50000 个条目）".into(),
                ));
            }
            Err(WalkError::Io | WalkError::Virtual) => return Err(Error::Internal),
        }
        for (target, _) in &targets {
            protected.check(&path.join(target.strip_prefix(&root).expect("descendant")))?;
            protected.check(target)?;
        }
    }
    parent.verify()?;
    if cancel.is_cancelled()
        || !lstat(&parent.fd, name)
            .map_err(|_| Error::Internal)?
            .is_some_and(|stat| same_node(&stat, &original))
    {
        return Err(changed(&path));
    }
    apply_one(&fd, &path, mode, owner)?;
    for (target, original) in targets {
        let relative = target.strip_prefix(&root).expect("descendant");
        let parent = open_directory_at(&fd, relative.parent().expect("descendant parent"))
            .map_err(|error| chmod_error(&target, error))?;
        let fd = open_entry(
            &parent,
            target.file_name().expect("descendant name"),
            &original,
        )
        .map_err(|error| chmod_error(&target, error))?;
        apply_one(&fd, &target, mode, owner)?;
    }
    Ok(())
}

fn open_entry(parent: &OwnedFd, name: &OsStr, expected: &FileStat) -> nix::Result<OwnedFd> {
    let target = openat(
        parent,
        name,
        OFlag::O_RDONLY | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC | OFlag::O_NONBLOCK,
        Mode::empty(),
    )?;
    if !same_node(&fstat(&target)?, expected) {
        return Err(Errno::ESTALE);
    }
    Ok(target)
}

fn apply_one(fd: &OwnedFd, path: &Path, mode: Mode, (uid, gid): (u32, u32)) -> Result<()> {
    fchmod(fd, mode).map_err(|error| chmod_error(path, error))?;
    fchown(fd, Some(Uid::from_raw(uid)), Some(Gid::from_raw(gid)))
        .map_err(|error| Error::Failed(format!("修改属主失败（{}）：{error}", path.display())))
}

fn chmod_error(path: &Path, error: Errno) -> Error {
    Error::Failed(format!("修改权限失败（{}）：{error}", path.display()))
}

fn is_symlink(stat: &FileStat) -> bool {
    stat.st_mode & SFlag::S_IFMT.bits() == SFlag::S_IFLNK.bits()
}

fn lstat(parent: &OwnedFd, leaf: &OsStr) -> nix::Result<Option<FileStat>> {
    match fstatat(parent, leaf, AtFlags::AT_SYMLINK_NOFOLLOW) {
        Ok(stat) => Ok(Some(stat)),
        Err(error) if missing(error) => Ok(None),
        Err(error) => Err(error),
    }
}

fn same_node(left: &FileStat, right: &FileStat) -> bool {
    left.st_dev == right.st_dev && left.st_ino == right.st_ino
}

fn valid_owner(owner: &str) -> bool {
    let mut chars = owner.bytes();
    owner.len() <= 32
        && chars
            .next()
            .is_some_and(|b| matches!(b, b'a'..=b'z' | b'_'))
        && chars.all(|b| matches!(b, b'a'..=b'z' | b'0'..=b'9' | b'_' | b'-'))
}

fn missing_io(error: &io::Error) -> bool {
    error
        .raw_os_error()
        .is_some_and(|error| missing(Errno::from_raw(error)))
}

fn changed(path: &Path) -> Error {
    Error::Failed(format!(
        "目标目录或条目在操作期间被替换，已中止：{}",
        path.display()
    ))
}

pub(super) fn rename_noreplace(
    source: &OwnedFd,
    from: &OsStr,
    target: &OwnedFd,
    to: &OsStr,
) -> nix::Result<()> {
    let old = source.as_raw_fd();
    let new = target.as_raw_fd();
    from.with_nix_path(|from| {
        to.with_nix_path(|to| {
            // Both descriptors and NUL-terminated paths stay live across the system call.
            #[cfg(target_os = "linux")]
            let result = unsafe {
                libc::syscall(
                    libc::SYS_renameat2,
                    old,
                    from.as_ptr(),
                    new,
                    to.as_ptr(),
                    libc::RENAME_NOREPLACE,
                )
            };
            #[cfg(target_os = "macos")]
            let result = unsafe {
                libc::renameatx_np(old, from.as_ptr(), new, to.as_ptr(), libc::RENAME_EXCL)
            };
            Errno::result(result).map(drop)
        })?
    })?
}
