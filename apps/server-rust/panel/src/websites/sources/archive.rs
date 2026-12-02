use super::Limits;
use flate2::read::MultiGzDecoder;
use std::{
    ffi::{OsStr, OsString},
    fs::{self, File, OpenOptions},
    io::{self, BufReader, Read, Seek, SeekFrom},
    os::unix::{
        ffi::{OsStrExt, OsStringExt},
        fs::OpenOptionsExt,
    },
    path::{Component, Path, PathBuf},
};
use tokio_util::sync::CancellationToken;
use zip::{ZipReadOptions, unstable::read::ZipIterable};

pub(super) fn extract(
    path: &Path,
    root: &Path,
    limits: Limits,
    cancelled: &CancellationToken,
) -> io::Result<()> {
    let mut file = BufReader::new(File::open(path)?);
    let mut magic = [0; 4];
    file.read_exact(&mut magic)
        .map_err(|_| invalid("压缩包损坏"))?;
    file.seek(SeekFrom::Start(0))?;
    let budget = Budget {
        remaining: limits.expanded,
        entries: limits.entries,
        root,
        cancelled,
    };
    match magic[..2] {
        [b'P', b'K'] => extract_zip(file, path, budget),
        [0x1f, 0x8b] => {
            let mut reader = Cancellable(MultiGzDecoder::new(file), cancelled);
            let remaining = extract_tar_entries(&mut reader, budget, None)?;
            if io::copy(
                &mut reader.take(remaining.saturating_add(1)),
                &mut io::sink(),
            )? > remaining
            {
                return Err(invalid("压缩包尾部数据超过展开上限"));
            }
            Ok(())
        }
        _ => Err(invalid("仅支持 ZIP 或 tar.gz 压缩包")),
    }
}

fn extract_zip(reader: BufReader<File>, path: &Path, mut budget: Budget<'_>) -> io::Result<()> {
    let mut archive =
        ZipIterable::try_new(reader, Default::default()).map_err(|_| invalid("ZIP 压缩包损坏"))?;
    if archive.len() as u64 > budget.entries {
        return Err(invalid("压缩包展开后超过条目上限"));
    }
    let reader = BufReader::new(File::open(path)?);
    let mut entries = archive.files_with_reader(
        reader,
        ZipReadOptions::default().enforce_header_consistency(true),
    )?;
    while let Some(entry) = entries.next() {
        let mut entry = entry?;
        let path = OsString::from_vec(entry.name_raw().to_vec());
        let mode = entry.unix_mode().unwrap_or(0o644);
        let directory = match mode & 0o170000 {
            0 => entry.is_dir(),
            0o040000 => true,
            0o100000 => entry.is_dir(),
            _ => return Err(invalid("压缩包不允许链接或特殊文件")),
        };
        budget.write(&path, entry.size(), mode, directory, &mut entry)?;
        let mut trailing = [0];
        if entry
            .read(&mut trailing)
            .map_err(|_| invalid("ZIP 大小或校验无效"))?
            != 0
        {
            return Err(invalid("ZIP 大小或校验无效"));
        }
    }
    Ok(())
}

pub(super) fn extract_checkout(
    reader: impl Read,
    root: &Path,
    limits: Limits,
    cancelled: &CancellationToken,
) -> io::Result<()> {
    extract_docker_archive(reader, root, limits, cancelled, Some(Path::new("app")))
}

pub(in crate::websites) fn extract_docker_archive(
    reader: impl Read,
    root: &Path,
    limits: Limits,
    cancelled: &CancellationToken,
    strip: Option<&Path>,
) -> io::Result<()> {
    let mut reader = Cancellable(reader, cancelled);
    let budget = Budget {
        remaining: limits.expanded,
        entries: limits.entries,
        root,
        cancelled,
    };
    extract_tar_entries(&mut reader, budget, strip)?;
    // Drain the archive's final blocks and report transport errors before publishing the source.
    io::copy(&mut reader, &mut io::sink())?;
    Ok(())
}

fn extract_tar_entries(
    reader: impl Read,
    mut budget: Budget<'_>,
    strip: Option<&Path>,
) -> io::Result<u64> {
    let mut archive = tar::Archive::new(reader);
    let mut extensions = TarExtensions::default();
    for entry in archive.entries()?.raw(true) {
        checked(budget.cancelled)?;
        let mut entry = entry.map_err(|_| invalid("TAR 压缩包损坏"))?;
        let kind = entry.header().entry_type();
        if kind.is_gnu_longname() || kind.is_pax_local_extensions() {
            extensions.read(&mut entry)?;
            continue;
        }
        if !kind.is_file() && !kind.is_dir() {
            return Err(invalid("压缩包不允许链接或特殊文件"));
        }
        let size = entry.size();
        if kind.is_dir() && size != 0 {
            return Err(invalid("TAR 目录大小无效"));
        }
        let override_path = extensions.path(size)?;
        let path = override_path
            .as_deref()
            .map(OsStr::as_bytes)
            .map(std::borrow::Cow::Borrowed)
            .unwrap_or_else(|| entry.path_bytes());
        let path = safe_path(OsStr::from_bytes(&path))?;
        let path = if let Some(strip) = strip {
            let rest = path
                .strip_prefix(strip)
                .map_err(|_| invalid("导出目录包含意外路径"))?;
            if rest.as_os_str().is_empty() && kind.is_dir() {
                continue;
            }
            rest
        } else {
            &path
        };
        let mode = entry.header().mode()?;
        budget.write(path.as_os_str(), size, mode, kind.is_dir(), &mut entry)?;
    }
    if extensions.long_name.is_some() || extensions.pax.is_some() {
        return Err(invalid("TAR 压缩包损坏"));
    }
    Ok(budget.remaining)
}

// tar's extended-name reader eagerly allocates extension payloads. Read bounded raw entries so
// metadata follows the same 1 MiB per-record limit as the Go archive reader.
#[derive(Default)]
struct TarExtensions {
    long_name: Option<OsString>,
    pax: Option<Pax>,
}

#[derive(Default)]
struct Pax {
    path: Option<OsString>,
    size: Option<u64>,
}

impl TarExtensions {
    fn read<R: Read>(&mut self, entry: &mut tar::Entry<'_, R>) -> io::Result<()> {
        if entry.size() > 1 << 20 {
            return Err(invalid("TAR 扩展数据超过上限"));
        }
        if entry.header().entry_type().is_gnu_longname() && self.long_name.is_none() {
            let mut name = Vec::new();
            entry.read_to_end(&mut name)?;
            name.truncate(
                name.iter()
                    .position(|byte| *byte == 0)
                    .unwrap_or(name.len()),
            );
            self.long_name = Some(OsString::from_vec(name));
            return Ok(());
        }
        if !entry.header().entry_type().is_pax_local_extensions() || self.pax.is_some() {
            return Err(invalid("TAR 扩展数据重复"));
        }
        let mut pax = Pax::default();
        if let Some(records) = entry.pax_extensions()? {
            for data in records {
                let data = data?;
                match data.key_bytes() {
                    b"path" => pax.path = Some(OsString::from_vec(data.value_bytes().to_vec())),
                    b"size" => {
                        pax.size = Some(
                            data.value()
                                .ok()
                                .and_then(|value| value.parse().ok())
                                .ok_or_else(|| invalid("TAR 文件大小无效"))?,
                        )
                    }
                    key if key.starts_with(b"GNU.sparse.") => {
                        return Err(invalid("压缩包不允许链接或特殊文件"));
                    }
                    _ => {}
                }
            }
        }
        self.pax = Some(pax);
        Ok(())
    }

    fn path(&mut self, size: u64) -> io::Result<Option<OsString>> {
        let pax = self.pax.take().unwrap_or_default();
        if pax.size.is_some_and(|declared| declared != size) {
            return Err(invalid("TAR 文件大小无效"));
        }
        Ok(self.long_name.take().or(pax.path))
    }
}

struct Budget<'a> {
    remaining: u64,
    entries: u64,
    root: &'a Path,
    cancelled: &'a CancellationToken,
}

impl Budget<'_> {
    fn write(
        &mut self,
        name: &OsStr,
        size: u64,
        mode: u32,
        directory: bool,
        body: &mut impl Read,
    ) -> io::Result<()> {
        if self.entries == 0 || size > self.remaining {
            return Err(invalid("压缩包展开后超过大小或条目上限"));
        }
        self.entries -= 1;
        self.remaining -= size;
        checked(self.cancelled)?;
        let path = safe_path(name)?;
        let target = self.root.join(&path);
        if directory {
            return fs::create_dir_all(target);
        }
        if path.as_os_str().is_empty() {
            return Err(invalid("压缩包文件路径无效"));
        }
        fs::create_dir_all(target.parent().expect("entry has parent"))?;
        let mut output = OpenOptions::new()
            .create_new(true)
            .write(true)
            .mode((mode & 0o755) | 0o600)
            .open(target)
            .map_err(|error| invalid(format!("压缩包条目重复或无法创建：{error}")))?;
        if io::copy(
            &mut Cancellable(body, self.cancelled).take(size),
            &mut output,
        )? != size
        {
            return Err(invalid("压缩包文件大小无效"));
        }
        Ok(())
    }
}

fn safe_path(name: &OsStr) -> io::Result<PathBuf> {
    let bytes = name.as_bytes();
    if bytes.contains(&0) || bytes.contains(&b'\\') || bytes.get(1) == Some(&b':') {
        return Err(invalid("压缩包包含不安全路径"));
    }
    let mut safe = PathBuf::new();
    for component in Path::new(name).components() {
        match component {
            Component::Normal(name) => safe.push(name),
            Component::CurDir => {}
            Component::ParentDir if safe.pop() => {}
            Component::ParentDir => return Err(invalid("压缩包包含路径穿越")),
            _ => return Err(invalid("压缩包包含不安全路径")),
        }
    }
    Ok(safe)
}

struct Cancellable<'a, R>(R, &'a CancellationToken);

impl<R: Read> Read for Cancellable<'_, R> {
    fn read(&mut self, bytes: &mut [u8]) -> io::Result<usize> {
        checked(self.1)?;
        self.0.read(bytes)
    }
}

fn checked(cancelled: &CancellationToken) -> io::Result<()> {
    if cancelled.is_cancelled() {
        return Err(io::Error::other("来源准备已取消"));
    }
    Ok(())
}

fn invalid(detail: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, detail.into())
}
