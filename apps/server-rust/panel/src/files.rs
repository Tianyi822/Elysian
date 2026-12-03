mod agent;
mod downloads;
mod mutations;
pub(crate) use mutations::rename_noreplace;
mod walk;

pub use agent::RootGrant;
pub(crate) use agent::{Action as AgentAction, Arguments as AgentArguments};
pub(crate) use downloads::Download;
pub(crate) use mutations::{Transfer, UPLOAD_MAX_BYTES, UploadRequest};

use crate::accounts;
use elysian_go_compat::{repair_utf8, utf16_len};
use nix::{
    errno::Errno,
    fcntl::AtFlags,
    sys::stat::{FileStat, fstatat},
};
use serde::Serialize;
use std::{
    collections::HashMap,
    ffi::OsStr,
    fs::{self, File},
    io,
    os::{
        fd::{AsFd, OwnedFd},
        unix::{ffi::OsStrExt, fs::MetadataExt},
    },
    path::{Path, PathBuf},
    sync::Arc,
};
use time::{OffsetDateTime, macros::format_description};
use tokio::sync::{Mutex, Semaphore};
use tokio_util::sync::CancellationToken;
use walk::{Traversal, WalkError, directory, names, open_directory};

const LIST_LIMIT: usize = 10_000;
const SEARCH_LIMIT: usize = 1_000;

#[derive(Clone)]
pub struct Files {
    size_scans: Arc<Semaphore>,
    mutation: Arc<Mutex<()>>,
    protected: Arc<mutations::Protected>,
    pub(crate) transfers: downloads::Transfers,
    uploads: Arc<mutations::Uploads>,
}

#[derive(Debug)]
pub(crate) enum Error {
    Invalid(String),
    Transfer(u16, &'static str),
    Failed(String),
    Internal,
}

type Result<T> = std::result::Result<T, Error>;

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Entry {
    name: String,
    kind: &'static str,
    mode: String,
    owner: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    size_bytes: Option<i64>,
    modified_at: String,
}

#[derive(Serialize)]
pub(crate) struct SearchResult {
    #[serde(flatten)]
    entry: Entry,
    path: String,
}

impl Files {
    pub fn new(home: &Path, root: &Path) -> Self {
        Self {
            size_scans: Arc::new(Semaphore::new(4)),
            mutation: Arc::new(Mutex::new(())),
            protected: Arc::new(mutations::Protected::new(home)),
            transfers: downloads::Transfers::new(root),
            uploads: Arc::new(mutations::Uploads::default()),
        }
    }

    pub async fn close_transfers(&self) {
        self.transfers.close().await;
        self.uploads.clear();
    }

    pub(crate) async fn list(&self, input: &str) -> Result<Vec<Entry>> {
        let path = normalize(input)?;
        let path_label = input.to_owned();
        let fd =
            scan(move |_| directory(&path).map_err(|error| directory_error(&path_label, error)))
                .await?;
        let owners = accounts::owners().await.map_err(account_error)?;
        scan(move |cancel| list_entries(&fd, &owners, cancel)).await
    }

    pub(crate) async fn size(&self, input: &str) -> Result<i64> {
        let path = normalize(input)?;
        let input = input.to_owned();
        let permit = self
            .size_scans
            .clone()
            .acquire_owned()
            .await
            .map_err(|_| Error::Internal)?;
        scan(move |cancel| {
            let _permit = permit;
            size_bytes(&path, &input, cancel)
        })
        .await
    }

    pub(crate) async fn search(&self, input: &str) -> Result<Vec<SearchResult>> {
        let needle = normalize_search(input);
        if needle.is_empty() {
            return Ok(Vec::new());
        }
        let owners = accounts::owners().await.map_err(account_error)?;
        let bun = self.protected.bun().to_owned();
        scan(move |cancel| search_entries(Path::new("/"), &bun, &needle, &owners, cancel)).await
    }
}

async fn scan<T: Send + 'static>(
    operation: impl FnOnce(&CancellationToken) -> Result<T> + Send + 'static,
) -> Result<T> {
    let cancel = CancellationToken::new();
    let _drop = cancel.clone().drop_guard();
    tokio::task::spawn_blocking(move || operation(&cancel))
        .await
        .map_err(|_| Error::Internal)?
}

fn directory_error(input: &str, error: Errno) -> Error {
    if missing(error) {
        Error::Invalid(format!("目录不存在：{input}"))
    } else {
        Error::Internal
    }
}

fn account_error(error: io::Error) -> Error {
    eprintln!("getent 执行失败（getent passwd）：{error}");
    Error::Internal
}

fn list_entries(
    dir: &impl AsFd,
    owners: &HashMap<u32, String>,
    cancel: &CancellationToken,
) -> Result<Vec<Entry>> {
    let mut entries = Vec::new();
    for name in names(dir, cancel).map_err(|_| Error::Internal)? {
        if cancel.is_cancelled() {
            return Err(Error::Internal);
        }
        if let Some(stats) = stat_entry(dir, &name).map_err(|_| Error::Internal)? {
            entries.push(entry(&name, &stats, owners));
            if entries.len() == LIST_LIMIT {
                break;
            }
        }
    }
    Ok(entries)
}

fn size_bytes(path: &Path, input: &str, cancel: &CancellationToken) -> Result<i64> {
    let stat = fs::metadata(path).map_err(|error| {
        error
            .raw_os_error()
            .map(Errno::from_raw)
            .map_or(Error::Internal, |error| directory_error(input, error))
    })?;
    let resolved = fs::canonicalize(path).map_err(|_| Error::Internal)?;
    if virtual_path(path) || virtual_path(&resolved) {
        return Err(Error::Invalid(format!(
            "拒绝操作系统虚拟目录：{}",
            path.display()
        )));
    }
    if !stat.is_dir() {
        return i64::try_from(stat.len()).map_err(|_| Error::Internal);
    }
    let fd = File::from(open_directory(&resolved).map_err(|_| Error::Internal)?);
    let actual = fd.metadata().map_err(|_| Error::Internal)?;
    if actual.dev() != stat.dev() || actual.ino() != stat.ino() {
        return Err(Error::Internal);
    }
    let fd = OwnedFd::from(fd);
    let mut total = 0i64;
    let walk = Traversal::new(cancel, |_| false).descendants(&fd, &resolved, |_, _, _, stats| {
        if !walk::is_dir(stats) {
            total = total.checked_add(stats.st_size).ok_or(Errno::EOVERFLOW)?;
        }
        Ok(true)
    });
    match walk {
        Ok(()) => Ok(total),
        Err(WalkError::Limit) => Err(Error::Invalid(
            "目录规模超出统计上限（50000 个条目），请缩小统计范围".into(),
        )),
        Err(WalkError::Io | WalkError::Virtual) => Err(Error::Internal),
    }
}

fn search_entries(
    root: &Path,
    bun: &Path,
    needle: &str,
    owners: &HashMap<u32, String>,
    cancel: &CancellationToken,
) -> Result<Vec<SearchResult>> {
    let fd = open_directory(root).map_err(|_| Error::Internal)?;
    let mut results = Vec::new();
    let walk = Traversal::new(cancel, |path| {
        path.ends_with("node_modules") || path.starts_with(bun)
    });
    match walk.descendants(&fd, root, |dir, name, path, _| {
        let path = repair_utf8(path.as_os_str().as_bytes());
        if normalize_search(&path).contains(needle)
            && let Some(stats) = stat_entry(dir, name)?
        {
            results.push(SearchResult {
                entry: entry(name, &stats, owners),
                path,
            });
        }
        Ok(results.len() < SEARCH_LIMIT)
    }) {
        Ok(()) | Err(WalkError::Limit) => Ok(results),
        Err(WalkError::Io | WalkError::Virtual) => Err(Error::Internal),
    }
}

fn stat_entry(dir: &impl AsFd, name: &OsStr) -> nix::Result<Option<FileStat>> {
    match fstatat(dir, name, AtFlags::empty()) {
        Ok(stat) => Ok(Some(stat)),
        Err(error) if missing(error) || error == Errno::ELOOP => {
            match fstatat(dir, name, AtFlags::AT_SYMLINK_NOFOLLOW) {
                Ok(stat) => Ok(Some(stat)),
                Err(error) if missing(error) => Ok(None),
                Err(error) => Err(error),
            }
        }
        Err(error) => Err(error),
    }
}

fn entry(name: &OsStr, stat: &FileStat, owners: &HashMap<u32, String>) -> Entry {
    let directory = walk::is_dir(stat);
    let time = OffsetDateTime::from_unix_timestamp(stat.st_mtime)
        .ok()
        .and_then(|time| time.replace_nanosecond(stat.st_mtime_nsec as u32).ok())
        .unwrap_or(OffsetDateTime::UNIX_EPOCH);
    let modified_at = time
        .format(format_description!(
            "[year]-[month]-[day]T[hour]:[minute]:[second].[subsecond digits:3]Z"
        ))
        .expect("formatted timestamp");
    Entry {
        name: repair_utf8(name.as_bytes()),
        kind: if directory { "directory" } else { "file" },
        mode: format!("{:03o}", stat.st_mode & 0o777),
        owner: owners
            .get(&stat.st_uid)
            .cloned()
            .unwrap_or_else(|| stat.st_uid.to_string()),
        size_bytes: (!directory).then_some(stat.st_size),
        modified_at,
    }
}

fn missing(error: Errno) -> bool {
    matches!(error, Errno::ENOENT | Errno::ENOTDIR)
}

fn normalize(input: &str) -> Result<PathBuf> {
    let invalid = || Error::Invalid(format!("无效的文件路径：{input}"));
    if !input.starts_with('/') || has_control(input) {
        return Err(invalid());
    }
    let mut path = PathBuf::from("/");
    for name in input.split('/').filter(|name| !name.is_empty()) {
        if matches!(name, "." | "..") {
            return Err(invalid());
        }
        path.push(name);
    }
    if utf16_len(path.as_os_str().as_bytes()) > 4096 {
        return Err(invalid());
    }
    Ok(path)
}

fn has_control(text: &str) -> bool {
    text.chars()
        .any(|ch| matches!(ch, '\0'..='\u{1f}' | '\u{7f}'..='\u{9f}'))
}

fn virtual_path(path: &Path) -> bool {
    ["/proc", "/sys", "/dev"]
        .iter()
        .any(|prefix| path.starts_with(prefix))
}

fn normalize_search(text: &str) -> String {
    text.chars()
        .filter(|ch| !js_whitespace(*ch))
        .map(|ch| ch.to_lowercase().next().expect("one lowercase character"))
        .collect()
}

pub(crate) fn js_whitespace(ch: char) -> bool {
    matches!(ch, '\t'..='\r' | ' ' | '\u{a0}' | '\u{1680}' | '\u{2000}'..='\u{200a}'
        | '\u{2028}' | '\u{2029}' | '\u{202f}' | '\u{205f}' | '\u{3000}' | '\u{feff}')
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    pub(super) struct Fixture(pub(super) PathBuf);
    impl Fixture {
        pub(super) fn new() -> Self {
            let mut nonce = [0; 16];
            getrandom::fill(&mut nonce).unwrap();
            let root = std::env::temp_dir().join(format!(
                "elysian-file-scan-{:032x}",
                u128::from_ne_bytes(nonce)
            ));
            fs::create_dir(&root).unwrap();
            Self(fs::canonicalize(root).unwrap())
        }
    }
    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn path_contract_uses_utf16_and_rejects_traversal_and_c1() {
        assert_eq!(normalize("///var//logs/").unwrap(), Path::new("/var/logs"));
        assert_eq!(normalize("/一二/日志").unwrap(), Path::new("/一二/日志"));
        assert!(normalize(&format!("/{}", "𠀀".repeat(2047))).is_ok());
        assert!(normalize(&format!("/{}", "𠀀".repeat(2048))).is_err());
        for path in ["", "etc", "/etc/../root", "/./etc", "/tmp/\u{0085}"] {
            assert!(normalize(path).is_err(), "{path:?}");
        }
    }

    #[test]
    fn file_scan_preserves_presented_targets_without_traversing_links() {
        let Fixture(root) = &Fixture::new();
        for directory in ["project", "project/node_modules", ".bun", "other"] {
            fs::create_dir(root.join(directory)).unwrap();
        }
        for (file, data) in [
            ("project/Nice Document.txt", "one"),
            ("project/node_modules/nice-document.txt", "two"),
            (".bun/nice-document.txt", "three"),
            ("other/unrelated", "0123456789"),
        ] {
            fs::write(root.join(file), data).unwrap();
        }
        symlink("../other", root.join("project/alias")).unwrap();
        symlink("absent", root.join("project/dangling")).unwrap();
        symlink("loop", root.join("project/loop")).unwrap();
        symlink("/dev", root.join("project/virtual")).unwrap();
        let cancel = CancellationToken::new();
        let dir = open_directory(&root.join("project")).unwrap();
        let listing = list_entries(&dir, &HashMap::new(), &cancel).unwrap();
        assert_eq!(
            listing
                .iter()
                .map(|entry| (entry.name.as_str(), entry.kind, entry.size_bytes))
                .collect::<Vec<_>>(),
            [
                ("Nice Document.txt", "file", Some(3)),
                ("alias", "directory", None),
                ("dangling", "file", Some(6)),
                ("loop", "file", Some(4)),
                ("node_modules", "directory", None),
                ("virtual", "directory", None)
            ]
        );
        let project = root.join("project");
        assert_eq!(
            size_bytes(&project, "", &cancel).unwrap(),
            3 + 8 + 6 + 4 + 3 + 4
        );
        assert!(matches!(
            size_bytes(&project.join("virtual"), "", &cancel),
            Err(Error::Invalid(_))
        ));
        let results = search_entries(
            root,
            &root.join(".bun"),
            &normalize_search("NICE\u{feff} DOcument"),
            &HashMap::new(),
            &cancel,
        )
        .unwrap();
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].entry.name, "Nice Document.txt");
        cancel.cancel();
        assert!(size_bytes(&project, "", &cancel).is_err());
    }
}
