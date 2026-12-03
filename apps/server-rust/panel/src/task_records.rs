use crate::atomic_file::{self, ReplaceError};
use nix::{fcntl::OFlag, unistd::getuid};
use serde::{Deserialize, Serialize};
use serde_json::{
    Value, json,
    value::{RawValue, to_raw_value},
};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, HashSet},
    fs::{self, OpenOptions},
    io::{self, Read},
    os::unix::fs::{MetadataExt, OpenOptionsExt},
    path::{Path, PathBuf},
    sync::Mutex,
};
use time::{OffsetDateTime, format_description::well_known::Rfc3339};

pub(crate) struct Document {
    path: PathBuf,
    json: Vec<u8>,
}

impl Document {
    pub(crate) fn matches_filename(&self, id: &str) -> bool {
        self.path
            .file_name()
            .is_some_and(|name| name == format!("{id}.json").as_str())
    }

    pub(crate) fn decode<T: for<'a> Deserialize<'a>>(&self) -> io::Result<T> {
        Ok(serde_json::from_slice(&self.json)?)
    }

    pub(crate) fn check_id(&self, domain: &str, id: &str, request_id: &str) -> io::Result<()> {
        let expected = id_for_request(domain, request_id);
        if hex_id(request_id) && id == expected && self.matches_filename(id) {
            Ok(())
        } else {
            Err(io::Error::other("持久任务身份不匹配"))
        }
    }

    pub(crate) fn mark_interrupted(&mut self, code: &str, message: &str) -> io::Result<()> {
        let now = OffsetDateTime::now_utc()
            .format(&Rfc3339)
            .map_err(io::Error::other)?;
        self.patch([
            ("state", "unknown"),
            ("errorCode", code),
            ("message", message),
            ("updatedAt", now.as_str()),
        ])
    }

    pub(crate) fn patch<T: Serialize>(
        &mut self,
        updates: impl IntoIterator<Item = (&'static str, T)>,
    ) -> io::Result<()> {
        let mut fields: BTreeMap<String, Box<RawValue>> = self.decode()?;
        for (key, value) in updates {
            fields.insert(key.into(), to_raw_value(&value)?);
        }
        let body = serde_json::to_vec(&fields)?;
        write(&self.path, &body)?;
        self.json = body;
        Ok(())
    }
}

pub(crate) fn id_for_request(domain: &str, request_id: &str) -> String {
    format!("{:x}", Sha256::digest(format!("{domain}:{request_id}")))
}

pub(crate) fn write(path: &Path, body: &[u8]) -> io::Result<()> {
    atomic_file::replace(path, body).map_err(|error| match error {
        ReplaceError::BeforeRename(error) | ReplaceError::DirectorySync(error) => error,
    })
}

pub(crate) fn hex_id(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

pub(crate) fn log_page(
    entries: &[Value],
    cursor: &str,
    limit: Option<&Value>,
) -> Result<Value, &'static str> {
    let offset = if cursor.is_empty() {
        0
    } else {
        cursor
            .parse::<usize>()
            .ok()
            .filter(|offset| *offset <= isize::MAX as usize && offset.to_string() == cursor)
            .ok_or("结构化日志游标无效")?
    };
    let limit = match limit.map_or(Some(0), |value| {
        crate::json_number::exact_integer(&value.to_string())
    }) {
        Some(0) => 50,
        Some(limit @ 1..=100) => limit as usize,
        _ => return Err("日志分页数量须为 1 到 100"),
    };
    if offset > entries.len() {
        return Err("结构化日志游标超出范围");
    }
    let end = (offset + limit).min(entries.len());
    let more = end < entries.len();
    Ok(json!({
        "entries": &entries[offset..end], "cursor": cursor, "limit": limit,
        "next": if more { end.to_string() } else { String::new() }, "hasMore": more,
    }))
}

pub(crate) fn visit(
    root: &Path,
    limit: u64,
    mut visit: impl FnMut(Document) -> io::Result<()>,
) -> io::Result<()> {
    let uid = getuid().as_raw();
    let info = match fs::symlink_metadata(root) {
        Ok(info) => info,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error),
    };
    if !info.is_dir() || info.uid() != uid || info.mode() & 0o077 != 0 {
        return Err(io::Error::other("持久任务目录身份或权限无效"));
    }
    for entry in fs::read_dir(root)? {
        let entry = entry?;
        if !entry.file_name().as_encoded_bytes().ends_with(b".json") {
            continue;
        }
        let path = entry.path();
        let json = read_file(&path, limit)?;
        visit(Document { path, json })?;
    }
    Ok(())
}

pub(crate) fn read_file(path: &Path, limit: u64) -> io::Result<Vec<u8>> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags((OFlag::O_NOFOLLOW | OFlag::O_NONBLOCK).bits())
        .open(path)?;
    let info = file.metadata()?;
    if !info.is_file() || info.uid() != getuid().as_raw() || info.mode() & 0o077 != 0 || info.len() > limit {
        return Err(io::Error::other("持久任务文件身份或权限无效"));
    }
    let mut json = Vec::new();
    file.take(limit + 1).read_to_end(&mut json)?;
    if json.len() as u64 > limit {
        return Err(io::Error::other("持久任务文件超出读取限制"));
    }
    Ok(json)
}

#[derive(Default)]
pub(crate) struct Reservations(Mutex<HashSet<String>>);

impl Reservations {
    pub(crate) fn try_acquire(&self, keys: Vec<String>) -> Option<Reservation<'_>> {
        let mut held = self.0.lock().unwrap();
        if keys.iter().any(|key| held.contains(key)) {
            return None;
        }
        held.extend(keys.iter().cloned());
        Some(Reservation { held: self, keys })
    }
}

pub(crate) struct Reservation<'a> {
    held: &'a Reservations,
    keys: Vec<String>,
}

impl Drop for Reservation<'_> {
    fn drop(&mut self) {
        let mut held = self.held.0.lock().unwrap();
        for key in &self.keys {
            held.remove(key);
        }
    }
}

pub(crate) trait ContainerProvisionGuard: Send + Sync {
    fn try_reserve(&self, id: &str, name: &str) -> Option<Reservation<'_>>;
    fn blocks(&self, id: &str, name: &str) -> io::Result<bool>;
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub(crate) enum State {
    Running,
    Succeeded,
    Failed,
    Unknown,
}

#[derive(Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Identity {
    pub(crate) id: String,
    pub(crate) request_id: String,
    pub(crate) target: String,
    pub(crate) digest: String,
}

#[derive(Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct Reference {
    pub domain: String,
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub request_id: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub target: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub digest: String,
}

impl Identity {
    pub(crate) fn reference(&self, domain: &str) -> Reference {
        Reference {
            domain: domain.into(),
            id: self.id.clone(),
            request_id: self.request_id.clone(),
            target: self.target.clone(),
            digest: self.digest.clone(),
        }
    }

    pub(crate) fn matches(&self, reference: &Reference) -> bool {
        (reference.id.is_empty() || reference.id == self.id)
            && (reference.request_id.is_empty() || reference.request_id == self.request_id)
            && (reference.target.is_empty() || reference.target == self.target)
            && (reference.digest.is_empty() || reference.digest == self.digest)
    }
}

#[derive(Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Resolution {
    pub(crate) id: String,
    pub(crate) task_id: String,
    pub(crate) request_id: String,
    pub(crate) target: String,
    pub(crate) digest: String,
    pub(crate) decision: String,
    pub(crate) evidence: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub(crate) effect: String,
}

impl Resolution {
    pub(crate) fn matches(&self, task: &Identity) -> bool {
        !self.id.is_empty()
            && self.task_id == task.id
            && self.request_id == task.request_id
            && self.target == task.target
            && !self.digest.is_empty()
            && self.digest == task.digest
            && !self.evidence.is_empty()
            && self.evidence.len() <= 8192
            && matches!(
                self.decision.as_str(),
                "confirmed-completed" | "confirmed-stopped"
            )
    }
}
