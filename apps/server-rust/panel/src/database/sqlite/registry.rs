use super::{Error, PROBE_TIMEOUT, Sqlite, sibling};
use serde::{Deserialize, Serialize};
use std::{io, os::unix::fs::MetadataExt, time::SystemTime};
use time::{OffsetDateTime, macros::format_description};
use tokio::{fs, io::AsyncReadExt};

const REGISTRY_LIMIT: u64 = 1024 * 1024;
const ROW_LIMIT: usize = 32;

#[derive(Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct Record {
    pub(super) id: String,
    name: String,
    #[serde(default)]
    origin: String,
    pub(super) state: State,
    #[serde(default)]
    created_at: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub(super) error: String,
}

#[derive(Clone, Copy, Deserialize, Serialize, PartialEq)]
#[serde(rename_all = "lowercase")]
pub(super) enum State {
    Pending,
    Active,
    Deleting,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Instance {
    id: String,
    engine: &'static str,
    name: String,
    version: String,
    pub(super) status: &'static str,
    file_path: String,
    #[serde(rename = "fileSizeMb", skip_serializing_if = "Option::is_none")]
    file_size_mb: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    table_count: Option<i64>,
    #[serde(skip_serializing_if = "String::is_empty")]
    last_written_at: String,
    updated_at: String,
    source: &'static str,
    #[serde(skip_serializing_if = "String::is_empty")]
    metrics_error: String,
    needs_attention: bool,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Probe {
    table_count: i64,
    version: String,
}

pub(super) fn valid_name(name: &str) -> Result<&str, Error> {
    if name.len() <= 64
        && name
            .as_bytes()
            .first()
            .is_some_and(u8::is_ascii_alphanumeric)
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"_.-".contains(&byte))
    {
        Ok(name)
    } else {
        Err(Error::new(400, "SQLite 数据库名无效"))
    }
}

fn valid_id(id: &str) -> bool {
    id.len() == 36
        && id.bytes().enumerate().all(|(index, byte)| match index {
            8 | 13 | 18 | 23 => byte == b'-',
            _ => byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte),
        })
}

fn timestamp(instant: SystemTime) -> String {
    OffsetDateTime::from(instant)
        .format(format_description!(
            "[year]-[month]-[day]T[hour]:[minute]:[second].[subsecond digits:3]Z"
        ))
        .unwrap_or_default()
}

impl Sqlite {
    pub(super) async fn records(&self) -> Result<Vec<Record>, Error> {
        let file = match fs::OpenOptions::new()
            .read(true)
            .custom_flags(nix::libc::O_NOFOLLOW | nix::libc::O_NONBLOCK)
            .open(&self.registry)
            .await
        {
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(vec![]),
            result => result?,
        };
        let info = file.metadata().await?;
        if !info.is_file()
            || info.mode() & 0o077 != 0
            || info.len() > REGISTRY_LIMIT
            || info.uid() != nix::unistd::getuid().as_raw()
        {
            return Err(Error::new(500, "SQLite 登记文件权限无效"));
        }
        let invalid = || Error::new(500, "SQLite 登记内容无效");
        let mut bytes = Vec::new();
        file.take(REGISTRY_LIMIT + 1)
            .read_to_end(&mut bytes)
            .await?;
        if bytes.len() as u64 > REGISTRY_LIMIT {
            return Err(invalid());
        }
        let records: Vec<Record> =
            Vec::deserialize(&mut serde_json::Deserializer::from_slice(&bytes))
                .map_err(|_| invalid())?;
        if records
            .iter()
            .any(|row| !valid_id(&row.id) || valid_name(&row.name).is_err())
        {
            return Err(invalid());
        }
        Ok(records)
    }

    async fn save(&self, records: Vec<Record>) -> Result<(), Error> {
        let path = self.registry.clone();
        let bytes = serde_json::to_vec(&records).map_err(|_| Error::unavailable())?;
        tokio::task::spawn_blocking(move || crate::atomic_file::atomic_write(&path, &bytes))
            .await
            .map_err(|_| Error::unavailable())??;
        Ok(())
    }

    pub(super) async fn reserve(&self, name: &str, origin: &str) -> Result<Record, Error> {
        let mut records = self.records().await?;
        if records.len() >= ROW_LIMIT {
            return Err(Error::new(413, "SQLite 数据库数量已达 32 个上限"));
        }
        if records
            .iter()
            .any(|row| row.name.eq_ignore_ascii_case(name))
        {
            return Err(Error::new(409, "同名 SQLite 数据库已存在"));
        }
        let row = Record {
            id: crate::random_id::uuid_v4()?,
            name: name.into(),
            origin: origin.into(),
            state: State::Pending,
            created_at: timestamp(SystemTime::now()),
            error: String::new(),
        };
        records.push(row.clone());
        self.save(records).await?;
        Ok(row)
    }

    pub(super) async fn record(&self, id: &str) -> Result<Record, Error> {
        self.records()
            .await?
            .into_iter()
            .find(|row| row.id == id)
            .ok_or_else(|| Error::new(404, "SQLite 数据库不存在"))
    }

    pub(super) async fn change(&self, row: &Record) -> Result<(), Error> {
        let mut records = self.records().await?;
        let current = records
            .iter_mut()
            .find(|current| current.id == row.id)
            .ok_or_else(|| Error::new(404, "SQLite 数据库不存在"))?;
        *current = row.clone();
        self.save(records).await
    }

    pub(super) async fn drop_registration(&self, id: &str) -> Result<(), Error> {
        let mut records = self.records().await?;
        records.retain(|row| row.id != id);
        self.save(records).await
    }

    pub(super) async fn record_failure<T>(&self, row: &mut Record, result: &Result<T, Error>) {
        if let Err(error) = result {
            row.error.clone_from(&error.message);
            let _ = self.change(row).await;
        }
    }

    pub(super) async fn total_bytes(&self) -> Result<u64, Error> {
        let mut total = 0u64;
        for row in self.records().await? {
            let path = self.path(&row).await?;
            for file in [&path, &sibling(&path, ".upload")] {
                if let Ok(info) = fs::symlink_metadata(file).await {
                    total = total.saturating_add(info.len());
                }
            }
        }
        Ok(total)
    }

    async fn probe(&self, path: &std::path::Path) -> Result<(std::fs::Metadata, Probe), Error> {
        let info = self.checked_file(path).await?;
        let sample = self
            .worker(path, false, "probe", None, PROBE_TIMEOUT)
            .await?;
        let sample: Probe = serde_json::from_value(sample).map_err(|_| Error::unavailable())?;
        if sample.version.is_empty() {
            return Err(Error::unavailable());
        }
        Ok((info, sample))
    }

    pub(super) async fn project(&self, row: Record) -> Result<Instance, Error> {
        let path = self.path(&row).await?;
        let mut instance = Instance {
            id: format!("sqlite-{}", row.id),
            engine: "SQLite",
            name: row.name,
            version: "SQLite".into(),
            status: "running",
            file_path: path.to_string_lossy().into_owned(),
            file_size_mb: None,
            table_count: None,
            last_written_at: String::new(),
            updated_at: row.created_at,
            source: "managed",
            metrics_error: row.error.clone(),
            needs_attention: false,
        };
        match self.probe(&path).await {
            Ok((info, sample)) => {
                instance.version = sample.version;
                instance.table_count = Some(sample.table_count);
                instance.file_size_mb = Some(info.len() as f64 / (1024.0 * 1024.0));
                if let Ok(modified) = info.modified() {
                    instance.last_written_at = timestamp(modified);
                    instance.updated_at.clone_from(&instance.last_written_at);
                }
            }
            Err(error) => {
                instance.status = "stopped";
                instance.metrics_error = error.message;
            }
        }
        if row.state != State::Active {
            instance.status = "warning";
            instance.metrics_error = if row.error.is_empty() {
                "SQLite 文件操作尚未完成，请重新核对或清理登记".into()
            } else {
                row.error
            };
        }
        instance.needs_attention = instance.status != "running";
        Ok(instance)
    }
}

impl Record {
    pub(super) fn download_name(&self) -> String {
        format!("{}.db", self.name)
    }
}
