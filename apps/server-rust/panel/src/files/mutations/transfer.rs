use super::super::walk::{Traversal, WalkError, open_directory};
use super::{
    Entry, Error, Files, Parent, Protected, Result, account_error, accounts, changed,
    directory_error, entry, is_dir, lstat, normalize, rename_noreplace, same_node, scan,
    stat_entry, virtual_path,
};
use nix::{
    errno::Errno,
    fcntl::{AtFlags, OFlag, openat},
    libc,
    sys::{
        signal::{Signal, killpg},
        stat::{FileStat, Mode, fstat, fstatat, mkdirat, stat},
    },
    unistd::{Pid, UnlinkatFlags, geteuid, unlinkat},
};
use std::{
    ffi::{OsStr, OsString},
    fs::{self, File},
    io,
    os::fd::{AsRawFd, OwnedFd, RawFd},
    path::{Path, PathBuf},
    process::Stdio,
    time::Duration,
};
use tokio::{io::AsyncReadExt, process::Command};
use tokio_util::sync::CancellationToken;

pub(super) const PAYLOAD: &str = ".payload";
const PUBLISH_ATTEMPTS: usize = 4;
const COMMAND_TIMEOUT: Duration = Duration::from_secs(30);

pub(crate) enum Transfer {
    Copy { source: String, directory: String },
    Move { source: String, directory: String },
    Compress { source: String },
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Copy,
    Move,
    Compress,
}

impl Files {
    pub(crate) async fn transfer(&self, transfer: Transfer) -> Result<Entry> {
        let _lock = self.mutation.lock().await;
        let protected = self.protected.clone();
        let (name, stat) = scan(move |cancel| transfer.perform(&protected, cancel)).await?;
        let owners = accounts::owners().await.map_err(account_error)?;
        Ok(entry(&name, &stat, &owners))
    }
}

impl Transfer {
    fn perform(
        self,
        protected: &Protected,
        cancel: &CancellationToken,
    ) -> Result<(OsString, FileStat)> {
        let (input, dir, kind, action) = match self {
            Self::Copy { source, directory } => (source, Some(directory), Kind::Copy, "复制"),
            Self::Move { source, directory } => (source, Some(directory), Kind::Move, "移动"),
            Self::Compress { source } => (source, None, Kind::Compress, "压缩"),
        };
        let src = normalize(&input)?;
        let target = dir.as_deref().map(normalize).transpose()?;
        let parent = src
            .parent()
            .ok_or_else(|| Error::Invalid(format!("根目录不能{action}")))?;
        let dst = target.as_deref().unwrap_or(parent);
        if kind == Kind::Move && dst.starts_with(&src) {
            return Err(inside(action));
        }
        let destination = if target.is_none() {
            Some(Parent::open(parent)?)
        } else {
            None
        };
        let info = stat(&src).map_err(|error| directory_error(&input, error))?;
        let dest = match destination {
            Some(parent) => parent,
            None => Parent::open(dst).map_err(|error| match error {
                Error::Invalid(_) => Error::Invalid(format!(
                    "目录不存在：{}",
                    dir.as_deref().expect("target directory")
                )),
                other => other,
            })?,
        };
        let source = Source::open(&src, info)?;
        if kind == Kind::Compress {
            let name = suffixed(source.name, ".tar.gz");
            let occupied =
                || Error::Invalid(format!("同名压缩包已存在：{}", name.to_string_lossy()));
            if exists(&dest.fd, &name)? {
                return Err(occupied());
            }
            protected.check_resolved(&src)?;
            dest.check_writable(protected, &name)?;
            if is_dir(&info) {
                preflight_tree(&source, action, cancel)?;
            }
            let staged = Stage::create(&dest)?;
            source.verify()?;
            staged.archive(&source, cancel)?;
            let artifact = staged.artifact()?;
            dest.verify()?;
            staged.verify()?;
            match rename_noreplace(&staged.fd, OsStr::new(PAYLOAD), &dest.fd, &name) {
                Ok(()) => return read_published(&dest, name, &artifact),
                Err(Errno::EEXIST) => return Err(occupied()),
                Err(error) => return Err(failure("发布压缩包失败", error)),
            }
        }

        if kind == Kind::Move {
            if parent == dst {
                return Err(Error::Invalid("目标目录与源目录相同".into()));
            }
            protected.check_resolved(&src)?;
            source.parent.check_writable(protected, source.name)?;
        } else {
            assert_virtual_source(&src)?;
        }
        if is_dir(&info)
            && (dst.starts_with(&src)
                || dest.resolved.starts_with(
                    fs::canonicalize(&src).map_err(|error| path_error(&input, error))?,
                ))
        {
            return Err(inside(action));
        }
        let name = available_name(&dest, source.name)?;
        dest.check_writable(protected, &name)?;
        if kind == Kind::Move {
            source.verify()?;
            dest.verify()?;
            match rename_noreplace(&source.parent.fd, source.name, &dest.fd, &name) {
                Ok(()) => return read_published(&dest, name, &source.original),
                Err(Errno::EXDEV) => (),
                Err(error) => return Err(failure("移动文件失败", error)),
            }
        }
        if is_dir(&info) {
            preflight_tree(&source, action, cancel)?;
        }
        let staged = Stage::create(&dest)?;
        source.verify()?;
        staged.copy(&source, cancel)?;
        source.verify()?;
        let artifact = staged.artifact()?;
        let name = publish_copy(&staged, &dest, protected, name)?;
        if kind == Kind::Move {
            remove_moved_source(&source, || verify_published(&dest, &name, &artifact)).map_err(
                |error| failure("目标副本已发布，源条目未完全移除", error_message(&error)),
            )?;
        }
        read_published(&dest, name, &artifact)
    }
}

struct Source<'a> {
    path: &'a Path,
    parent: Parent<'a>,
    name: &'a OsStr,
    original: FileStat,
    followed: FileStat,
}

impl<'a> Source<'a> {
    fn open(path: &'a Path, followed: FileStat) -> Result<Self> {
        let parent = Parent::open(path.parent().expect("validated non-root path"))?;
        let name = path.file_name().expect("validated non-root path");
        let original = lstat(&parent.fd, name)
            .map_err(|error| failure("读取源条目失败", error))?
            .ok_or_else(|| changed(path))?;
        let result = Self {
            path,
            parent,
            name,
            original,
            followed,
        };
        result.verify()?;
        Ok(result)
    }

    fn verify(&self) -> Result<()> {
        self.parent.verify()?;
        if !lstat(&self.parent.fd, self.name)
            .map_err(|_| changed(self.path))?
            .is_some_and(|stat| same_node(&stat, &self.original))
        {
            return Err(changed(self.path));
        }
        let followed = fstatat(&self.parent.fd, self.name, AtFlags::empty())
            .map_err(|_| changed(self.path))?;
        if !same_node(&followed, &self.followed) {
            return Err(changed(self.path));
        }
        Ok(())
    }
}

pub(super) struct Stage {
    parent: OwnedFd,
    visible: PathBuf,
    pub(super) fd: OwnedFd,
    name: OsString,
    keep: bool,
}

impl Stage {
    fn create(dir: &Parent<'_>) -> Result<Self> {
        Self::create_with_prefix(dir, ".elysian-staging-")
    }

    pub(super) fn create_upload(dir: &Parent<'_>) -> Result<Self> {
        Self::create_with_prefix(dir, ".elysian-staging-upload-")
    }

    fn create_with_prefix(dir: &Parent<'_>, prefix: &str) -> Result<Self> {
        dir.verify()?;
        let parent = dir
            .fd
            .try_clone()
            .map_err(|error| failure("无法打开暂存目录的父目录", error))?;
        for _ in 0..16 {
            let mut nonce = [0; 8];
            getrandom::fill(&mut nonce).map_err(|error| failure("无法生成暂存目录名", error))?;
            let name = OsString::from(format!("{prefix}{:016x}", u64::from_ne_bytes(nonce)));
            match mkdirat(&dir.fd, name.as_os_str(), Mode::S_IRWXU) {
                Ok(()) => (),
                Err(Errno::EEXIST) => continue,
                Err(error) => return Err(failure("无法创建暂存目录", error)),
            }
            let fd = openat(
                &dir.fd,
                name.as_os_str(),
                OFlag::O_RDONLY | OFlag::O_DIRECTORY | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC,
                Mode::empty(),
            )
            .map_err(|error| failure("暂存目录不可用", error))?;
            let stat = fstat(&fd).map_err(|error| failure("暂存目录不可用", error))?;
            if stat.st_uid != geteuid().as_raw() || stat.st_mode & 0o777 != 0o700 {
                return Err(failure("暂存目录不可用", "目录所有者或权限不符"));
            }
            let result = Self {
                parent,
                visible: dir.visible.to_owned(),
                fd,
                name,
                keep: false,
            };
            result.verify()?;
            return Ok(result);
        }
        Err(failure("无法创建暂存目录", dir.visible.display()))
    }

    pub(super) fn verify(&self) -> Result<()> {
        let stat = fstat(&self.fd).map_err(|_| changed(&self.visible))?;
        if !lstat(&self.parent, &self.name)
            .map_err(|_| changed(&self.visible))?
            .is_some_and(|actual| same_node(&actual, &stat))
        {
            return Err(failure(
                "暂存目录被抢占，已放弃发布",
                self.visible.join(&self.name).display(),
            ));
        }
        Ok(())
    }

    fn copy(&self, source: &Source<'_>, cancel: &CancellationToken) -> Result<()> {
        let from = fd_path(source.parent.fd.as_raw_fd()).join(source.name);
        let to = fd_path(self.fd.as_raw_fd()).join(PAYLOAD);
        let mut command = command("cp");
        command.args([
            OsStr::new("-a"),
            OsStr::new("-T"),
            OsStr::new("--"),
            from.as_os_str(),
            to.as_os_str(),
        ]);
        inherit_fds(
            &mut command,
            vec![source.parent.fd.as_raw_fd(), self.fd.as_raw_fd()],
        );
        run(command, "cp", cancel)
    }

    fn archive(&self, source: &Source<'_>, cancel: &CancellationToken) -> Result<()> {
        let out = openat(
            &self.fd,
            PAYLOAD,
            OFlag::O_WRONLY | OFlag::O_CREAT | OFlag::O_EXCL | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC,
            Mode::from_bits_truncate(0o666),
        )
        .map_err(|error| failure("无法创建压缩包", error))?;
        let cwd = fd_path(source.parent.fd.as_raw_fd());
        let mut command = command("tar");
        command.args([
            OsStr::new("-czf"),
            OsStr::new("-"),
            OsStr::new("-C"),
            cwd.as_os_str(),
            OsStr::new("--"),
            source.name,
        ]);
        command.stdout(File::from(out));
        inherit_fds(&mut command, vec![source.parent.fd.as_raw_fd()]);
        run(command, "tar", cancel)?;
        source.verify()
    }

    fn artifact(&self) -> Result<FileStat> {
        self.verify()?;
        lstat(&self.fd, OsStr::new(PAYLOAD))
            .map_err(|error| failure("读取暂存产物失败", error))?
            .ok_or_else(|| Error::Failed("暂存产物不存在".into()))
    }

    fn clear(&self) -> io::Result<()> {
        let path = fd_path(self.fd.as_raw_fd()).join(PAYLOAD);
        let Some(stat) = lstat(&self.fd, OsStr::new(PAYLOAD))? else {
            return Ok(());
        };
        if is_dir(&stat) {
            fs::remove_dir_all(path)
        } else {
            unlinkat(&self.fd, PAYLOAD, UnlinkatFlags::NoRemoveDir).map_err(io::Error::from)
        }
    }
}

impl Drop for Stage {
    fn drop(&mut self) {
        if self.keep {
            return;
        }
        if let Err(error) = self.clear() {
            eprintln!("清理文件操作暂存内容失败：{error}");
            return;
        }
        if self.verify().is_ok()
            && let Err(error) = unlinkat(
                &self.parent,
                self.name.as_os_str(),
                UnlinkatFlags::RemoveDir,
            )
        {
            eprintln!("清理文件操作暂存目录失败：{error}");
        }
    }
}

fn remove_moved_source(source: &Source<'_>, destination: impl Fn() -> Result<()>) -> Result<()> {
    destination()?;
    let mut staging = Stage::create(&source.parent)?;
    let result = (|| {
        source.verify()?;
        rename_noreplace(
            &source.parent.fd,
            source.name,
            &staging.fd,
            OsStr::new(PAYLOAD),
        )
        .map_err(|error| failure("无法移除源条目", error))?;
        if !lstat(&staging.fd, OsStr::new(PAYLOAD))
            .map_err(|_| changed(source.path))?
            .is_some_and(|stat| same_node(&stat, &source.original))
        {
            return Err(changed(source.path));
        }
        destination()?;
        staging
            .clear()
            .map_err(|error| failure("无法移除源条目", error))
    })();
    if let Err(error) = result {
        if exists(&staging.fd, OsStr::new(PAYLOAD)).unwrap_or(true)
            && rename_noreplace(
                &staging.fd,
                OsStr::new(PAYLOAD),
                &source.parent.fd,
                source.name,
            )
            .is_err()
        {
            staging.keep = true;
            return Err(Error::Failed(format!(
                "目标副本已发布，源条目保留在暂存目录：{}",
                source
                    .parent
                    .visible
                    .join(&staging.name)
                    .join(PAYLOAD)
                    .display()
            )));
        }
        return Err(error);
    }
    Ok(())
}

fn publish_copy(
    staged: &Stage,
    dest: &Parent<'_>,
    protected: &Protected,
    mut name: OsString,
) -> Result<OsString> {
    let base = name.clone();
    for _ in 0..PUBLISH_ATTEMPTS {
        dest.verify()?;
        staged.verify()?;
        dest.check_writable(protected, &name)?;
        match rename_noreplace(&staged.fd, OsStr::new(PAYLOAD), &dest.fd, &name) {
            Ok(()) => return Ok(name),
            Err(Errno::EEXIST) => name = available_name(dest, &base)?,
            Err(error) => return Err(failure("发布复制产物失败", error)),
        }
    }
    Err(Error::Failed(
        "发布复制产物失败（已换名重试 4 次，目标名可能被抢占）".into(),
    ))
}

fn verify_published(parent: &Parent<'_>, name: &OsStr, expected: &FileStat) -> Result<()> {
    parent.verify()?;
    if !lstat(&parent.fd, name)
        .map_err(|error| failure("读取产物状态失败", error))?
        .is_some_and(|stat| same_node(&stat, expected))
    {
        return Err(changed(&parent.visible.join(name)));
    }
    Ok(())
}

fn read_published(
    parent: &Parent<'_>,
    name: OsString,
    expected: &FileStat,
) -> Result<(OsString, FileStat)> {
    verify_published(parent, &name, expected)?;
    let stat = stat_entry(&parent.fd, &name)
        .map_err(|error| failure("读取产物状态失败", error))?
        .ok_or_else(|| changed(&parent.visible.join(&name)))?;
    Ok((name, stat))
}

fn preflight_tree(source: &Source<'_>, action: &str, cancel: &CancellationToken) -> Result<()> {
    let resolved =
        fs::canonicalize(source.path).map_err(|error| failure("解析源目录失败", error))?;
    if virtual_path(&resolved) {
        return Err(Error::Invalid(format!(
            "拒绝操作系统虚拟目录：{}",
            source.path.display()
        )));
    }
    let fd = open_directory(&resolved).map_err(|error| failure("打开源目录失败", error))?;
    let expected = fstatat(&source.parent.fd, source.name, AtFlags::empty())
        .map_err(|_| changed(source.path))?;
    let actual = fstat(&fd).map_err(|_| changed(source.path))?;
    if !same_node(&actual, &expected) {
        return Err(changed(source.path));
    }
    match Traversal::new(cancel, |_| false)
        .reject_virtual()
        .descendants(&fd, &resolved, |_, _, _, _| Ok(true))
    {
        Ok(()) => Ok(()),
        Err(WalkError::Limit) => Err(Error::Invalid(
            "目录规模超出操作上限（50000 个条目）".into(),
        )),
        Err(WalkError::Virtual) => Err(Error::Invalid(format!(
            "目录包含系统虚拟目录（/proc、/sys、/dev），无法{action}"
        ))),
        Err(WalkError::Io) => Err(Error::Internal),
    }
}

fn assert_virtual_source(path: &Path) -> Result<()> {
    if virtual_path(path) || fs::canonicalize(path).is_ok_and(|resolved| virtual_path(&resolved)) {
        return Err(Error::Invalid(format!(
            "拒绝操作系统虚拟目录：{}",
            path.display()
        )));
    }
    Ok(())
}

fn available_name(dir: &Parent<'_>, base: &OsStr) -> Result<OsString> {
    if !exists(&dir.fd, base)? {
        return Ok(base.to_owned());
    }
    let mut name = suffixed(base, " 副本");
    for index in 2.. {
        if !exists(&dir.fd, &name)? {
            return Ok(name);
        }
        name = suffixed(base, &format!(" 副本 {index}"));
    }
    unreachable!()
}

fn exists(dir: &OwnedFd, name: &OsStr) -> Result<bool> {
    lstat(dir, name)
        .map(|stat| stat.is_some())
        .map_err(|error| failure("读取目标条目失败", error))
}

fn suffixed(name: &OsStr, suffix: &str) -> OsString {
    let mut result = name.to_owned();
    result.push(suffix);
    result
}

fn failure(operation: &str, reason: impl std::fmt::Display) -> Error {
    Error::Failed(format!("{operation}：{reason}"))
}

fn error_message(error: &Error) -> &str {
    match error {
        Error::Invalid(message) | Error::Failed(message) => message,
        Error::Transfer(_, message) => message,
        Error::Internal => "服务器内部错误",
    }
}

fn inside(action: &str) -> Error {
    Error::Invalid(format!("不能把目录{action}到它自己内部"))
}

fn path_error(input: &str, error: io::Error) -> Error {
    directory_error(
        input,
        error
            .raw_os_error()
            .map(Errno::from_raw)
            .unwrap_or(Errno::EIO),
    )
}

fn fd_path(fd: RawFd) -> PathBuf {
    Path::new("/proc/self/fd").join(fd.to_string())
}

fn command(program: &str) -> Command {
    let mut command = Command::new(program);
    command
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .env("LC_ALL", "C")
        .process_group(0)
        .kill_on_drop(true)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    command
}

fn inherit_fds(command: &mut Command, descriptors: Vec<RawFd>) {
    // The fds belong to Source/Stage and stay open until the command is reaped.
    // fcntl is async-signal-safe in the pre-exec child.
    unsafe {
        command.pre_exec(move || {
            for fd in &descriptors {
                if libc::fcntl(*fd, libc::F_SETFD, 0) == -1 {
                    return Err(io::Error::last_os_error());
                }
            }
            Ok(())
        })
    };
}

fn run(mut command: Command, program: &str, cancel: &CancellationToken) -> Result<()> {
    let label = format!("{program} 执行失败");
    tokio::runtime::Handle::current().block_on(async {
        if cancel.is_cancelled() {
            return Err(failure(&label, "操作已取消"));
        }
        let mut child = command.spawn().map_err(|error| failure(&label, error))?;
        let pid = child.id().map(|id| Pid::from_raw(id as i32));
        let mut stderr = child.stderr.take().expect("configured stderr pipe");
        let mut detail = Vec::new();
        let exchange = async {
            (&mut stderr).take(8192).read_to_end(&mut detail).await?;
            tokio::io::copy(&mut stderr, &mut tokio::io::sink()).await?;
            child.wait().await
        };
        let result = tokio::select! {
            result = tokio::time::timeout(COMMAND_TIMEOUT, exchange) => match result {
                Ok(Ok(status)) if status.success() => return Ok(()),
                Ok(Ok(status)) => {
                    let detail = String::from_utf8_lossy(&detail);
                    let text = detail.trim();
                    return Err(if text.is_empty() { failure(&label, status) } else { failure(&label, text) });
                }
                Ok(Err(error)) => failure(&label, error),
                Err(_) => failure(&label, "系统命令执行超时"),
            },
            _ = cancel.cancelled() => failure(&label, "操作已取消"),
        };
        if let Some(pid) = pid {
            let _ = killpg(pid, Signal::SIGKILL);
        }
        let _ = child.wait().await;
        Err(result)
    })
}
