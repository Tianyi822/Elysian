use nix::{fcntl::OFlag, unistd::getuid};
use serde::{Deserialize, Serialize};
use std::{
    fs::OpenOptions,
    io::{self, Read},
    os::unix::fs::{MetadataExt, OpenOptionsExt},
    path::Path,
};

const MAX_BYTES: u64 = 1024 * 1024;
const UNTRUSTED: &str = "网站登记文件权限或内容无效";
const INVALID: &str = "网站登记文件无效";

#[derive(Clone, Default, Deserialize, Serialize)]
#[serde(default, rename_all = "camelCase")]
pub(super) struct Record {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub current_release: Option<Release>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub previous_release: Option<Release>,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub build_runtime_version: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub deployment_target: String,
    pub id: String,
    pub kind: String,
    pub name: String,
    pub port: i64,
    pub runtime_version: Option<String>,
    pub root_dir: String,
    pub domain: Option<String>,
    pub access_mode: String,
    pub certificate: Option<Certificate>,
    pub container_name: Option<String>,
    pub container_id: Option<String>,
    pub image_ref: Option<String>,
    pub deploy_command: Option<String>,
    pub enabled: bool,
    pub category: String,
    pub expiry_at: Option<String>,
    pub note: Option<String>,
    pub git_url: Option<String>,
    pub created_at: String,
}

#[derive(Clone, Default, Deserialize, Serialize)]
#[serde(default, rename_all = "camelCase")]
pub(super) struct Release {
    pub id: String,
    pub created_at: String,
    pub source_id: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub commit: String,
    pub directory: String,
    pub target: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub build_image: String,
    pub runtime_image: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub build_version: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub runtime_version: String,
    pub command: String,
    pub container_id: String,
    pub container_name: String,
}

#[derive(Clone, Default, Deserialize, Serialize)]
#[serde(default, rename_all = "camelCase")]
pub(super) struct Certificate {
    pub r#ref: String,
    pub issuer: String,
    pub not_after: String,
    pub fingerprint256: String,
}

pub(super) fn list(path: &Path) -> io::Result<Vec<Record>> {
    let body = match read_private(path, MAX_BYTES, UNTRUSTED) {
        Ok(body) => body,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error),
    };
    let body = elysian_go_compat::repair_json(&body);
    let rows: Vec<Option<Record>> =
        serde_json::from_slice(&body).map_err(|_| io::Error::other(INVALID))?;
    Ok(rows.into_iter().map(Option::unwrap_or_default).collect())
}

pub(super) fn write(path: &Path, id: &str, replacement: Option<Record>) -> io::Result<()> {
    let mut rows = list(path)?;
    rows.retain(|row| row.id != id);
    if let Some(mut row) = replacement {
        if let Some(release) = &mut row.current_release {
            release.command = row.deploy_command.clone().unwrap_or_default();
            release.container_id = row.container_id.clone().unwrap_or_default();
            release.container_name = row.container_name.clone().unwrap_or_default();
        }
        rows.push(row);
    }
    let bytes = serde_json::to_vec(&rows)?;
    if bytes.len() as u64 > MAX_BYTES {
        return Err(io::Error::other("网站登记文件过大"));
    }
    crate::atomic_file::atomic_write(path, &bytes)
}

pub(super) fn read_private(path: &Path, limit: u64, untrusted: &str) -> io::Result<Vec<u8>> {
    let file = match OpenOptions::new()
        .read(true)
        .custom_flags((OFlag::O_NOFOLLOW | OFlag::O_NONBLOCK).bits())
        .open(path)
    {
        Ok(file) => file,
        Err(error) if error.raw_os_error() == Some(nix::errno::Errno::ELOOP as i32) => {
            return Err(io::Error::other(untrusted.to_owned()));
        }
        Err(error) => return Err(error),
    };
    let metadata = file.metadata()?;
    if !metadata.is_file()
        || metadata.len() > limit
        || metadata.mode() & 0o077 != 0
        || metadata.uid() != getuid().as_raw()
    {
        return Err(io::Error::other(untrusted.to_owned()));
    }
    let mut body = Vec::new();
    file.take(limit + 1).read_to_end(&mut body)?;
    if body.len() as u64 > limit {
        return Err(io::Error::other(untrusted.to_owned()));
    }
    Ok(body)
}
