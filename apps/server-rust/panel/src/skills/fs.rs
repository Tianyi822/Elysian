use super::{Error, LARGE, Result, STORAGE};
use nix::{
    errno::Errno,
    fcntl::{OFlag, open, openat, renameat},
    sys::stat::{Mode, mkdirat},
    unistd::{UnlinkatFlags, unlinkat},
};
use std::{
    ffi::OsStr,
    fs::File,
    io::{self, Read, Write},
    os::fd::{AsFd, OwnedFd},
    path::{Component, Path},
};
use unicode_general_category::{GeneralCategory, get_general_category};

pub(super) const UNSAFE_FILE: Error =
    Error::new(400, "unsafe-file", "技能包仅允许普通文件，不允许链接或设备");
const UNSAFE_PATH: Error = Error::new(400, "unsafe-path", "技能目录不可访问或包含符号链接");
const DIR: OFlag = OFlag::O_RDONLY
    .union(OFlag::O_DIRECTORY)
    .union(OFlag::O_NOFOLLOW)
    .union(OFlag::O_CLOEXEC);
const READ: OFlag = OFlag::O_RDONLY
    .union(OFlag::O_NOFOLLOW)
    .union(OFlag::O_NONBLOCK)
    .union(OFlag::O_CLOEXEC);
const CREATE: OFlag = OFlag::O_WRONLY
    .union(OFlag::O_CREAT)
    .union(OFlag::O_EXCL)
    .union(OFlag::O_NOFOLLOW)
    .union(OFlag::O_CLOEXEC);
const OWNER_ONLY: Mode = Mode::S_IRUSR.union(Mode::S_IWUSR);

pub(super) fn hex(value: &str, len: usize) -> bool {
    value.len() == len
        && value
            .bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

pub(super) fn valid_id(value: &str, prefix: &str) -> bool {
    value
        .strip_prefix(prefix)
        .is_some_and(|value| hex(value, 32))
}

pub(super) fn id(prefix: &str) -> Result<String> {
    let mut bytes = [0; 16];
    getrandom::fill(&mut bytes).map_err(|_| STORAGE)?;
    Ok(format!("{prefix}{:032x}", u128::from_be_bytes(bytes)))
}

pub(super) fn invisible(text: &str) -> bool {
    use GeneralCategory::*;
    text.chars().any(|ch| {
        ch != ' '
            && matches!(
                get_general_category(ch),
                Control
                    | Format
                    | Surrogate
                    | PrivateUse
                    | Unassigned
                    | LineSeparator
                    | ParagraphSeparator
                    | SpaceSeparator
            )
    })
}

pub(super) fn relative(value: &str) -> Result<&str> {
    if value.len() > 1024
        || value.contains(['\\', '\0'])
        || value
            .split('/')
            .any(|part| matches!(part, "" | "." | "..") || invisible(part))
    {
        return Err(Error::new(400, "invalid-path", "技能文件路径无效"));
    }
    Ok(value)
}

pub(super) fn directory(path: &Path, create: bool) -> Result<File> {
    if !path.is_absolute() {
        return Err(Error::new(400, "invalid-path", "技能存储必须使用绝对路径"));
    }
    let mut parts = Vec::new();
    for part in path.components() {
        match part {
            Component::ParentDir => {
                parts.pop();
            }
            Component::Normal(name) => parts.push(name),
            _ => {}
        }
    }
    let mut parent = open("/", DIR, Mode::empty()).map_err(|_| STORAGE)?;
    for name in parts {
        parent = subdirectory(&parent, name, create)?;
    }
    Ok(parent.into())
}

pub(super) fn subdirectory(parent: impl AsFd, name: &OsStr, create: bool) -> Result<OwnedFd> {
    match openat(&parent, name, DIR, Mode::empty()) {
        Ok(fd) => Ok(fd),
        Err(Errno::ENOENT) if create => {
            match mkdirat(&parent, name, Mode::S_IRWXU) {
                Ok(()) | Err(Errno::EEXIST) => {}
                Err(_) => return Err(UNSAFE_PATH),
            }
            openat(parent, name, DIR, Mode::empty()).map_err(|_| UNSAFE_PATH)
        }
        Err(_) => Err(UNSAFE_PATH),
    }
}

pub(super) fn regular(parent: impl AsFd, name: &OsStr) -> io::Result<File> {
    let file = File::from(openat(parent, name, READ, Mode::empty())?);
    if !file.metadata()?.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "regular file required",
        ));
    }
    Ok(file)
}

pub(super) fn open_file(path: &Path) -> Result<File> {
    let dir = directory(path.parent().ok_or(STORAGE)?, false)?;
    regular(dir, path.file_name().ok_or(STORAGE)?).map_err(|_| UNSAFE_FILE)
}

pub(super) fn create_file(path: &Path) -> Result<File> {
    let dir = directory(path.parent().ok_or(STORAGE)?, true)?;
    let fd =
        openat(dir, path.file_name().ok_or(STORAGE)?, CREATE, OWNER_ONLY).map_err(|_| STORAGE)?;
    Ok(fd.into())
}

pub(super) fn lock(dir: &File, name: &OsStr) -> Result<nix::fcntl::Flock<File>> {
    use nix::fcntl::{Flock, FlockArg};
    let flags =
        OFlag::O_RDWR | OFlag::O_CREAT | OFlag::O_NOFOLLOW | OFlag::O_NONBLOCK | OFlag::O_CLOEXEC;
    let file = File::from(openat(dir, name, flags, OWNER_ONLY).map_err(|_| STORAGE)?);
    if !file.metadata().map_err(|_| STORAGE)?.is_file() {
        return Err(STORAGE);
    }
    Flock::lock(file, FlockArg::LockExclusiveNonblock).map_err(|(_, error)| {
        if error == Errno::EWOULDBLOCK {
            Error::new(503, "skill-store-busy", "技能存储已由其他进程持有")
        } else {
            STORAGE
        }
    })
}

pub(super) fn read(file: File, limit: usize) -> Result<Vec<u8>> {
    let mut raw = Vec::new();
    file.take(limit as u64 + 1)
        .read_to_end(&mut raw)
        .map_err(|_| STORAGE)?;
    if raw.len() > limit {
        return Err(LARGE);
    }
    Ok(raw)
}

pub(super) enum ReplaceError {
    BeforeRename(Error),
    DirectorySync,
}

pub(super) fn replace(
    dir: &File,
    name: &OsStr,
    raw: &[u8],
) -> std::result::Result<(), ReplaceError> {
    let temporary = id(".skill-").map_err(ReplaceError::BeforeRename)?;
    let result = (|| {
        let mut file = File::from(openat(dir, temporary.as_str(), CREATE, OWNER_ONLY)?);
        file.write_all(raw)?;
        file.sync_all()?;
        renameat(dir, temporary.as_str(), dir, name)?;
        Ok::<_, io::Error>(())
    })();
    if result.is_err() {
        let _ = unlinkat(dir, temporary.as_str(), UnlinkatFlags::NoRemoveDir);
        return Err(ReplaceError::BeforeRename(STORAGE));
    }
    dir.sync_all().map_err(|_| ReplaceError::DirectorySync)
}
