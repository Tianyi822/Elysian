use nix::fcntl::OFlag;
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    fs::OpenOptions,
    io::{self, Read},
    os::unix::fs::OpenOptionsExt,
    path::Path,
};
use time::{OffsetDateTime, macros::format_description};

#[derive(Default, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", default)]
pub(super) struct Record {
    name: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub(super) container_id: String,
    #[serde(deserialize_with = "optional_credentials")]
    pub(super) credentials: BTreeMap<String, String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub(super) volume_names: Vec<String>,
    pub(super) network_scope: String,
    #[serde(skip_serializing_if = "is_zero")]
    pub(super) host_port: i64,
    #[serde(skip_serializing_if = "is_zero")]
    pub(super) port: i64,
    pub(super) resource_tier: String,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub(super) container_path: Vec<String>,
    pub(super) created_at: String,
}

fn is_zero(value: &i64) -> bool {
    *value == 0
}

fn optional_credentials<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<BTreeMap<String, String>, D::Error> {
    Ok(Option::deserialize(deserializer)?.unwrap_or_default())
}

fn read(path: &Path) -> io::Result<Vec<Record>> {
    let file = match OpenOptions::new()
        .read(true)
        .custom_flags((OFlag::O_NOFOLLOW | OFlag::O_NONBLOCK).bits())
        .open(path)
    {
        Ok(file) if file.metadata()?.is_file() => file,
        Ok(_) => return Err(io::Error::other("服务容器登记文件无效")),
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error),
    };
    const MAX: u64 = 16 << 20;
    let mut raw = Vec::new();
    file.take(MAX + 1).read_to_end(&mut raw)?;
    if raw.len() as u64 > MAX {
        return Err(io::Error::other("服务容器登记文件超限"));
    }
    Ok(serde_json::from_slice::<Option<_>>(&raw)?.unwrap_or_default())
}

pub(crate) fn read_credentials(path: &Path, id: &str) -> io::Result<Vec<String>> {
    Ok(read(path)?
        .into_iter()
        .filter(|record| record.container_id == id)
        .flat_map(|record| record.credentials.into_values())
        .filter(|secret| !secret.is_empty())
        .collect())
}

pub(super) fn find(path: &Path, name: &str) -> io::Result<Option<Record>> {
    Ok(read(path)?.into_iter().find(|record| record.name == name))
}

pub(super) fn prepare(path: &Path, name: String, names: &[String]) -> io::Result<Record> {
    let mut record = find(path, &name)?.unwrap_or_else(|| Record {
        name,
        ..Default::default()
    });
    for name in names {
        if let std::collections::btree_map::Entry::Vacant(slot) =
            record.credentials.entry(name.clone())
        {
            let mut bytes = [0; 24];
            getrandom::fill(&mut bytes).map_err(|error| io::Error::other(error.to_string()))?;
            use std::fmt::Write;
            let mut secret = String::with_capacity(48);
            for byte in bytes {
                write!(secret, "{byte:02x}").expect("write secret to a string");
            }
            slot.insert(secret);
        }
    }
    Ok(record)
}

// The caller holds the credential write lock through the atomic replacement.
pub(super) fn save(path: &Path, record: Record) -> io::Result<()> {
    let mut records = read(path)?;
    if let Some(existing) = records
        .iter_mut()
        .find(|existing| existing.name == record.name)
    {
        *existing = record;
    } else {
        records.push(record);
    }
    crate::task_records::write(path, &serde_json::to_vec_pretty(&records)?)
}

pub(super) fn now() -> String {
    OffsetDateTime::now_utc()
        .format(format_description!(
            "[year]-[month]-[day]T[hour]:[minute]:[second]Z"
        ))
        .expect("valid current time")
}
