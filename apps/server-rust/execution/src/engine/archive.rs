use super::{FailureKind, Mode, Result};
use std::{
    collections::HashSet,
    fs::{File, OpenOptions},
    io::{self, Read, Write},
    os::unix::fs::OpenOptionsExt,
    path::Path,
};
use tar::{Archive, Builder, EntryType, Header};

pub(super) const WORKSPACE_LIMIT: usize = (128 << 20) + (4096 + 2) * 1024;

pub(super) struct Bundle {
    supervisor: File,
    size: u64,
    mode: Mode,
}

impl Bundle {
    pub(super) fn open(path: &Path, mode: Mode) -> Result<Self> {
        let mut supervisor = OpenOptions::new()
            .read(true)
            .custom_flags(nix::fcntl::OFlag::O_NONBLOCK.bits())
            .open(path)
            .map_err(|_| FailureKind::Supervisor)?;
        let info = supervisor.metadata().map_err(|_| FailureKind::Supervisor)?;
        if !info.is_file() || !(4..=256 << 20).contains(&info.len()) {
            return Err(FailureKind::Supervisor.into());
        }
        let mut magic = [0; 4];
        supervisor
            .read_exact(&mut magic)
            .map_err(|_| FailureKind::Supervisor)?;
        if magic != *b"\x7fELF" {
            return Err(FailureKind::Supervisor.into());
        }
        use std::io::Seek;
        supervisor.rewind().map_err(|_| FailureKind::Supervisor)?;
        if let Mode::Script { skill, workspace } = &mode {
            for file in [skill, workspace].into_iter().flatten() {
                if !file.metadata().map_err(|_| FailureKind::Archive)?.is_file() {
                    return Err(FailureKind::Archive.into());
                }
            }
        }
        Ok(Self {
            supervisor,
            size: info.len(),
            mode,
        })
    }

    pub(super) fn write(self, out: impl Write) -> Result<()> {
        let mut out = Builder::new(out);
        for name in ["elysian", "skill", "initial-workspace"] {
            append(&mut out, name, EntryType::Directory, 0o755, 0, io::empty())
                .map_err(|_| FailureKind::Engine)?;
        }
        append(
            &mut out,
            "elysian/supervisor",
            EntryType::Regular,
            0o555,
            self.size,
            self.supervisor,
        )
        .map_err(|_| FailureKind::Supervisor)?;
        if let Mode::Script { skill, workspace } = self.mode {
            if let Some(file) = skill {
                repack(&mut out, file, "skill", 64 << 20, 4096)?;
            }
            if let Some(file) = workspace {
                repack(&mut out, file, "initial-workspace", 128 << 20, 8192)?;
            }
        }
        out.finish().map_err(|_| FailureKind::Engine)?;
        Ok(())
    }
}

fn append(
    out: &mut Builder<impl Write>,
    path: &str,
    kind: EntryType,
    mode: u32,
    size: u64,
    input: impl Read,
) -> io::Result<()> {
    let mut header = Header::new_gnu();
    header.set_entry_type(kind);
    header.set_mode(mode);
    header.set_size(size);
    header.set_uid(65532);
    header.set_gid(65532);
    // Builder::append_data accepts short reads. Verify the exact declared size.
    let mut input = input.take(size);
    out.append_data(&mut header, path, &mut input)?;
    if input.limit() != 0 {
        return Err(io::ErrorKind::UnexpectedEof.into());
    }
    Ok(())
}

fn repack(
    out: &mut Builder<impl Write>,
    input: impl Read,
    prefix: &str,
    limit: u64,
    file_limit: usize,
) -> Result<()> {
    let mut source = Archive::new(input);
    let mut seen = HashSet::new();
    let mut total = 0u64;
    for entry in source.entries().map_err(|_| FailureKind::Archive)? {
        let mut entry = entry.map_err(|_| FailureKind::Archive)?;
        let path = entry.path_bytes();
        let path = std::str::from_utf8(&path).map_err(|_| FailureKind::Archive)?;
        let directory = entry.header().entry_type().is_dir();
        let name = if directory {
            path.strip_suffix('/').unwrap_or(path)
        } else {
            path
        };
        let size = entry.size();
        if !crate::workspace::relative_path(Path::new(name))
            || !seen.insert(name.to_owned())
            || seen.len() > file_limit
            || !entry.link_name_bytes().is_none_or(|name| name.is_empty())
            || !(entry.header().entry_type().is_file() || directory && size == 0)
        {
            return Err(FailureKind::Archive.into());
        }
        let path = format!("{prefix}/{name}");
        if let Some(metadata) = entry.pax_extensions().map_err(|_| FailureKind::Archive)? {
            for field in metadata {
                let field = field.map_err(|_| FailureKind::Archive)?;
                let name = field.key_bytes();
                if name.starts_with(b"GNU.sparse") || name.starts_with(b"SCHILY.") {
                    return Err(FailureKind::Archive.into());
                }
            }
        }
        total = total
            .checked_add(size)
            .filter(|total| *total <= limit)
            .ok_or(FailureKind::Archive)?;
        let (kind, mode) = if directory {
            (EntryType::Directory, 0o755)
        } else {
            (EntryType::Regular, 0o644)
        };
        append(out, &path, kind, mode, size, entry).map_err(|_| FailureKind::Archive)?;
    }
    Ok(())
}
