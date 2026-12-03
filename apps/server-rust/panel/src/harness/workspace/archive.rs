use super::{Entry, Error, MANIFEST, TASK_BYTES, TASK_FILES, Version, check_cancel, validate_path};
use elysian_go_compat::escape_json_for_go;
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, HashSet},
    fs::File,
    io::{self, Read, Seek, SeekFrom, Write},
};
use tar::{Archive, Builder, EntryType, Header};
use tokio_util::sync::CancellationToken;

#[derive(Clone)]
pub(super) struct Content<'a> {
    pub(super) entry: Entry,
    pub(super) file: &'a File,
    pub(super) offset: u64,
}

pub(super) type Entries<'a> = BTreeMap<String, Content<'a>>;

pub(super) fn describe(task: &str, revision: i64, base: i64, entries: &Entries<'_>) -> Version {
    let mut hash = Sha256::new();
    let mut bytes = 0;
    for content in entries.values() {
        bytes += content.entry.size;
        let record = serde_json::to_string(&content.entry).expect("serializable workspace entry");
        hash.update(escape_json_for_go(&record));
        hash.update(b"\n");
    }
    Version {
        task_id: task.into(),
        revision,
        base_revision: base,
        bytes,
        file_count: entries.len(),
        digest: format!("{:x}", hash.finalize()),
    }
}

pub(super) fn verify_entries(entries: &Entries<'_>) -> io::Result<()> {
    if entries.len() > TASK_FILES
        || entries.values().map(|part| part.entry.size).sum::<u64>() > TASK_BYTES
    {
        return Err(Error::quota("工作区文件数量或展开内容超过上限").into());
    }
    for path in entries.keys() {
        for (offset, _) in path.match_indices('/') {
            if entries.contains_key(&path[..offset]) {
                return Err(Error::new(
                    400,
                    "workspace_path_conflict",
                    "工作区同一路径不能同时作为文件和目录",
                )
                .into());
            }
        }
    }
    Ok(())
}

pub(super) fn read<'a>(
    mut file: &'a File,
    task: &str,
    revision: i64,
    cancel: &CancellationToken,
) -> io::Result<(Version, Entries<'a>)> {
    verify_headers(file, false, cancel)?;
    file.rewind()?;
    let mut archive = Archive::new(file);
    let mut items = archive.entries().map_err(invalid)?;
    let mut manifest = items
        .next()
        .transpose()
        .map_err(invalid)?
        .filter(|entry| {
            entry.path_bytes().as_ref() == MANIFEST.as_bytes()
                && entry.header().entry_type().is_file()
                && entry.size() <= 4096
        })
        .ok_or_else(corrupt)?;
    let mut metadata = Vec::with_capacity(manifest.size() as usize);
    manifest.read_to_end(&mut metadata).map_err(invalid)?;
    let version: Version = serde_json::from_slice(&metadata).map_err(|_| corrupt())?;
    if !version.valid() || version.task_id != task || version.revision != revision {
        return Err(corrupt());
    }
    let entries = read_entries(file, items, false, cancel)?;
    if describe(task, revision, version.base_revision, &entries) != version {
        return Err(corrupt());
    }
    Ok((version, entries))
}

pub(super) fn import<'a>(
    mut file: &'a File,
    cancel: &CancellationToken,
) -> io::Result<Entries<'a>> {
    verify_headers(file, true, cancel)?;
    file.rewind()?;
    let mut archive = Archive::new(file);
    read_entries(file, archive.entries().map_err(invalid)?, true, cancel)
}

fn read_entries<'a>(
    file: &'a File,
    items: tar::Entries<'_, &'a File>,
    external: bool,
    cancel: &CancellationToken,
) -> io::Result<Entries<'a>> {
    let mut entries = Entries::new();
    let mut directories = HashSet::new();
    let mut bytes = 0;
    for item in items {
        check_cancel(cancel)?;
        let mut item = item.map_err(invalid)?;
        let raw = item.path_bytes();
        let name = std::str::from_utf8(&raw)
            .map_err(|_| Error::new(400, "workspace_invalid_path", "工作区文件路径无效"))?;
        let directory = external && item.header().entry_type().is_dir();
        let path = if directory {
            name.strip_suffix('/').unwrap_or(name)
        } else {
            name
        }
        .to_owned();
        validate_path(&path)?;
        if !(item.header().entry_type().is_file() || directory && item.size() == 0)
            || item.link_name_bytes().is_some_and(|name| !name.is_empty())
        {
            return Err(unsafe_archive());
        }
        if entries.contains_key(&path) || directories.contains(&path) {
            return Err(
                Error::new(400, "workspace_duplicate_path", "工作区归档包含重复路径").into(),
            );
        }
        if directory {
            directories.insert(path);
            continue;
        }
        let size = item.size();
        if entries.len() >= TASK_FILES || size > TASK_BYTES - bytes {
            return Err(Error::quota("工作区文件数量或展开内容超过上限").into());
        }
        let offset = item.raw_file_position();
        let (count, digest) = copy(&mut item, &mut io::sink(), size, cancel)?;
        if count != size {
            return Err(invalid(io::ErrorKind::UnexpectedEof.into()));
        }
        bytes += size;
        entries.insert(
            path.clone(),
            Content {
                entry: Entry { path, size, digest },
                file,
                offset,
            },
        );
    }
    verify_entries(&entries)?;
    for directory in directories {
        if directory
            .match_indices('/')
            .any(|(offset, _)| entries.contains_key(&directory[..offset]))
        {
            return Err(Error::new(
                400,
                "workspace_path_conflict",
                "工作区同一路径不能同时作为文件和目录",
            )
            .into());
        }
    }
    Ok(entries)
}

// Check raw entries first so tar's transparent GNU and PAX readers only
// allocate bounded extension data. Check the tail for additional tar streams.
fn verify_headers(mut file: &File, external: bool, cancel: &CancellationToken) -> io::Result<()> {
    let len = file.metadata()?.len();
    file.rewind()?;
    let mut archive = Archive::new(file);
    let mut end = 0;
    for (index, item) in archive
        .entries_with_seek()
        .map_err(invalid)?
        .raw(true)
        .enumerate()
    {
        check_cancel(cancel)?;
        if index
            >= if external {
                66 * TASK_FILES
            } else {
                2 * TASK_FILES + 1
            }
        {
            return Err(Error::quota("工作区归档条目数量超过上限").into());
        }
        let mut item = item.map_err(invalid)?;
        match item.header().entry_type() {
            EntryType::Regular => {}
            EntryType::Directory if external && item.size() == 0 => {}
            EntryType::GNULongName if item.size() <= 1025 => {}
            EntryType::XHeader if item.size() <= 16384 => {
                if let Some(extensions) = item.pax_extensions().map_err(invalid)? {
                    for extension in extensions {
                        let extension = extension.map_err(invalid)?;
                        let key = extension.key_bytes();
                        if key.starts_with(b"GNU.sparse")
                            || key.starts_with(b"SCHILY.")
                            || key == b"size"
                        {
                            return Err(unsafe_archive());
                        }
                    }
                }
            }
            _ => return Err(unsafe_archive()),
        }
        end = item
            .size()
            .checked_next_multiple_of(512)
            .and_then(|size| item.raw_file_position().checked_add(size))
            .filter(|end| *end <= len)
            .ok_or_else(|| invalid(io::ErrorKind::UnexpectedEof.into()))?;
    }
    let _ = archive.into_inner();
    if len.saturating_sub(end) < 1024 || !len.is_multiple_of(512) {
        return Err(invalid(io::ErrorKind::UnexpectedEof.into()));
    }
    file.seek(SeekFrom::Start(end))?;
    let mut buffer = [0; 32768];
    loop {
        check_cancel(cancel)?;
        let count = file.read(&mut buffer)?;
        if count == 0 {
            return Ok(());
        }
        if buffer[..count].iter().any(|&byte| byte != 0) {
            return Err(Error::new(
                400,
                "workspace_invalid_archive",
                "工作区归档结束后含额外内容",
            )
            .into());
        }
    }
}

pub(super) fn write(
    writer: impl Write,
    entries: &Entries<'_>,
    version: Option<&Version>,
    cancel: &CancellationToken,
) -> io::Result<()> {
    let mut archive = Builder::new(writer);
    if let Some(version) = version {
        let metadata = serde_json::to_vec(version)?;
        let mut manifest = header(metadata.len() as u64);
        archive.append_data(&mut manifest, MANIFEST, &metadata[..])?;
    }
    for content in entries.values() {
        check_cancel(cancel)?;
        let entry = &content.entry;
        let mut reader = Reader::new(content, cancel)?;
        archive.append_data(&mut header(entry.size), &entry.path, &mut reader)?;
        reader.verify(entry)?;
    }
    archive.finish()?;
    Ok(())
}

fn header(size: u64) -> Header {
    let mut header = Header::new_gnu();
    header.set_mode(0o600);
    header.set_size(size);
    header.set_mtime(0);
    header.set_entry_type(EntryType::Regular);
    header
}

pub(super) fn file_bytes(content: &Content<'_>, cancel: &CancellationToken) -> io::Result<Vec<u8>> {
    let mut reader = Reader::new(content, cancel)?;
    let mut data = Vec::with_capacity(content.entry.size as usize);
    reader.read_to_end(&mut data)?;
    reader.verify(&content.entry)?;
    Ok(data)
}

struct Reader<'a> {
    input: io::Take<&'a File>,
    cancel: &'a CancellationToken,
    hash: Sha256,
}

impl<'a> Reader<'a> {
    fn new(content: &'a Content<'_>, cancel: &'a CancellationToken) -> io::Result<Self> {
        let mut file = content.file;
        file.seek(SeekFrom::Start(content.offset))?;
        Ok(Self {
            input: file.take(content.entry.size),
            cancel,
            hash: Sha256::new(),
        })
    }

    fn verify(self, entry: &Entry) -> io::Result<()> {
        if self.input.limit() != 0 || format!("{:x}", self.hash.finalize()) != entry.digest {
            return Err(
                Error::new(409, "workspace_changed", "工作区文件在复制过程中发生变化").into(),
            );
        }
        Ok(())
    }
}

impl Read for Reader<'_> {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        check_cancel(self.cancel)?;
        let count = self.input.read(buffer)?;
        self.hash.update(&buffer[..count]);
        Ok(count)
    }
}

pub(super) fn copy(
    mut from: impl Read,
    mut to: impl Write,
    limit: u64,
    cancel: &CancellationToken,
) -> io::Result<(u64, String)> {
    let mut hash = Sha256::new();
    let mut total = 0;
    let mut buffer = [0; 32768];
    loop {
        check_cancel(cancel)?;
        let count = from.read(&mut buffer)?;
        if count == 0 {
            return Ok((total, format!("{:x}", hash.finalize())));
        }
        if count as u64 > limit - total {
            return Err(Error::quota("工作区文件内容超过上限").into());
        }
        total += count as u64;
        hash.update(&buffer[..count]);
        to.write_all(&buffer[..count])?;
    }
}

fn invalid(_: io::Error) -> io::Error {
    Error::new(
        400,
        "workspace_invalid_archive",
        "工作区 TAR 归档无效或内容不完整",
    )
    .into()
}

fn unsafe_archive() -> io::Error {
    Error::new(
        400,
        "workspace_unsafe_archive",
        "工作区归档不允许链接、稀疏文件或特殊文件",
    )
    .into()
}

pub(super) fn corrupt() -> io::Error {
    Error::new(
        409,
        "workspace_corrupt_archive",
        "工作区内容与版本摘要不一致",
    )
    .into()
}
