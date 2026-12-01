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

#[derive(Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub(super) struct Record {
    pub current_release: Option<Release>,
    pub previous_release: Option<Release>,
    pub build_runtime_version: String,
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
    pub deploy_command: Option<String>,
    pub category: String,
    pub expiry_at: Option<String>,
    pub note: Option<String>,
    pub git_url: Option<String>,
}

#[derive(Default, Deserialize, Serialize)]
#[serde(default, rename_all = "camelCase")]
pub(super) struct Release {
    id: String,
    created_at: String,
    source_id: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    commit: String,
    directory: String,
    target: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    build_image: String,
    runtime_image: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    build_version: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    runtime_version: String,
    pub command: String,
    pub container_id: String,
    pub container_name: String,
}

#[derive(Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub(super) struct Certificate {
    pub issuer: String,
    pub not_after: String,
    pub fingerprint256: String,
}

pub(super) fn list(path: &Path) -> io::Result<Vec<Record>> {
    let file = match OpenOptions::new()
        .read(true)
        .custom_flags((OFlag::O_NOFOLLOW | OFlag::O_NONBLOCK).bits())
        .open(path)
    {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) if error.raw_os_error() == Some(nix::errno::Errno::ELOOP as i32) => {
            return Err(io::Error::other(UNTRUSTED));
        }
        Err(error) => return Err(error),
    };
    let metadata = file.metadata()?;
    if !metadata.is_file()
        || metadata.len() > MAX_BYTES
        || metadata.mode() & 0o077 != 0
        || metadata.uid() != getuid().as_raw()
    {
        return Err(io::Error::other(UNTRUSTED));
    }
    let mut body = Vec::new();
    file.take(MAX_BYTES + 1).read_to_end(&mut body)?;
    if body.len() as u64 > MAX_BYTES {
        return Err(io::Error::other(UNTRUSTED));
    }
    let body = elysian_go_compat::repair_json(&body);
    let rows: Vec<Option<Record>> =
        serde_json::from_slice(&body).map_err(|_| io::Error::other(INVALID))?;
    Ok(rows.into_iter().map(Option::unwrap_or_default).collect())
}
