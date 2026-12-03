use super::{Error, Result, Service, timestamp};
use crate::{atomic_file::atomic_write, random_id::uuid_v4};
use nix::libc;
use serde::Serialize;
use std::{
    fs::{self, File, Metadata, OpenOptions},
    io::{self, ErrorKind, Read},
    os::unix::fs::{DirBuilderExt, OpenOptionsExt},
    path::{Path, PathBuf},
};

pub(crate) const MAX_FILE_BYTES: u64 = 32 << 20;
pub(crate) const MAX_TEXT_BYTES: u64 = 1 << 20;
const MAX_WORKSPACE_BYTES: u64 = 128 << 20;

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct FileEntry {
    path: String,
    pub(super) size: u64,
    pub(super) modified_at: String,
    text: bool,
}

impl FileEntry {
    fn new(path: impl Into<String>, info: &Metadata, text: bool) -> io::Result<Self> {
        Ok(Self {
            path: path.into(),
            size: info.len(),
            modified_at: timestamp(info.modified()?)?,
            text,
        })
    }
}

#[derive(Serialize)]
pub(crate) struct Content {
    path: String,
    pub(crate) content: String,
    pub(super) file: FileEntry,
}

impl Service {
    pub(crate) fn content(&self, slug: &str, path: &str) -> Result<Content> {
        let (directory, path) = self.resolve_path(slug, path)?;
        read_content(&directory, path)
    }

    pub(crate) fn write_content(&self, slug: &str, path: &str, bytes: &[u8]) -> Result<FileEntry> {
        let (directory, path) = self.resolve_path(slug, path)?;
        if bytes.len() as u64 > MAX_TEXT_BYTES {
            return Err(Error::TooLarge(MAX_TEXT_BYTES));
        }
        if !is_text(bytes) {
            return Err(Error::Invalid(
                "编辑内容必须是 UTF-8 文本且不含空字符".into(),
            ));
        }
        let target = resolve_target(&directory, path)?;
        atomic_write(&target, bytes)?;
        Ok(FileEntry::new(path, &fs::symlink_metadata(target)?, true)?)
    }

    pub(crate) fn delete_file(&self, slug: &str, path: &str) -> Result<()> {
        let (directory, path) = self.resolve_path(slug, path)?;
        let target = resolve_target(&directory, path)?;
        let metadata = fs::symlink_metadata(&target).map_err(|cause| target_error(cause, path))?;
        let result = if metadata.is_dir() {
            fs::remove_dir(target)
        } else {
            fs::remove_file(target)
        };
        result.map_err(|cause| target_error(cause, path))
    }

    // The caller holds the workspace lock from preparation through commit.
    pub(crate) fn prepare_upload(&self, slug: &str, path: &str) -> Result<(Upload, File)> {
        let (directory, path) = self.resolve_path(slug, path)?;
        let target = resolve_target(&directory, path)?;
        let mut used: u64 = 0;
        visit_regular(&directory, |_, info| {
            used = used.saturating_add(info.len());
            Ok(())
        })?;
        match fs::symlink_metadata(&target) {
            Ok(info) if info.is_file() => {
                if info.len() > MAX_FILE_BYTES {
                    return Err(Error::TooLarge(MAX_FILE_BYTES));
                }
                used = used.saturating_sub(info.len());
            }
            Ok(_) => {}
            Err(cause) if cause.kind() == ErrorKind::NotFound => {}
            Err(cause) => return Err(cause.into()),
        }
        let parent = target.parent().expect("workspace file has parent");
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(parent)?;
        let temporary = parent.join(format!(".panel-{}.upload", uuid_v4()?));
        let file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&temporary)?;
        Ok((
            Upload {
                used,
                target,
                temporary,
                path: path.into(),
            },
            file,
        ))
    }
}

pub(crate) struct Upload {
    used: u64,
    target: PathBuf,
    temporary: PathBuf,
    path: String,
}

impl Upload {
    pub(crate) fn commit(self) -> Result<FileEntry> {
        let file = open_read(&self.temporary)?;
        let info = file.metadata()?;
        if self.used.saturating_add(info.len()) > MAX_WORKSPACE_BYTES {
            return Err(Error::TooLarge(MAX_WORKSPACE_BYTES));
        }
        let text = looks_textual(file);
        let entry = FileEntry::new(&self.path, &info, text)?;
        fs::rename(&self.temporary, &self.target)?;
        Ok(entry)
    }
}

impl Drop for Upload {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.temporary);
    }
}

pub(super) fn list(directory: &Path) -> Result<Vec<FileEntry>> {
    let mut entries = Vec::new();
    visit_regular(directory, |path, info| {
        let relative = path.strip_prefix(directory).expect("descendant");
        let text = info.len() <= MAX_TEXT_BYTES && open_read(path).is_ok_and(looks_textual);
        entries.push(FileEntry::new(relative.to_string_lossy(), info, text)?);
        Ok(())
    })?;
    entries.sort_by(|left, right| left.path.cmp(&right.path));
    Ok(entries)
}

pub(super) fn visit_regular(
    root: &Path,
    mut visit: impl FnMut(&Path, &Metadata) -> io::Result<()>,
) -> io::Result<()> {
    let mut pending = vec![root.to_owned()];
    while let Some(path) = pending.pop() {
        let info = fs::symlink_metadata(&path)?;
        if info.is_dir() {
            for child in fs::read_dir(path)? {
                pending.push(child?.path());
            }
        } else if info.is_file() {
            visit(&path, &info)?;
        }
    }
    Ok(())
}

pub(super) fn read_content(directory: &Path, path: &str) -> Result<Content> {
    let target = resolve_target(directory, path)?;
    let root = fs::canonicalize(directory)?;
    let resolved = fs::canonicalize(target).map_err(|cause| target_error(cause, path))?;
    assert_within(&root, &resolved)?;
    let mut file = open_read(&resolved).map_err(|cause| target_error(cause, path))?;
    let info = file.metadata()?;
    if !info.is_file() {
        return Err(Error::Invalid("只能读取普通文件".into()));
    }
    if info.len() > MAX_TEXT_BYTES {
        return Err(Error::TooLarge(MAX_TEXT_BYTES));
    }
    let mut bytes = Vec::new();
    file.by_ref()
        .take(MAX_TEXT_BYTES + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX_TEXT_BYTES {
        return Err(Error::TooLarge(MAX_TEXT_BYTES));
    }
    let message = || Error::Invalid("该文件不是 UTF-8 文本，面板内不提供编辑".into());
    if bytes.contains(&0) {
        return Err(message());
    }
    let content = String::from_utf8(bytes).map_err(|_| message())?;
    Ok(Content {
        path: path.into(),
        content,
        file: FileEntry::new(path, &info, true)?,
    })
}

fn resolve_target(directory: &Path, path: &str) -> Result<PathBuf> {
    let root = fs::canonicalize(directory)?;
    let (parent, name) = path.rsplit_once('/').unwrap_or(("", path));
    let mut target = root.clone();
    for segment in parent.split('/').filter(|segment| !segment.is_empty()) {
        target.push(segment);
        match fs::canonicalize(&target) {
            Ok(resolved) => {
                assert_within(&root, &resolved)?;
                target = resolved;
            }
            Err(cause) if cause.kind() == ErrorKind::NotFound => {
                // A dangling link must never be treated as a missing directory.
                match fs::symlink_metadata(&target) {
                    Err(cause) if cause.kind() == ErrorKind::NotFound => {}
                    Ok(_) => return Err(io::Error::other("工作区符号链接的目标不存在").into()),
                    Err(cause) => return Err(cause.into()),
                }
            }
            Err(cause) => return Err(cause.into()),
        }
    }
    Ok(target.join(name))
}

fn assert_within(root: &Path, path: &Path) -> Result<()> {
    if path.starts_with(root) {
        return Ok(());
    }
    Err(io::Error::other("文件路径经符号链接解析后超出工作区范围").into())
}

fn target_error(cause: io::Error, path: &str) -> Error {
    if cause.kind() == ErrorKind::NotFound {
        Error::missing_file(path)
    } else {
        cause.into()
    }
}

fn open_read(path: &Path) -> io::Result<File> {
    OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
}

fn is_text(bytes: &[u8]) -> bool {
    !bytes.contains(&0) && std::str::from_utf8(bytes).is_ok()
}

fn looks_textual(file: File) -> bool {
    let mut sample = Vec::new();
    file.take(8192).read_to_end(&mut sample).is_ok() && is_text(&sample)
}
