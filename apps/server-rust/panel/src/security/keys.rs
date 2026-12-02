use nix::{
    errno::Errno,
    fcntl::{AtFlags, OFlag, open, openat, renameat},
    sys::stat::{Mode, fchmod, fstatat, mkdirat},
    unistd::{Gid, Uid, UnlinkatFlags, fchown, unlinkat},
};
use std::{
    fs::File,
    io::{self, BufRead, BufReader, Read, Write},
    os::unix::fs::MetadataExt,
    path::Path,
};

const DIRECTORY: OFlag = OFlag::O_RDONLY
    .union(OFlag::O_CLOEXEC)
    .union(OFlag::O_DIRECTORY)
    .union(OFlag::O_NOFOLLOW);
const KEY_FILE: &str = "authorized_keys";
const KEY_BACKUP: &str = "authorized_keys.bak";
const MAX_KEYS_BYTES: u64 = 1 << 20;

pub(super) fn login_shell(shell: &str) -> bool {
    !matches!(
        Path::new(shell).file_name().and_then(|name| name.to_str()),
        Some("nologin" | "false")
    )
}

pub(super) struct Directory(File);

impl Directory {
    pub(super) fn for_account(home: &Path, uid: u32) -> io::Result<Option<Self>> {
        Self::open(home, uid, false)
    }

    pub(super) fn for_write(home: &Path, uid: u32) -> io::Result<Self> {
        Self::open(home, uid, true)?.ok_or_else(|| io::Error::other("无法确认账号 SSH 目录的归属"))
    }

    fn open(home: &Path, uid: u32, create: bool) -> io::Result<Option<Self>> {
        if !home.is_absolute() || home == Path::new("/") {
            return Err(io::Error::other("账号主目录无效"));
        }
        let home = match open(home, DIRECTORY, Mode::empty()) {
            Ok(dir) => File::from(dir),
            Err(Errno::ENOENT) => return Ok(None),
            Err(error) => return Err(error.into()),
        };
        if create {
            match mkdirat(&home, ".ssh", Mode::S_IRWXU) {
                Ok(()) | Err(Errno::EEXIST) => (),
                Err(error) => return Err(error.into()),
            }
        }
        let dir = match openat(&home, ".ssh", DIRECTORY, Mode::empty()) {
            Ok(dir) => File::from(dir),
            Err(Errno::ENOENT) => return Ok(None),
            Err(error) => return Err(error.into()),
        };
        let owner = dir.metadata()?.uid();
        if owner != uid && (owner != 0 || home.metadata()?.uid() != uid) {
            // userdel preserves the home and a recreated account can get a different UID.
            // An empty retained SSH directory needs no change. Leave any existing credentials
            // in a directory whose ownership cannot be verified for the new account.
            for name in [KEY_FILE, KEY_BACKUP] {
                match fstatat(&dir, name, AtFlags::AT_SYMLINK_NOFOLLOW) {
                    Err(Errno::ENOENT) => (),
                    Err(error) => return Err(error.into()),
                    Ok(_) => return Err(io::Error::other("无法确认账号 SSH 目录的归属")),
                }
            }
            return Ok(None);
        }
        Ok(Some(Self(dir)))
    }

    fn key_file(&self) -> io::Result<Option<File>> {
        let flags = OFlag::O_RDONLY | OFlag::O_CLOEXEC | OFlag::O_NOFOLLOW | OFlag::O_NONBLOCK;
        let file = match openat(&self.0, KEY_FILE, flags, Mode::empty()) {
            Ok(file) => File::from(file),
            Err(Errno::ENOENT) => return Ok(None),
            Err(error) => return Err(error.into()),
        };
        let metadata = file.metadata()?;
        if !metadata.is_file() || metadata.len() > MAX_KEYS_BYTES {
            return Err(io::Error::other("账号授权密钥文件类型或大小无效"));
        }
        Ok(Some(file))
    }

    pub(super) fn has_keys(&self) -> io::Result<bool> {
        let Some(file) = self.key_file()? else {
            return Ok(false);
        };
        let mut input = BufReader::new(file.take(MAX_KEYS_BYTES));
        let mut line = Vec::new();
        while input.read_until(b'\n', &mut line)? != 0 {
            if visible_key(&String::from_utf8_lossy(&line)).is_some() {
                return Ok(true);
            }
            line.clear();
        }
        Ok(false)
    }

    pub(super) fn key_lines(&self) -> io::Result<Vec<String>> {
        let Some(bytes) = self.read()? else {
            return Ok(Vec::new());
        };
        Ok(elysian_go_compat::repair_utf8(&bytes)
            .split('\n')
            .filter_map(visible_key)
            .map(str::to_owned)
            .collect())
    }

    pub(super) fn read(&self) -> io::Result<Option<Vec<u8>>> {
        let Some(file) = self.key_file()? else {
            return Ok(None);
        };
        let mut bytes = Vec::new();
        file.take(MAX_KEYS_BYTES + 1).read_to_end(&mut bytes)?;
        if bytes.len() as u64 > MAX_KEYS_BYTES {
            return Err(io::Error::other("账号授权密钥文件超过大小上限"));
        }
        Ok(Some(bytes))
    }

    pub(super) fn replace(
        &self,
        original: Option<&[u8]>,
        updated: &[u8],
        uid: u32,
        gid: u32,
    ) -> io::Result<()> {
        if updated.len() as u64 > MAX_KEYS_BYTES {
            return Err(io::Error::other("账号授权密钥文件超过大小上限"));
        }
        if self.read()?.as_deref() != original {
            return Err(io::Error::other("授权密钥已变更，请刷新后重试"));
        }
        if original.is_some() {
            match fstatat(&self.0, KEY_BACKUP, AtFlags::AT_SYMLINK_NOFOLLOW) {
                Ok(stat) if stat.st_mode & nix::libc::S_IFMT == nix::libc::S_IFREG => (),
                Err(Errno::ENOENT) => (),
                Ok(_) => return Err(io::Error::other("授权密钥备份不是普通文件")),
                Err(error) => return Err(error.into()),
            }
        }
        let uid = Some(Uid::from_raw(uid));
        let gid = Some(Gid::from_raw(gid));
        fchmod(&self.0, Mode::S_IRWXU)?;
        fchown(&self.0, uid, gid)?;
        if let Some(original) = original {
            self.write(KEY_BACKUP, original, uid, gid)?;
        }
        self.write(KEY_FILE, updated, uid, gid)?;
        if let Err(error) = self.0.sync_all() {
            eprintln!("账号授权密钥目录同步失败：{error}");
        }
        Ok(())
    }

    fn write(
        &self,
        name: &str,
        bytes: &[u8],
        uid: Option<Uid>,
        gid: Option<Gid>,
    ) -> io::Result<()> {
        let temp = format!(".elysian-{}.tmp", crate::random_id::uuid_v4()?);
        let flags = OFlag::O_WRONLY | OFlag::O_CLOEXEC | OFlag::O_CREAT | OFlag::O_EXCL;
        let mut file = File::from(openat(
            &self.0,
            temp.as_str(),
            flags,
            Mode::S_IRUSR | Mode::S_IWUSR,
        )?);
        let result = (|| {
            file.write_all(bytes)?;
            fchown(&file, uid, gid)?;
            file.sync_all()?;
            renameat(&self.0, temp.as_str(), &self.0, name)?;
            Ok(())
        })();
        if result.is_err() {
            let _ = unlinkat(&self.0, temp.as_str(), UnlinkatFlags::NoRemoveDir);
        }
        result
    }

    pub(super) fn remove_keys(&self, include_backup: bool) -> io::Result<()> {
        let names: &[&str] = if include_backup {
            &[KEY_FILE, KEY_BACKUP]
        } else {
            &[KEY_FILE]
        };
        for name in names {
            match unlinkat(&self.0, *name, UnlinkatFlags::NoRemoveDir) {
                Ok(()) | Err(Errno::ENOENT) => (),
                Err(error) => return Err(error.into()),
            }
        }
        Ok(())
    }
}

pub(super) fn visible_key(line: &str) -> Option<&str> {
    let visible = line.trim();
    (!visible.is_empty() && !visible.starts_with('#')).then_some(visible)
}
