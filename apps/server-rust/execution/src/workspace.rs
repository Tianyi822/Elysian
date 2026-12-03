use crate::{Result, protocol_error};
use nix::{
    fcntl::{OFlag, open, openat},
    sys::stat::Mode,
};
use std::{
    fs::{self, File, OpenOptions},
    io::{Read, Write},
    os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt},
    path::{Component, Path},
};
use tokio_util::sync::CancellationToken;

const MAX_BYTES: u64 = 128 << 20;
const MAX_FILES: usize = 4096;

pub(super) fn relative_path(path: &Path) -> bool {
    path.to_str().is_some_and(|text| {
        !text.is_empty()
            && text.len() <= 1024
            && !text.starts_with('/')
            && !text.contains(['\\', '\0'])
            && text.split('/').all(|part| !matches!(part, "" | "." | ".."))
    })
}

fn nofollow_file(path: &Path) -> Result<File> {
    if !path.is_absolute() {
        return Err(protocol_error());
    }
    let components: Vec<_> = path
        .components()
        .filter(|part| *part != Component::RootDir)
        .collect();
    let mut fd = open(
        "/",
        OFlag::O_RDONLY | OFlag::O_DIRECTORY | OFlag::O_CLOEXEC,
        Mode::empty(),
    )?;
    for (index, part) in components.iter().enumerate() {
        let mut flags = OFlag::O_RDONLY | OFlag::O_CLOEXEC | OFlag::O_NOFOLLOW | OFlag::O_NONBLOCK;
        if index + 1 < components.len() {
            flags |= OFlag::O_DIRECTORY;
        }
        fd = openat(&fd, Path::new(part.as_os_str()), flags, Mode::empty())?;
    }
    let file = File::from(fd);
    let metadata = file.metadata()?;
    if !metadata.is_file() || metadata.nlink() != 1 {
        return Err(protocol_error());
    }
    Ok(file)
}

fn walk(
    root: &Path,
    stop: &CancellationToken,
    mut visit: impl FnMut(&Path, &Path, bool) -> Result<()>,
) -> Result<()> {
    let mut pending = vec![root.to_path_buf()];
    while let Some(path) = pending.pop() {
        if stop.is_cancelled() {
            return Err(protocol_error());
        }
        let directory = fs::symlink_metadata(&path)?.is_dir();
        if path != root {
            let relative = path.strip_prefix(root)?;
            if !relative_path(relative) {
                return Err(protocol_error());
            }
            visit(&path, relative, directory)?;
        }
        if directory {
            let mut entries = fs::read_dir(&path)?
                .map(|entry| entry.map(|entry| entry.path()))
                .collect::<std::io::Result<Vec<_>>>()?;
            entries.sort();
            pending.extend(entries.into_iter().rev());
        }
    }
    Ok(())
}

fn copy_file(
    input: &mut File,
    output: &mut impl Write,
    mut size: u64,
    stop: &CancellationToken,
) -> Result<()> {
    let mut buffer = [0u8; 32 << 10];
    while size > 0 {
        if stop.is_cancelled() {
            return Err(protocol_error());
        }
        let limit = size.min(buffer.len() as u64) as usize;
        let count = input.read(&mut buffer[..limit])?;
        if count == 0 {
            return Err(protocol_error());
        }
        output.write_all(&buffer[..count])?;
        size -= count as u64;
    }
    Ok(())
}

fn directory(path: &Path) -> Result<()> {
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(path)?;
    Ok(())
}

pub fn copy_initial(source: &Path, destination: &Path, stop: &CancellationToken) -> Result<()> {
    let mut files = 0;
    let mut bytes = 0;
    walk(source, stop, |path, relative, is_dir| {
        let target = destination.join(relative);
        if is_dir {
            return directory(&target);
        }
        files += 1;
        let mut input = nofollow_file(path)?;
        let size = input.metadata()?.len();
        bytes += size;
        if files > MAX_FILES || bytes > MAX_BYTES {
            return Err(protocol_error());
        }
        directory(target.parent().unwrap())?;
        let mut output = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(target)?;
        copy_file(&mut input, &mut output, size, stop)
    })
}

pub fn archive(root: &Path, output: impl Write, stop: &CancellationToken) -> Result<()> {
    let mut archive = tar::Builder::new(output);
    let mut files = 0;
    let mut bytes = 0;
    walk(root, stop, |path, relative, is_dir| {
        if is_dir {
            return Ok(());
        }
        files += 1;
        let input = nofollow_file(path)?;
        let size = input.metadata()?.len();
        bytes += size;
        if files > MAX_FILES || bytes > MAX_BYTES {
            return Err(protocol_error());
        }
        let mut header = tar::Header::new_ustar();
        header.set_entry_type(tar::EntryType::Regular);
        header.set_mode(0o600);
        header.set_size(size);
        header.set_uid(0);
        header.set_gid(0);
        header.set_mtime(0);
        archive.append_data(
            &mut header,
            relative,
            CheckedReader {
                input: input.take(size),
                stop,
            },
        )?;
        Ok(())
    })?;
    archive.finish()?;
    Ok(())
}

struct CheckedReader<'a> {
    input: std::io::Take<File>,
    stop: &'a CancellationToken,
}
impl Read for CheckedReader<'_> {
    fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
        if self.stop.is_cancelled() {
            return Err(std::io::Error::other("workspace copy cancelled"));
        }
        let count = self.input.read(buffer)?;
        if count == 0 && !buffer.is_empty() && self.input.limit() > 0 {
            return Err(std::io::ErrorKind::UnexpectedEof.into());
        }
        Ok(count)
    }
}
