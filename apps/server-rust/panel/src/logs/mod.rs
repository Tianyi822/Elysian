mod query;
mod record;
mod store;

use flate2::read::MultiGzDecoder;
use nix::fcntl::OFlag;
use query::Query;
use record::{Operation, Record, normalize};
use serde_json::{Value, json};
use std::{
    fs::{self, OpenOptions},
    io::{BufRead, BufReader},
    net::SocketAddr,
    os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt},
    path::Path,
    sync::{Arc, Mutex},
};
use store::Store;
use time::{OffsetDateTime, UtcOffset};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Kind {
    Runtime,
    Operation,
    Login,
}

impl Kind {
    const ALL: [Self; 3] = [Self::Runtime, Self::Operation, Self::Login];

    fn name(self) -> &'static str {
        match self {
            Self::Runtime => "runtime",
            Self::Operation => "operation",
            Self::Login => "login",
        }
    }
    fn table(self) -> &'static str {
        match self {
            Self::Runtime => "runtime_logs",
            Self::Operation => "operation_logs",
            Self::Login => "login_logs",
        }
    }
    fn label(self) -> &'static str {
        match self {
            Self::Runtime => "运行日志",
            Self::Operation => "操作日志",
            Self::Login => "登录日志",
        }
    }
}

pub(crate) enum Error {
    Invalid(String),
    Unavailable,
}

#[derive(Clone)]
pub struct Logs(Arc<Mutex<Option<Store>>>);

impl Logs {
    pub fn open(root: &Path) -> Self {
        let data = root.join("data");
        let opened = fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&data)
            .and_then(|()| Store::open(&data.join("logs.sqlite")).map_err(std::io::Error::other));
        let store = match opened {
            Ok(mut store) => {
                import_shards(&mut store, &root.join("logs/platform"));
                Some(store)
            }
            Err(error) => {
                eprintln!("Elysian 日志数据库不可用：{error}");
                None
            }
        };
        Self(Arc::new(Mutex::new(store)))
    }

    pub fn runtime(&self, level: &str, source: &str, message: &str) {
        if let Some(store) = &mut *self.0.lock().unwrap() {
            store.write(Record::runtime(
                &iso(OffsetDateTime::now_utc()),
                level,
                source,
                message,
            ));
        }
    }

    pub(crate) fn page(&self, kind: Kind, raw_query: &str) -> Result<Value, Error> {
        let query = Query::parse(kind, raw_query).map_err(Error::Invalid)?;
        let lock = self.0.lock().unwrap();
        let store = lock.as_ref().ok_or(Error::Unavailable)?;
        result_json(store.page(kind, query))
    }

    pub(crate) fn clear(&self, kind: Kind) -> Result<Value, Error> {
        let mut lock = self.0.lock().unwrap();
        let store = lock.as_mut().ok_or(Error::Unavailable)?;
        result_json(store.clear(kind, OffsetDateTime::now_utc()))
            .map(|cleared| json!({ "cleared": cleared }))
    }

    pub(crate) fn record_audit(&self, audit: Audit, status: u16, summary: Option<AuditSummary>) {
        let Some(store) = &mut *self.0.lock().unwrap() else {
            return;
        };
        let at = iso(OffsetDateTime::now_utc());
        let (result, level, outcome) = if status < 400 {
            ("success", "info", "成功")
        } else {
            ("failure", "warning", "失败")
        };
        if let Some((category, action)) = audit.operation {
            store.write(Record::Operation(Operation {
                at: at.clone(),
                category: category.into(),
                action: action.into(),
                result: result.into(),
                target: None,
                http_status: Some(status.into()),
                method: Some(normalize(&audit.method, 16)),
                path: Some(normalize(&audit.path, 2048)),
                summary: summary.map_or_else(String::new, |summary| normalize(&summary.0, 200)),
            }));
            store.write(Record::runtime(
                &at,
                level,
                "logs.operation",
                &format!("操作：{action}（{outcome}）"),
            ));
        }
        if let Some((peer, agent)) = audit.login {
            store.write(Record::login(&at, peer, &agent, result));
        }
        if status >= 500 && status != 503 {
            store.write(Record::runtime(
                &at,
                "error",
                "server.http",
                &format!(
                    "请求处理失败：{} {} — HTTP {status}",
                    audit.method, audit.path
                ),
            ));
        }
    }
}

pub(crate) struct Audit {
    method: String,
    path: String,
    operation: Option<(&'static str, &'static str)>,
    login: Option<(Option<SocketAddr>, String)>,
}

#[derive(Clone)]
pub(crate) struct AuditSummary(pub String);

impl Audit {
    pub(crate) fn new(
        method: &str,
        path: &str,
        peer: Option<SocketAddr>,
        user_agent: &str,
    ) -> Self {
        let operation = match (method, path) {
            ("POST", "/api/auth/login") => Some(("auth", "登录面板")),
            ("POST", "/api/auth/logout") => Some(("auth", "退出登录")),
            ("POST", "/api/auth/password") => Some(("auth", "修改面板密码")),
            ("POST", "/api/auth/username") => Some(("auth", "修改面板用户名")),
            ("POST", "/api/auth/sessions/logout-others") => Some(("auth", "退出其他会话")),
            ("POST", "/api/logs/runtime/clear") => Some(("logs", "清空运行日志")),
            ("POST", "/api/logs/operation/clear") => Some(("logs", "清空操作日志")),
            ("POST", "/api/files/rename") => Some(("files", "重命名")),
            ("POST", "/api/files/copy") => Some(("files", "复制文件")),
            ("POST", "/api/files/move") => Some(("files", "移动文件")),
            ("POST", "/api/files/compress") => Some(("files", "压缩文件")),
            ("POST", "/api/files/chmod") => Some(("files", "修改权限")),
            ("PUT", "/api/files/upload") => Some(("files", "上传文件")),
            _ => None,
        };
        Self {
            method: method.into(),
            path: path.into(),
            operation,
            login: (operation == Some(("auth", "登录面板"))).then(|| (peer, user_agent.to_owned())),
        }
    }

    pub(crate) fn captures(&self, status: u16) -> bool {
        self.operation.is_some()
            || (status >= 500 && status != 503 && !matches!(self.method.as_str(), "GET" | "HEAD"))
    }
}

fn result_json<T: serde::Serialize>(result: rusqlite::Result<T>) -> Result<Value, Error> {
    match result {
        Ok(page) => {
            Ok(serde_json::to_value(page).expect("log reports contain only JSON-compatible types"))
        }
        Err(error) => {
            eprintln!("Elysian 日志数据库查询失败：{error}");
            Err(Error::Unavailable)
        }
    }
}

fn iso(time: OffsetDateTime) -> String {
    let time = time.to_offset(UtcOffset::UTC);
    format!(
        "{}T{:02}:{:02}:{:02}.{:03}Z",
        time.date(),
        time.hour(),
        time.minute(),
        time.second(),
        time.millisecond()
    )
}

fn format_bytes(n: i64) -> String {
    let bytes = n.max(0) as f64;
    for unit in 1..=3 {
        let text = format!("{:.2}", bytes / (1024_f64).powi(unit));
        if unit == 3 || text.parse::<f64>().is_ok_and(|value| value < 1024.0) {
            return format!("{text} {}", ["KB", "MB", "GB"][(unit - 1) as usize]);
        }
    }
    unreachable!()
}

fn import_shards(store: &mut Store, root: &Path) {
    for kind in Kind::ALL {
        let Ok(entries) = root.join(kind.name()).read_dir() else {
            continue;
        };
        let mut paths: Vec<_> = entries.flatten().map(|entry| entry.path()).collect();
        paths.sort();
        for path in paths {
            let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
                continue;
            };
            let Some(gzip) = shard_name(name) else {
                continue;
            };
            if let Err(error) = import_shard(store, kind, &path, gzip) {
                eprintln!("Elysian 日志分片导入失败（{}）：{error}", path.display());
            }
        }
    }
}

fn import_shard(
    store: &mut Store,
    kind: Kind,
    path: &Path,
    gzip: bool,
) -> Result<(), Box<dyn std::error::Error>> {
    let flags = OFlag::O_NOFOLLOW | OFlag::O_NONBLOCK;
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(flags.bits())
        .open(path)?;
    let before = file.metadata()?;
    if !before.is_file() {
        return Ok(());
    }
    let reader: Box<dyn BufRead> = if gzip {
        Box::new(BufReader::new(MultiGzDecoder::new(file)))
    } else {
        Box::new(BufReader::new(file))
    };
    store.import(reader, kind)?;
    let after = path.symlink_metadata()?;
    if after.is_file()
        && after.dev() == before.dev()
        && after.ino() == before.ino()
        && after.len() == before.len()
        && after.modified()? == before.modified()?
    {
        fs::remove_file(path)?;
    }
    Ok(())
}

fn shard_name(name: &str) -> Option<bool> {
    let (name, gzip) = name
        .strip_suffix(".gz")
        .map_or((name, false), |plain| (plain, true));
    let (category, stamp) = name.strip_suffix(".jsonl")?.split_once('-')?;
    if !Kind::ALL.iter().any(|kind| kind.name() == category) {
        return None;
    }
    let (stamp, suffix) = stamp
        .split_once('_')
        .map_or((stamp, None), |(stamp, n)| (stamp, Some(n)));
    if suffix.is_some_and(|n| {
        !n.starts_with(|ch| matches!(ch, '2'..='9')) || !n.bytes().all(|b| b.is_ascii_digit())
    }) {
        return None;
    }
    let bytes = stamp.as_bytes();
    (bytes.len() == 16
        && bytes[8] == b'T'
        && bytes[15] == b'Z'
        && bytes[..8]
            .iter()
            .chain(&bytes[9..15])
            .all(u8::is_ascii_digit))
    .then_some(gzip)
}
