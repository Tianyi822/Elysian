use nix::fcntl::OFlag;
use serde::{Deserialize, Serialize};
use std::{
    fs::{self, File, OpenOptions},
    io::{self, Read},
    os::unix::fs::{MetadataExt, OpenOptionsExt},
    path::{Path, PathBuf},
};
use time::{OffsetDateTime, format_description::well_known::Rfc3339};

pub(crate) const FILENAME: &str = "agent-workflow-recovery.json";
const MAX_BYTES: u64 = 4096;
const REASON: &str = "panel-rollback";

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(super) struct Record {
    version: u8,
    reason: String,
    created_at: String,
}

impl Record {
    pub(super) fn new() -> io::Result<Self> {
        Ok(Self {
            version: 1,
            reason: REASON.into(),
            created_at: OffsetDateTime::now_utc()
                .format(&Rfc3339)
                .map_err(io::Error::other)?,
        })
    }
}

pub(crate) struct Pending {
    file: File,
    path: PathBuf,
}

impl Pending {
    pub(crate) fn read(path: &Path) -> io::Result<Option<Self>> {
        let file = match OpenOptions::new()
            .read(true)
            .custom_flags((OFlag::O_NOFOLLOW | OFlag::O_NONBLOCK).bits())
            .open(path)
        {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error),
        };
        let invalid = || io::Error::new(io::ErrorKind::InvalidData, "工作流维护冻结标记无效");
        let meta = file.metadata()?;
        if !meta.is_file() || meta.mode() & 0o777 != 0o600 || meta.len() > MAX_BYTES {
            return Err(invalid());
        }
        let mut raw = Vec::new();
        (&file).take(MAX_BYTES + 1).read_to_end(&mut raw)?;
        if raw.len() as u64 > MAX_BYTES {
            return Err(invalid());
        }
        let record: Record = serde_json::from_slice(&raw).map_err(|_| invalid())?;
        if record.version != 1
            || record.reason != REASON
            || OffsetDateTime::parse(&record.created_at, &Rfc3339).is_err()
        {
            return Err(invalid());
        }
        Ok(Some(Self {
            file,
            path: path.into(),
        }))
    }

    pub(super) fn sync(&self) -> io::Result<()> {
        self.file.sync_all()?;
        self.parent()?.sync_all()
    }

    pub(crate) fn consume(self) -> io::Result<()> {
        let dir = self.parent()?;
        let prior = self.file.metadata()?;
        let current = fs::symlink_metadata(&self.path)?;
        if (prior.dev(), prior.ino()) != (current.dev(), current.ino()) {
            return Err(io::Error::other("工作流维护冻结标记已变化，保留新标记"));
        }
        fs::remove_file(&self.path)?;
        dir.sync_all()
    }

    fn parent(&self) -> io::Result<File> {
        File::open(
            self.path
                .parent()
                .ok_or_else(|| io::Error::other("工作流维护冻结标记缺少父目录"))?,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::{PermissionsExt, symlink};

    struct Scratch(PathBuf);

    impl Scratch {
        fn new() -> Self {
            Self(nix::unistd::mkdtemp(&std::env::temp_dir().join("ely-fence.XXXXXXXX")).unwrap())
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn accepts_go_record_and_consumes_only_the_original_file() {
        let scratch = Scratch::new();
        let path = scratch.0.join(FILENAME);
        assert!(Pending::read(&path).unwrap().is_none());
        let body = br#"{"version":1,"reason":"panel-rollback","createdAt":"2026-12-02T22:45:03.123456789+08:00"}"#;
        fs::write(&path, body).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
        assert!(Pending::read(&path).is_err());
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
        let pending = Pending::read(&path).unwrap().unwrap();
        let moved = scratch.0.join("original");
        fs::rename(&path, &moved).unwrap();
        symlink(&moved, &path).unwrap();
        assert!(Pending::read(&path).is_err());
        assert!(pending.consume().is_err());
        assert!(fs::symlink_metadata(&path).unwrap().is_symlink());
        fs::remove_file(&path).unwrap();
        fs::rename(&moved, &path).unwrap();
        Pending::read(&path).unwrap().unwrap().consume().unwrap();
        assert!(Pending::read(&path).unwrap().is_none());
    }

    #[test]
    fn rejects_duplicate_fields_trailing_data_and_oversize() {
        let scratch = Scratch::new();
        let path = scratch.0.join(FILENAME);
        File::create_new(&path).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
        for content in [
            r#"{"version":1,"version":1,"reason":"panel-rollback","createdAt":"2026-12-02T00:00:00Z"}"#,
            r#"{"version":1,"reason":"panel-rollback","createdAt":"2026-12-02T00:00:00Z"} {}"#,
            r#"{"version":1,"reason":"panel-rollback","createdAt":"yesterday"}"#,
        ] {
            fs::write(&path, content).unwrap();
            assert!(Pending::read(&path).is_err());
        }
        fs::write(&path, " ".repeat(4097)).unwrap();
        assert!(Pending::read(&path).is_err());
    }
}
