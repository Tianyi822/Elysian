use super::Error;
use serde::{Deserialize, Serialize};
use std::{
    io,
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
};
use tokio::{fs, io::AsyncReadExt};

const LIMIT: u64 = 1 << 20;

pub(super) struct Registry(PathBuf);

#[derive(Clone, Default, Deserialize, Serialize)]
#[serde(default)]
pub(crate) struct Secret {
    pub(super) username: String,
    pub(super) password: String,
}

#[derive(Default, Deserialize, Serialize)]
#[serde(default, rename_all = "camelCase")]
pub(super) struct Record {
    pub(super) id: String,
    pub(super) engine: String,
    pub(super) name: String,
    pub(super) version_tag: String,
    pub(super) container_id: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub(super) volume_name: String,
    pub(super) source: String,
    pub(super) access_scope: String,
    pub(super) admin: Secret,
    pub(super) user: Secret,
    pub(super) created_at: String,
    pub(super) state: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub(super) container_name: String,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub(super) logical: Vec<Logical>,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub(super) resource_tier: String,
}

#[derive(Default, Deserialize, Serialize)]
#[serde(default, rename_all = "camelCase")]
pub(super) struct Logical {
    pub(super) id: String,
    pub(super) kind: String,
    pub(super) name: String,
    pub(super) users: Vec<LogicalUser>,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub(super) key_prefix: String,
    pub(super) state: String,
    pub(super) request_id: String,
    pub(super) created_by: String,
    pub(super) created_at: String,
}

#[derive(Default, Deserialize, Serialize)]
#[serde(default)]
pub(super) struct LogicalUser {
    pub(super) username: String,
    pub(super) password: String,
    pub(super) host: String,
}

impl Registry {
    pub(super) fn new(root: &Path) -> Self {
        Self(root.join("config/databases.json"))
    }

    pub(super) async fn read(&self) -> Result<Vec<Record>, Error> {
        let invalid = || Error::new(500, "数据库登记文件无效");
        let file = match fs::OpenOptions::new()
            .read(true)
            .custom_flags(nix::libc::O_NOFOLLOW | nix::libc::O_NONBLOCK)
            .open(&self.0)
            .await
        {
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
            other => other.map_err(|_| invalid())?,
        };
        let info = file.metadata().await.map_err(|_| invalid())?;
        if !info.is_file()
            || info.mode() & 0o077 != 0
            || info.len() > LIMIT
            || info.uid() != nix::unistd::getuid().as_raw()
        {
            return Err(Error::new(500, "数据库登记文件权限或内容无效"));
        }
        let mut bytes = Vec::new();
        file.take(LIMIT + 1)
            .read_to_end(&mut bytes)
            .await
            .map_err(|_| invalid())?;
        if bytes.len() as u64 > LIMIT {
            return Err(invalid());
        }
        let mut rows =
            Vec::<Record>::deserialize(&mut serde_json::Deserializer::from_slice(&bytes))
                .map_err(|_| invalid())?;
        rows.sort_by(|a, b| a.id.cmp(&b.id));
        Ok(rows)
    }

    pub(super) async fn write(&self, rows: &[Record]) -> Result<(), Error> {
        self.save(rows, false).await
    }

    pub(super) async fn write_confirmed(&self, rows: &[Record]) -> Result<(), Error> {
        self.save(rows, true).await
    }

    async fn save(&self, rows: &[Record], require_directory_sync: bool) -> Result<(), Error> {
        let failed = || Error::new(500, "保存数据库登记失败");
        let bytes = serde_json::to_vec(rows).map_err(|_| failed())?;
        if bytes.len() as u64 > LIMIT {
            return Err(Error::new(413, "数据库登记超过 1 MiB"));
        }
        let path = self.0.clone();
        tokio::task::spawn_blocking(move || {
            if require_directory_sync {
                crate::task_records::write(&path, &bytes)
            } else {
                crate::atomic_file::atomic_write(&path, &bytes)
            }
        })
        .await
        .map_err(|_| failed())?
        .map_err(|_| failed())
    }

    pub(super) fn check_insert(&self, rows: &[Record], record: &Record) -> Result<(), Error> {
        let failed = || Error::new(500, "保存数据库登记失败");
        let current = serde_json::to_vec(rows).map_err(|_| failed())?.len();
        let addition = serde_json::to_vec(record).map_err(|_| failed())?.len();
        // The new row obtains its 64-byte container ID from Docker after this check.
        if (current + addition + 65) as u64 > LIMIT {
            return Err(Error::new(413, "数据库登记超过 1 MiB"));
        }
        Ok(())
    }
}

pub(super) fn group<'a>(rows: &'a [Record], id: &str) -> Result<Vec<&'a Record>, Error> {
    let rows: Vec<_> = rows.iter().filter(|row| row.container_id == id).collect();
    if rows.is_empty() {
        Err(Error::new(404, "数据库不存在"))
    } else {
        Ok(rows)
    }
}

pub(super) fn managed<'a>(rows: &[&'a Record]) -> Option<&'a Record> {
    rows.iter()
        .copied()
        .find(|row| row.source == "managed" && !row.volume_name.is_empty())
}
