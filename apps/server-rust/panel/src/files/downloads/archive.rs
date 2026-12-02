use super::{
    super::{
        has_control,
        walk::{MAX_DEPTH, MAX_NODES, open_directory},
    },
    unchanged,
};
use crate::files::{Error, Result, virtual_path};
use elysian_go_compat::repair_utf8;
use flate2::{Compression, write::GzEncoder};
use nix::{
    dir::Dir,
    errno::Errno,
    fcntl::{AtFlags, OFlag, openat, readlinkat},
    sys::stat::{Mode, SFlag, fchmod, fstat, fstatat, mkdirat},
    unistd::{UnlinkatFlags, unlinkat},
};
use std::{
    ffi::OsStr,
    fs::{self, File, Metadata},
    io::{self, Read, Seek, Write},
    os::{
        fd::OwnedFd,
        unix::{
            ffi::OsStrExt,
            fs::{DirBuilderExt, MetadataExt},
        },
    },
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
};
use tar::{Builder, EntryType, Header};
use tokio_util::sync::CancellationToken;

pub(super) const TOTAL_ARCHIVE_LIMIT: u64 = 20 << 30;
const ARCHIVE_LIMIT: u64 = 10 << 30;
const LIMIT_MESSAGE: &str = "目录规模超出操作上限（50000 个条目）";
const READ_ONLY: OFlag = OFlag::O_RDONLY
    .union(OFlag::O_NOFOLLOW)
    .union(OFlag::O_CLOEXEC)
    .union(OFlag::O_NONBLOCK);
const DIRECTORY: OFlag = READ_ONLY.union(OFlag::O_DIRECTORY);

pub(super) struct ArchiveDir(OwnedFd);

impl ArchiveDir {
    pub(super) fn open(path: &Path) -> io::Result<Self> {
        let parent = path.parent().expect("archive path has parent");
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(parent)?;
        let parent = open_directory(&fs::canonicalize(parent)?)?;
        let name = path.file_name().expect("archive directory name");
        match mkdirat(&parent, name, Mode::S_IRWXU) {
            Ok(()) | Err(Errno::EEXIST) => (),
            Err(error) => return Err(error.into()),
        }
        let fd = openat(&parent, name, DIRECTORY, Mode::empty())?;
        fchmod(&fd, Mode::S_IRWXU)?;
        let mut listing = Dir::openat(&fd, ".", DIRECTORY, Mode::empty())?;
        for entry in listing.iter() {
            let entry = entry?;
            let name = entry.file_name();
            if name.to_bytes().starts_with(b"download-")
                && !directory_mode(fstatat(&fd, name, AtFlags::AT_SYMLINK_NOFOLLOW)?.st_mode)
            {
                unlinkat(&fd, name, UnlinkatFlags::NoRemoveDir)?;
            }
        }
        Ok(Self(fd))
    }

    fn temporary(&self) -> io::Result<File> {
        let mut raw = [0; 16];
        getrandom::fill(&mut raw).map_err(|error| io::Error::other(error.to_string()))?;
        let name = format!("download-{:032x}.tar.gz", u128::from_ne_bytes(raw));
        let file = openat(
            &self.0,
            name.as_str(),
            OFlag::O_RDWR | OFlag::O_CREAT | OFlag::O_EXCL | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC,
            Mode::S_IRUSR | Mode::S_IWUSR,
        )?;
        unlinkat(&self.0, name.as_str(), UnlinkatFlags::NoRemoveDir)?;
        Ok(file.into())
    }

    pub(super) fn pack(
        &self,
        source: &File,
        metadata: &Metadata,
        resolved: &Path,
        name: &OsStr,
        cancel: &CancellationToken,
        mut budget: Budget,
    ) -> Result<(File, Budget)> {
        let mut file = self
            .temporary()
            .map_err(|error| Error::Failed(format!("无法准备下载临时目录：{error}")))?;
        {
            let writer = BudgetWriter {
                file: &mut file,
                cancel,
                budget: &mut budget,
            };
            let mut tar = Builder::new(GzEncoder::new(writer, Compression::default()));
            let mut member = name.to_owned();
            member.push("/");
            let mut header = Header::new_gnu();
            populate_header(&mut header, metadata);
            tar.append_data(&mut header, Path::new(&member), io::empty())
                .map_err(pack_error)?;
            write_directory(
                &mut tar,
                source,
                resolved,
                Path::new(name),
                0,
                &mut 0,
                cancel,
            )?;
            let gzip = tar.into_inner().map_err(pack_error)?;
            gzip.finish().map_err(pack_error)?;
        }
        file.rewind().map_err(pack_error)?;
        Ok((file, budget))
    }
}

fn directory_mode(mode: nix::libc::mode_t) -> bool {
    mode & SFlag::S_IFMT.bits() == SFlag::S_IFDIR.bits()
}

fn write_directory(
    tar: &mut Builder<impl Write>,
    dir: &File,
    source: &Path,
    archive: &Path,
    depth: usize,
    count: &mut usize,
    cancel: &CancellationToken,
) -> Result<()> {
    if depth >= MAX_DEPTH {
        return Err(Error::Invalid(LIMIT_MESSAGE.into()));
    }
    let mut listing = Dir::openat(dir, ".", DIRECTORY, Mode::empty()).map_err(nix_pack_error)?;
    for item in listing.iter() {
        check_cancel(cancel).map_err(pack_error)?;
        let item = item.map_err(nix_pack_error)?;
        let raw = item.file_name().to_bytes();
        if matches!(raw, b"." | b"..") {
            continue;
        }
        *count += 1;
        if *count > MAX_NODES {
            return Err(Error::Invalid(LIMIT_MESSAGE.into()));
        }
        if raw.contains(&b'/') || has_control(&repair_utf8(raw)) {
            return Err(Error::Invalid("目录包含无效文件名".into()));
        }
        let name = OsStr::from_bytes(raw);
        let path = source.join(name);
        if virtual_path(&path) {
            return Err(Error::Invalid("目录包含系统虚拟目录，无法下载".into()));
        }
        let member = archive.join(name);
        let before = fstatat(dir, name, AtFlags::AT_SYMLINK_NOFOLLOW).map_err(nix_pack_error)?;
        let kind = before.st_mode & SFlag::S_IFMT.bits();
        let mut header = Header::new_gnu();
        if kind == SFlag::S_IFLNK.bits() {
            let link = readlinkat(dir, name).map_err(nix_pack_error)?;
            if link.as_bytes().len() > 4096 {
                return Err(Error::Invalid("目录包含超长符号链接".into()));
            }
            header.set_entry_type(EntryType::Symlink);
            #[cfg_attr(
                target_os = "linux",
                allow(clippy::useless_conversion, reason = "macOS mode_t is u16")
            )]
            let mode = u32::from(before.st_mode & 0o777);
            header.set_mode(mode);
            header.set_uid(before.st_uid.into());
            header.set_gid(before.st_gid.into());
            header.set_size(0);
            tar.append_link(&mut header, &member, Path::new(&link))
                .map_err(pack_error)?;
            continue;
        }
        let directory = kind == SFlag::S_IFDIR.bits();
        if !directory && kind != SFlag::S_IFREG.bits() {
            return Err(Error::Invalid(
                "目录包含设备、管道或套接字，无法下载".into(),
            ));
        }
        let flags = if directory { DIRECTORY } else { READ_ONLY };
        let fd = openat(dir, name, flags, Mode::empty()).map_err(nix_pack_error)?;
        let actual = fstat(&fd).map_err(nix_pack_error)?;
        if actual.st_dev != before.st_dev
            || actual.st_ino != before.st_ino
            || actual.st_mode & SFlag::S_IFMT.bits() != kind
        {
            return Err(Error::Invalid("下载条目在打包期间被替换".into()));
        }
        let file = File::from(fd);
        let info = file.metadata().map_err(pack_error)?;
        populate_header(&mut header, &info);
        if directory {
            let mut suffix = member.as_os_str().to_owned();
            suffix.push("/");
            tar.append_data(&mut header, Path::new(&suffix), io::empty())
                .map_err(pack_error)?;
            write_directory(tar, &file, &path, &member, depth + 1, count, cancel)?;
        } else {
            let mut reader = Cancellable {
                file: &file,
                cancel,
            }
            .take(info.len());
            tar.append_data(&mut header, &member, &mut reader)
                .map_err(pack_error)?;
            if reader.limit() != 0 || !unchanged(&info, &file.metadata().map_err(pack_error)?) {
                return Err(Error::Invalid("文件在打包期间发生变化，请重试".into()));
            }
        }
    }
    Ok(())
}

fn populate_header(header: &mut Header, info: &Metadata) {
    header.set_metadata(info);
    header.set_mode(info.mode() & 0o7777);
}

struct Cancellable<'a> {
    file: &'a File,
    cancel: &'a CancellationToken,
}

impl Read for Cancellable<'_> {
    fn read(&mut self, bytes: &mut [u8]) -> io::Result<usize> {
        check_cancel(self.cancel)?;
        self.file.read(bytes)
    }
}

pub(super) struct Budget {
    total: Arc<AtomicU64>,
    limit: u64,
    used: u64,
}

impl Budget {
    pub(super) fn new(total: Arc<AtomicU64>, limit: u64) -> Self {
        Self {
            total,
            limit,
            used: 0,
        }
    }

    pub(super) fn used(&self) -> u64 {
        self.used
    }
}

impl Drop for Budget {
    fn drop(&mut self) {
        self.total.fetch_sub(self.used, Ordering::AcqRel);
    }
}

struct BudgetWriter<'a> {
    file: &'a mut File,
    cancel: &'a CancellationToken,
    budget: &'a mut Budget,
}

#[derive(Debug)]
struct Limit(&'static str);

impl std::fmt::Display for Limit {
    fn fmt(&self, out: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        out.write_str(self.0)
    }
}
impl std::error::Error for Limit {}

impl Write for BudgetWriter<'_> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        check_cancel(self.cancel)?;
        let size = bytes.len() as u64;
        if size > ARCHIVE_LIMIT - self.budget.used {
            return Err(io::Error::other(Limit("目录压缩包超过 10 GiB 上限")));
        }
        self.budget
            .total
            .try_update(Ordering::AcqRel, Ordering::Acquire, |used| {
                used.checked_add(size)
                    .filter(|total| *total <= self.budget.limit)
            })
            .map_err(|_| io::Error::other(Limit("下载压缩包暂存总量超过 20 GiB 上限")))?;
        let result = self.file.write(bytes);
        let written = result.as_ref().copied().unwrap_or(0) as u64;
        self.budget.used += written;
        self.budget
            .total
            .fetch_sub(size - written, Ordering::AcqRel);
        result
    }

    fn flush(&mut self) -> io::Result<()> {
        self.file.flush()
    }
}

fn check_cancel(cancel: &CancellationToken) -> io::Result<()> {
    // Read/Write adapters retry Interrupted, so cancellation must be a terminal error.
    if cancel.is_cancelled() {
        return Err(io::Error::other("下载准备已取消"));
    }
    Ok(())
}

fn pack_error(error: io::Error) -> Error {
    if let Some(limit) = error
        .get_ref()
        .and_then(|error| error.downcast_ref::<Limit>())
    {
        return Error::Transfer(413, limit.0);
    }
    Error::Failed(format!("目录打包失败：{error}"))
}

fn nix_pack_error(error: Errno) -> Error {
    pack_error(error.into())
}
