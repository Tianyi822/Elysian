use super::{Error, Result};
use nix::{
    dir::Dir,
    fcntl::{AtFlags, OFlag, open, openat},
    sys::stat::{Mode, SFlag, fstat, fstatat},
};
use sha2::{Digest, Sha256};
use std::{
    fs::{self, File, OpenOptions},
    io::{self, Read, Seek},
    os::{
        fd::AsFd,
        unix::{
            ffi::OsStrExt,
            fs::{DirBuilderExt, MetadataExt, OpenOptionsExt},
        },
    },
    path::{Path, PathBuf},
};
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

const MAX_BYTES: u64 = 128 << 20;
const MAX_FILES: usize = 512;
const DIR: OFlag = OFlag::O_DIRECTORY
    .union(OFlag::O_CLOEXEC)
    .union(OFlag::O_NOFOLLOW);

pub(super) struct Archive {
    path: PathBuf,
    pub(super) file: File,
    pub(super) length: u64,
    pub(super) dockerfile: String,
}

impl Archive {
    pub(super) fn create(
        workspace: &Path,
        context: &str,
        dockerfile: &str,
        path: PathBuf,
        clock: &BuildClock,
    ) -> Result<Self> {
        let workspace = fs::canonicalize(workspace)?;
        let requested = workspace.join(context);
        let resolved = fs::canonicalize(&requested)?;
        if !resolved.starts_with(&workspace)
            || resolved != requested.components().collect::<PathBuf>()
        {
            return Err(Error::Invalid("构建上下文必须是工作区内的相对路径".into()));
        }
        let wanted = Path::new(dockerfile)
            .strip_prefix(context)
            .unwrap_or_else(|_| Path::new(dockerfile));
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(path.parent().expect("archive has parent"))?;
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&path)?;
        let mut archive = Self {
            path,
            file,
            length: 0,
            dockerfile: String::new(),
        };
        let mut tar = tar::Builder::new(&mut archive.file);
        visit(
            &resolved,
            clock,
            |relative, file| {
                let info = file.metadata()?;
                let mut header = tar::Header::new_ustar();
                header.set_mode(info.mode() & 0o777);
                header.set_mtime(info.mtime().max(0) as u64);
                header.set_size(info.len());
                header.set_entry_type(tar::EntryType::Regular);
                // append_data supplies the path and recomputes the checksum.
                tar.append_data(
                    &mut header,
                    relative,
                    CheckedReader {
                        reader: (&mut *file).take(info.len()),
                        clock,
                    },
                )?;
                unchanged(file, &info, "打包", relative)?;
                Ok(())
            },
            false,
        )?;
        tar.finish()?;
        drop(tar);
        archive.file.sync_all()?;
        archive.length = archive.file.metadata()?.len();
        archive.file.rewind()?;
        {
            let mut tar = tar::Archive::new(&mut archive.file);
            for entry in tar.entries()? {
                clock.check()?;
                let entry = entry?;
                if entry.path()? == wanted {
                    let mut text = Vec::new();
                    entry
                        .take(super::MAX_TEXT_BYTES + 1)
                        .read_to_end(&mut text)?;
                    if text.len() as u64 > super::MAX_TEXT_BYTES {
                        return Err(Error::TooLarge(super::MAX_TEXT_BYTES));
                    }
                    if text.contains(&0) {
                        return Err(io::Error::other("Dockerfile 不是 UTF-8 文本").into());
                    }
                    archive.dockerfile = String::from_utf8(text)
                        .map_err(|_| io::Error::other("Dockerfile 不是 UTF-8 文本"))?;
                    archive.file.rewind()?;
                    return Ok(archive);
                }
            }
        }
        Err(io::Error::other(format!(
            "打包构建上下文失败：打包快照中未找到 Dockerfile：{}",
            wanted.display()
        ))
        .into())
    }
}

impl Drop for Archive {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

pub(super) fn digest(workspace: &Path, clock: &BuildClock) -> Result<String> {
    let mut hash = Sha256::new();
    let workspace = fs::canonicalize(workspace)?;
    visit(
        &workspace,
        clock,
        |relative, file| {
            let info = file.metadata()?;
            let raw = relative.as_os_str().as_encoded_bytes();
            hash.update((raw.len() as u64).to_be_bytes());
            hash.update(raw);
            hash.update(info.len().to_be_bytes());
            let reader = (&mut *file).take(info.len() + 1);
            let bytes = io::copy(&mut CheckedReader { reader, clock }, &mut hash)?;
            if bytes != info.len() {
                return Err(io::Error::other("生成快照时文件内容发生变化"));
            }
            unchanged(file, &info, "生成快照", relative)
        },
        true,
    )?;
    Ok(format!("{:x}", hash.finalize()))
}

fn unchanged(
    file: &File,
    before: &fs::Metadata,
    operation: &str,
    relative: &Path,
) -> io::Result<()> {
    let after = file.metadata()?;
    if after.len() != before.len() || after.modified()? != before.modified()? {
        return Err(io::Error::other(format!(
            "{operation} {} 时文件发生变化，请重试",
            relative.display()
        )));
    }
    Ok(())
}

fn visit(
    root: &Path,
    clock: &BuildClock,
    mut file: impl FnMut(&Path, &mut File) -> io::Result<()>,
    digest: bool,
) -> io::Result<()> {
    let dir = open_directory(root)?;
    let mut count = 0;
    let mut bytes = 0_u64;
    walk(&dir, Path::new(""), clock, &mut |path, entry: &mut File| {
        count += 1;
        bytes = bytes.saturating_add(entry.metadata()?.len());
        if count > MAX_FILES || bytes > MAX_BYTES {
            let message = if digest {
                "工作区内容超过构建快照上限"
            } else if count > MAX_FILES {
                "构建上下文文件数超过上限 512 个，已中止"
            } else {
                "构建上下文超过上限 128 MiB，已中止"
            };
            return Err(io::Error::other(message));
        }
        file(path, entry)
    })
}

fn walk(
    dir: &impl AsFd,
    relative: &Path,
    clock: &BuildClock,
    file: &mut impl FnMut(&Path, &mut File) -> io::Result<()>,
) -> io::Result<()> {
    let mut listing = Dir::openat(dir, ".", DIR, Mode::empty())?;
    let mut names = Vec::new();
    for entry in listing.iter() {
        clock.check()?;
        let entry = entry?;
        if !matches!(entry.file_name().to_bytes(), b"." | b"..") {
            names.push(entry.file_name().to_owned());
        }
    }
    names.sort_unstable_by(|left, right| left.to_bytes().cmp(right.to_bytes()));
    for name in names {
        clock.check()?;
        let path = relative.join(std::ffi::OsStr::from_bytes(name.to_bytes()));
        let stat = fstatat(dir, name.as_c_str(), AtFlags::AT_SYMLINK_NOFOLLOW)?;
        match SFlag::from_bits_truncate(stat.st_mode) & SFlag::S_IFMT {
            SFlag::S_IFDIR => {
                let next = openat(dir, name.as_c_str(), DIR, Mode::empty())?;
                if path.components().count() >= 128 {
                    return Err(io::Error::other("构建上下文目录层级过深"));
                }
                walk(&next, &path, clock, file)?;
            }
            SFlag::S_IFREG => {
                let fd = openat(
                    dir,
                    name.as_c_str(),
                    OFlag::O_NOFOLLOW | OFlag::O_NONBLOCK | OFlag::O_CLOEXEC,
                    Mode::empty(),
                )?;
                let opened = fstat(&fd)?;
                if SFlag::from_bits_truncate(opened.st_mode) & SFlag::S_IFMT != SFlag::S_IFREG
                    || opened.st_ino != stat.st_ino
                    || opened.st_dev != stat.st_dev
                {
                    return Err(io::Error::other("生成快照时文件身份发生变化"));
                }
                let mut source = File::from(fd);
                file(&path, &mut source)?;
            }
            _ => {}
        }
    }
    Ok(())
}

pub(super) fn open_directory(root: &Path) -> io::Result<impl AsFd + use<>> {
    let mut dir = open(Path::new("/"), DIR, Mode::empty())?;
    for segment in root.components() {
        if let std::path::Component::Normal(name) = segment {
            dir = openat(&dir, name, DIR, Mode::empty())?;
        }
    }
    Ok(dir)
}

#[derive(Clone)]
pub(super) struct BuildClock {
    pub(super) cancel: CancellationToken,
    pub(super) deadline: Instant,
}

impl BuildClock {
    fn check(&self) -> io::Result<()> {
        if self.cancel.is_cancelled() {
            return Err(io::Error::other("构建已取消"));
        }
        if Instant::now() >= self.deadline {
            return Err(io::Error::new(io::ErrorKind::TimedOut, "构建任务超时"));
        }
        Ok(())
    }
}

struct CheckedReader<'a, R> {
    reader: R,
    clock: &'a BuildClock,
}

impl<R: Read> Read for CheckedReader<'_, R> {
    fn read(&mut self, output: &mut [u8]) -> io::Result<usize> {
        self.clock.check()?;
        let length = output.len().min(64 << 10);
        self.reader.read(&mut output[..length])
    }
}
