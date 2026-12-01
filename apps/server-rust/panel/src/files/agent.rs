use super::{Files, mutations::rename_noreplace};
use elysian_go_compat::repair_utf8;
use kardia::Result;
use nix::{
    dir::Dir,
    errno::Errno,
    fcntl::{AtFlags, OFlag, open, openat, renameat},
    sys::stat::{FileStat, Mode, SFlag, fchmod, fstat, fstatat},
    unistd::{Gid, Uid, UnlinkatFlags, fchown, fsync, linkat, unlinkat},
};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    ffi::{OsStr, OsString},
    fs::File,
    io::{Read, Seek, Write},
    os::{
        fd::OwnedFd,
        unix::{ffi::OsStrExt, fs::MetadataExt},
    },
    path::Path,
};
use tokio_util::sync::CancellationToken;

const TEXT_LIMIT: usize = 256 * 1024;
const PROTECTED: &str = "系统与面板状态路径不能经 Agent 文件工具访问";
const DIRECTORY: OFlag = OFlag::O_RDONLY
    .union(OFlag::O_DIRECTORY)
    .union(OFlag::O_CLOEXEC)
    .union(OFlag::O_NOFOLLOW);

#[derive(Clone, Debug)]
pub struct RootGrant {
    path: String,
    writable: bool,
    device: u64,
    inode: u64,
    legacy: bool,
}

impl RootGrant {
    // Dynamic grants always recheck root-owned ancestors at dispatch.
    pub fn from_persisted(path: String, writable: bool, device: u64, inode: u64) -> Result<Self> {
        validate_root(&path)?;
        if inode == 0 {
            return Err("业务目录未授权".into());
        }
        Ok(Self {
            path,
            writable,
            device,
            inode,
            legacy: false,
        })
    }

    pub fn inspect(path: String, writable: bool) -> Result<Self> {
        Self::inspect_path(path, writable, false)
    }

    // Used for the frozen startup grant path only. Dynamic resolution never falls back to it.
    pub fn configured(path: String, writable: bool) -> Result<Self> {
        Self::inspect_path(path, writable, true)
    }

    fn inspect_path(path: String, writable: bool, legacy: bool) -> Result<Self> {
        validate_root(&path)?;
        let fd = open_root(&path, !legacy)?;
        let meta = File::from(fd)
            .metadata()
            .map_err(|_| "Agent 文件根身份无法核实")?;
        Ok(Self {
            path,
            writable,
            device: meta.dev(),
            inode: meta.ino(),
            legacy,
        })
    }

    pub fn identity(&self) -> (&str, bool, u64, u64) {
        (&self.path, self.writable, self.device, self.inode)
    }

    fn open(&self, root: &str, write: bool) -> Result<OwnedFd> {
        if self.path != root || (write && !self.writable) {
            return Err("业务目录未授权".into());
        }
        let fd = File::from(open_root(root, !self.legacy).map_err(|_| "业务目录不可访问")?);
        let meta = fd.metadata().map_err(|_| "业务目录不可访问")?;
        if (meta.dev(), meta.ino()) != (self.device, self.inode) {
            return Err("授权业务根目录身份已变化，须重新申请授权".into());
        }
        Ok(fd.into())
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Action {
    List,
    Read,
    Write,
    Copy,
    Move,
    Delete,
}

impl Action {
    pub(crate) fn writes(self) -> bool {
        !matches!(self, Self::List | Self::Read)
    }
}

pub(crate) struct Arguments {
    pub root: String,
    pub path: String,
    pub expected: String,
    pub content: String,
    pub target: String,
}

impl Files {
    pub(crate) async fn agent_call(
        &self,
        action: Action,
        args: Arguments,
        cancel: CancellationToken,
        authorize: impl FnOnce(&str, &CancellationToken) -> Result<RootGrant> + Send + 'static,
    ) -> Result<Value> {
        let guard = if action == Action::List {
            None
        } else {
            Some(tokio::select! {
                biased;
                _ = cancel.cancelled() => return Err("调用已取消".into()),
                lock = self.mutation.clone().lock_owned() => lock,
            })
        };
        tokio::task::spawn_blocking(move || {
            let _guard = guard;
            let grant = authorize(&args.root, &cancel)?;
            execute(&grant, action, args, &cancel)
        })
        .await
        .map_err(|_| "文件工具异常退出".to_owned())?
    }
}

fn execute(
    grant: &RootGrant,
    action: Action,
    args: Arguments,
    cancel: &CancellationToken,
) -> Result<Value> {
    let Arguments {
        root,
        path,
        expected,
        content,
        target,
    } = args;
    let dir = action == Action::List;
    if action == Action::Write
        && (expected.is_empty() || content.len() > TEXT_LIMIT || content.contains('\0'))
    {
        return Err("必须提供预期版本和 256 KiB 内有效文本".into());
    }
    if matches!(action, Action::Copy | Action::Move | Action::Delete)
        && (expected.is_empty() || expected == "missing")
    {
        return Err("必须提供源文件的精确内容版本".into());
    }
    let relative = relative_path(&root, &path, dir)?;
    active(cancel)?;
    let scope = grant.open(&root, action.writes())?;
    if dir {
        return list(&scope, &root, &path, relative, cancel);
    }
    let (parent, name) = open_parent(&scope, relative)?;
    if action == Action::Write {
        return write(&parent, name, &root, &path, content, &expected, cancel);
    }
    let source = Text::open(&parent, name, action == Action::Read)?;
    if action == Action::Read {
        active(cancel)?;
        return Ok(json!({"root":root,"path":path,"content":source.data,"version":source.version}));
    }
    if source.version != expected {
        return Err("源文件版本已变化，请重新读取并审批".into());
    }
    if action == Action::Delete {
        source.verify(&parent, name)?;
        active(cancel)?;
        unlinkat(&parent, name, UnlinkatFlags::NoRemoveDir)
            .map_err(|_| "删除失败，请回读实际状态")?;
        fsync(&parent).map_err(|_| "删除已提交但目录同步失败，请回读实际状态")?;
        return Ok(json!({"root":root,"path":path,"deleted":true}));
    }
    if path == target {
        return Err("源文件与目标不能相同".into());
    }
    let (dest, dest_name) = open_parent(&scope, relative_path(&root, &target, false)?)?;
    source.verify(&parent, name)?;
    active(cancel)?;
    let action = if action == Action::Move {
        rename_noreplace(&parent, name, &dest, dest_name)
            .map_err(|_| "移动失败，目标可能已存在；请回读实际状态")?;
        fsync(&parent).map_err(|_| "移动已提交但源目录同步失败，请回读实际状态")?;
        "move"
    } else {
        let staged = Temporary::new(&dest).map_err(|_| "复制准备失败")?;
        fchmod(&staged.file, Mode::S_IRUSR | Mode::S_IWUSR)
            .map_err(|_| "无法固定副本为私有权限，复制已取消")?;
        staged
            .write_text(&source.data)
            .map_err(|_| "复制写入失败")?;
        source.verify(&parent, name)?;
        active(cancel)?;
        staged
            .publish(dest_name, false)
            .map_err(|_| "复制发布失败，目标可能已存在")?;
        "copy"
    };
    fsync(&dest).map_err(|_| "文件变更已提交但目标目录同步失败，请回读实际状态")?;
    active(cancel)?;
    Ok(json!({"root":root,"path":path,"target":target,"action":action,"version":source.version}))
}

fn list(
    scope: &OwnedFd,
    root: &str,
    path: &str,
    relative: &Path,
    cancel: &CancellationToken,
) -> Result<Value> {
    let dir = open_relative(scope, relative)?;
    let mut listing =
        Dir::openat(&dir, ".", DIRECTORY, Mode::empty()).map_err(|_| "读取业务目录失败")?;
    let mut rows = Vec::new();
    let mut names = Vec::new();
    for item in listing.iter() {
        active(cancel)?;
        let item = item.map_err(|_| "读取业务目录失败")?;
        let name = item.file_name().to_bytes();
        if !matches!(name, b"." | b"..") {
            names.push(OsStr::from_bytes(name).to_owned());
        }
        if names.len() == 501 {
            break;
        }
    }
    names.sort_unstable();
    let truncated = names.len() > 500;
    for name in names {
        let label = repair_utf8(name.as_bytes());
        if sensitive(&label) || protected(&Path::new(root).join(relative).join(&name)) {
            continue;
        }
        let Ok(stat) = fstatat(&dir, name.as_os_str(), AtFlags::AT_SYMLINK_NOFOLLOW) else {
            continue;
        };
        let kind = match SFlag::from_bits_truncate(stat.st_mode & SFlag::S_IFMT.bits()) {
            SFlag::S_IFDIR => "directory",
            SFlag::S_IFREG if stat.st_nlink == 1 => "file",
            _ => continue,
        };
        if rows.len() == 500 {
            break;
        }
        rows.push(json!({"name":label,"kind":kind,"size":stat.st_size}));
    }
    active(cancel)?;
    Ok(json!({"root":root,"path":path,"entries":rows,"truncated":truncated}))
}

fn write(
    parent: &OwnedFd,
    name: &OsStr,
    root: &str,
    path: &str,
    content: String,
    expected: &str,
    cancel: &CancellationToken,
) -> Result<Value> {
    let existing = if expected == "missing" {
        None
    } else {
        let file = Text::open(parent, name, false)?;
        check_acl(&file.file)?;
        if file.version != expected {
            return Err("文件内容版本已变化，请重新读取并审批".into());
        }
        Some(file)
    };
    let staged = Temporary::new(parent).map_err(|_| "新建准备失败")?;
    if let Some(existing) = &existing {
        fchown(
            &staged.file,
            Some(Uid::from_raw(existing.stat.st_uid)),
            Some(Gid::from_raw(existing.stat.st_gid)),
        )
        .map_err(|_| "无法保留文件属主，替换已取消")?;
        fchmod(
            &staged.file,
            Mode::from_bits_truncate(existing.stat.st_mode & 0o777),
        )
        .map_err(|_| "无法保留文件权限，替换已取消")?;
        check_acl(&staged.file)?;
    }
    staged
        .write_text(&content)
        .map_err(|_| "文件写入结果未确认，请重新读取，不能自动重试")?;
    active(cancel)?;
    if let Some(existing) = &existing {
        existing.verify(parent, name)?;
        check_acl(&existing.file)?;
        active(cancel)?;
        staged
            .publish(name, true)
            .map_err(|_| "替换失败，请回读确认实际状态")?;
    } else {
        staged
            .publish(name, false)
            .map_err(|_| "新建被拒绝：目标可能已存在，请重新读取")?;
    }
    drop(staged);
    fsync(parent).map_err(|_| "文件已发布但目录同步失败，请回读确认")?;
    active(cancel)?;
    Ok(
        json!({"root":root,"path":path,"created":existing.is_none(),"version":digest(content.as_bytes())}),
    )
}

struct Text {
    file: File,
    stat: FileStat,
    data: String,
    version: String,
}

impl Text {
    fn open(parent: &OwnedFd, name: &OsStr, read_only: bool) -> Result<Self> {
        let flags = OFlag::O_RDONLY | OFlag::O_NOFOLLOW | OFlag::O_NONBLOCK | OFlag::O_CLOEXEC;
        let not_readable = if read_only {
            "业务文件不可读取"
        } else {
            "文件不可读取或为链接"
        };
        let file =
            File::from(openat(parent, name, flags, Mode::empty()).map_err(|_| not_readable)?);
        let invalid = if read_only {
            "仅允许读取不超过 256 KiB 的单链接普通文本文件"
        } else {
            "仅允许 256 KiB 内的单链接普通文本"
        };
        let stat = fstat(&file).map_err(|_| invalid)?;
        if !single_regular(&stat) || stat.st_size > TEXT_LIMIT as i64 {
            return Err(invalid.into());
        }
        let data = text_from(&file).map_err(|_| {
            if read_only {
                "文件不是有效的受限文本"
            } else {
                invalid
            }
        })?;
        let version = digest(data.as_bytes());
        Ok(Self {
            file,
            stat,
            data,
            version,
        })
    }

    fn verify(&self, dir: &OwnedFd, name: &OsStr) -> Result<()> {
        let changed = "文件身份已变化，请重新读取并审批";
        let st = fstatat(dir, name, AtFlags::AT_SYMLINK_NOFOLLOW).map_err(|_| changed)?;
        if !single_regular(&st)
            || st.st_dev != self.stat.st_dev
            || st.st_ino != self.stat.st_ino
            || st.st_mode != self.stat.st_mode
            || st.st_uid != self.stat.st_uid
            || st.st_gid != self.stat.st_gid
        {
            return Err(changed.into());
        }
        let mut file = &self.file;
        file.rewind().map_err(|_| "文件版本无法复核")?;
        let data = text_from(&mut file).map_err(|_| "文件版本已变化，请重新读取并审批")?;
        if digest(data.as_bytes()) != self.version {
            return Err("文件版本已变化，请重新读取并审批".into());
        }
        Ok(())
    }
}

struct Temporary<'a> {
    parent: &'a OwnedFd,
    name: OsString,
    file: File,
}

impl<'a> Temporary<'a> {
    fn new(parent: &'a OwnedFd) -> Result<Self> {
        let mut raw = [0; 16];
        getrandom::fill(&mut raw).map_err(|error| error.to_string())?;
        let name = OsString::from(format!(".elysian-agent-{:032x}", u128::from_ne_bytes(raw)));
        let flags =
            OFlag::O_WRONLY | OFlag::O_CREAT | OFlag::O_EXCL | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC;
        let file = File::from(
            openat(
                parent,
                name.as_os_str(),
                flags,
                Mode::S_IRUSR | Mode::S_IWUSR,
            )
            .map_err(|error| error.to_string())?,
        );
        Ok(Self { parent, name, file })
    }

    fn write_text(&self, content: &str) -> std::io::Result<()> {
        (&self.file).write_all(content.as_bytes())?;
        self.file.sync_all()
    }

    fn publish(&self, name: &OsStr, overwrite: bool) -> nix::Result<()> {
        let stage = fstat(&self.file)?;
        let current = fstatat(
            self.parent,
            self.name.as_os_str(),
            AtFlags::AT_SYMLINK_NOFOLLOW,
        )?;
        if !single_regular(&current)
            || current.st_dev != stage.st_dev
            || current.st_ino != stage.st_ino
        {
            return Err(Errno::ESTALE);
        }
        if overwrite {
            renameat(self.parent, self.name.as_os_str(), self.parent, name)
        } else {
            linkat(
                self.parent,
                self.name.as_os_str(),
                self.parent,
                name,
                AtFlags::empty(),
            )
        }
    }
}

impl Drop for Temporary<'_> {
    fn drop(&mut self) {
        if let (Ok(current), Ok(owned)) = (
            fstatat(
                self.parent,
                self.name.as_os_str(),
                AtFlags::AT_SYMLINK_NOFOLLOW,
            ),
            fstat(&self.file),
        ) && current.st_dev == owned.st_dev
            && current.st_ino == owned.st_ino
        {
            let _ = unlinkat(
                self.parent,
                self.name.as_os_str(),
                UnlinkatFlags::NoRemoveDir,
            );
        }
    }
}

fn text_from(file: impl Read) -> Result<String> {
    let mut data = Vec::new();
    file.take(TEXT_LIMIT as u64 + 1)
        .read_to_end(&mut data)
        .map_err(|error| error.to_string())?;
    if data.len() > TEXT_LIMIT || data.contains(&0) {
        return Err("文件不是有效的受限文本".into());
    }
    String::from_utf8(data).map_err(|_| "文件不是有效的受限文本".into())
}

fn single_regular(stat: &FileStat) -> bool {
    stat.st_mode & SFlag::S_IFMT.bits() == SFlag::S_IFREG.bits() && stat.st_nlink == 1
}

#[cfg(target_os = "linux")]
fn check_acl(file: &File) -> Result<()> {
    use std::os::fd::AsRawFd;
    // A null buffer of length zero queries the ACL size without reading any data.
    let size = unsafe {
        nix::libc::fgetxattr(
            file.as_raw_fd(),
            c"system.posix_acl_access".as_ptr(),
            std::ptr::null_mut(),
            0,
        )
    };
    if size == 0 || (size < 0 && matches!(Errno::last(), Errno::ENODATA | Errno::ENOTSUP)) {
        return Ok(());
    }
    Err("文件含扩展 ACL 或无法核验权限，禁止替换以免改变访问权限".into())
}

#[cfg(not(target_os = "linux"))]
fn check_acl(_: &File) -> Result<()> {
    Err("当前平台无法安全核验扩展 ACL，禁止替换已有文件".into())
}

fn validate_root(root: &str) -> Result<()> {
    if root.starts_with('/')
        && !root.contains('\0')
        && !matches!(root, "/" | "/home" | "/Users" | "/var" | "/tmp")
        && root[1..]
            .split('/')
            .all(|part| !matches!(part, "" | "." | "..") && !sensitive(part))
        && !protected(Path::new(root))
    {
        Ok(())
    } else {
        Err("Agent 文件根必须是独立业务目录".into())
    }
}

fn open_root(path: &str, trusted: bool) -> Result<OwnedFd> {
    let mut fd = open("/", DIRECTORY, Mode::empty()).map_err(|error| error.to_string())?;
    for name in path.trim_start_matches('/').split('/') {
        if trusted {
            let st = fstat(&fd)
                .map_err(|_| "授权目录的所有祖先必须由 root 持有且不可被组或其他用户写入")?;
            if st.st_uid != 0 || st.st_mode & 0o022 != 0 {
                return Err("授权目录的所有祖先必须由 root 持有且不可被组或其他用户写入".into());
            }
        }
        fd = openat(&fd, name, DIRECTORY, Mode::empty())
            .map_err(|_| "Agent 文件根必须是现存无链接目录")?;
    }
    Ok(fd)
}

fn open_relative(root: &OwnedFd, path: &Path) -> Result<OwnedFd> {
    let mut fd = root.try_clone().map_err(|_| "业务目录不可访问")?;
    for name in path {
        fd = openat(&fd, name, DIRECTORY, Mode::empty())
            .map_err(|_| "文件父目录不可访问或含链接")?;
    }
    Ok(fd)
}

fn open_parent<'a>(root: &OwnedFd, path: &'a Path) -> Result<(OwnedFd, &'a OsStr)> {
    let fd = open_relative(root, path.parent().expect("validated relative file path"))?;
    Ok((fd, path.file_name().expect("validated file name")))
}

fn relative_path<'a>(root: &str, path: &'a str, directory: bool) -> Result<&'a Path> {
    if directory && matches!(path, "" | ".") {
        return Ok(Path::new(""));
    }
    if path.is_empty()
        || path.starts_with('/')
        || path.contains(['\\', '\0', '\r', '\n'])
        || path
            .split('/')
            .skip_while(|part| *part == "..")
            .any(|part| matches!(part, "" | "." | ".."))
    {
        return Err("文件路径须为规范相对路径".into());
    }
    if path.split('/').any(|part| part == ".." || sensitive(part)) {
        return Err("文件路径包含禁用内容".into());
    }
    if protected(&Path::new(root).join(path)) {
        return Err(PROTECTED.into());
    }
    Ok(Path::new(path))
}

fn protected(path: &Path) -> bool {
    [
        "/etc",
        "/proc",
        "/sys",
        "/dev",
        "/boot",
        "/bin",
        "/sbin",
        "/usr",
        "/lib",
        "/lib64",
        "/run",
        "/root",
        "/var/run",
        "/var/log",
        "/var/cache",
        "/var/spool",
        "/var/lib/docker",
        "/var/lib/containerd",
        "/var/lib/elysian",
        "/var/lib/apt",
        "/var/lib/dpkg",
        "/var/lib/systemd",
    ]
    .iter()
    .any(|prefix| path.starts_with(prefix))
}

fn sensitive(name: &str) -> bool {
    let name: String = name
        .chars()
        .map(|ch| ch.to_lowercase().next().expect("simple lowercase"))
        .collect();
    name.starts_with(".env")
        || name.starts_with(".elysian-")
        || [
            ".ssh",
            ".aws",
            ".azure",
            ".config",
            ".docker",
            ".elysian",
            ".git",
            "credentials",
            "secrets",
            "node_modules",
        ]
        .contains(&name.as_str())
        || [".pem", ".key", ".p12", ".pfx", ".keystore", ".kdbx"]
            .iter()
            .any(|suffix| name.ends_with(suffix))
        || ["credential", "private_key", "secret"]
            .iter()
            .any(|part| name.contains(part))
}

fn active(cancel: &CancellationToken) -> Result<()> {
    if cancel.is_cancelled() {
        Err("调用已取消".into())
    } else {
        Ok(())
    }
}

fn digest(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}
