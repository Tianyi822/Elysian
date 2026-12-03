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

    pub(crate) fn agent_page(&self, kind: Kind, limit: i64) -> Result<Value, Error> {
        if !(1..=100).contains(&limit) {
            return Err(Error::Invalid("日志条数须为 1–100".into()));
        }
        let query = Query {
            pattern: None,
            limit,
            cursor: None,
            filters: Vec::new(),
        };
        let lock = self.0.lock().unwrap();
        let store = lock.as_ref().ok_or(Error::Unavailable)?;
        result_json(store.page(kind, query).map(|page| page.into_agent(kind)))
    }

    pub(crate) fn clear(&self, kind: Kind) -> Result<Value, Error> {
        let mut lock = self.0.lock().unwrap();
        let store = lock.as_mut().ok_or(Error::Unavailable)?;
        result_json(store.clear(kind, OffsetDateTime::now_utc()))
            .map(|cleared| json!({ "cleared": cleared }))
    }

    pub(crate) fn record_audit(&self, audit: Audit, status: u16, summary: Option<AuditSummary>) {
        self.record(audit, status, Some(status), summary);
    }

    pub(crate) fn terminal_operation(
        &self,
        category: &'static str,
        action: &'static str,
        path: &str,
        target: Option<String>,
        success: bool,
        http_status: Option<u16>,
    ) {
        let audit = Audit {
            method: "GET".into(),
            path: path.into(),
            operation: Some((category, action)),
            target,
            login: None,
        };
        self.record(audit, if success { 200 } else { 400 }, http_status, None);
    }

    fn record(
        &self,
        audit: Audit,
        status: u16,
        http_status: Option<u16>,
        summary: Option<AuditSummary>,
    ) {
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
                target: audit.target.as_deref().map(|target| normalize(target, 64)),
                http_status: http_status.map(i64::from),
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
    target: Option<String>,
    login: Option<(Option<SocketAddr>, String)>,
}

#[derive(Clone)]
pub(crate) struct AuditSummary(pub String);

#[derive(Clone)]
pub(crate) struct AuditTarget(pub String);

impl Audit {
    pub(crate) fn new(
        method: &str,
        path: &str,
        peer: Option<SocketAddr>,
        user_agent: &str,
    ) -> Self {
        let image_id = (method == "DELETE")
            .then(|| path.strip_prefix("/api/docker/images/"))
            .flatten()
            .filter(|id| !id.is_empty() && !id.contains('/'));
        let container = path
            .strip_prefix("/api/docker/containers/")
            .and_then(|tail| match (method, tail.split_once('/')) {
                ("DELETE", None) => Some((tail, "删除容器")),
                ("POST", Some((id, "start"))) => Some((id, "启动容器")),
                ("POST", Some((id, "stop"))) => Some((id, "停止容器")),
                ("POST", Some((id, "restart"))) => Some((id, "重启容器")),
                ("POST", Some((id, "recreate"))) => Some((id, "提交容器重建")),
                _ => None,
            })
            .filter(|(id, _)| !id.is_empty());
        let build = path.strip_prefix("/api/container-apps/").and_then(|tail| {
            match (method, tail.split('/').collect::<Vec<_>>().as_slice()) {
                ("POST", [slug, "builds"]) if !slug.is_empty() => Some((*slug, "提交应用镜像构建")),
                ("POST", [slug, "builds", id, "cancel"]) if !slug.is_empty() && !id.is_empty() => {
                    Some((*slug, "取消应用镜像构建"))
                }
                _ => None,
            }
        });
        let firewall = firewall_operation(method, path);
        let ssh = ssh_operation(method, path);
        let website = path
            .strip_prefix("/api/websites/")
            .and_then(|tail| match (method, tail.split_once('/')) {
                ("POST", Some((id, "running"))) => Some((id, "启停网站项目")),
                ("PUT", Some((id, "access"))) => Some((id, "调整网站访问配置")),
                ("PUT", None) => Some((tail, "修改网站项目设置")),
                ("DELETE", None) => Some((tail, "删除网站项目")),
                _ => None,
            })
            .filter(|(id, _)| !id.is_empty());
        let database = path
            .strip_prefix("/api/databases/")
            .and_then(|tail| tail.split_once('/'))
            .filter(|(id, _)| !id.is_empty() && *id != "sqlite")
            .and_then(|(id, action)| {
                let action = match (method, action) {
                    ("POST", "reveal") => "读取普通账号凭证",
                    ("DELETE", "container") => "删除数据库容器及专属卷",
                    ("POST", "reconcile") => "重新核对数据库",
                    ("DELETE", "registration") => "移除待处理接管登记",
                    _ => return None,
                };
                Some((id, action))
            });
        let sqlite = path
            .strip_prefix("/api/databases/sqlite/")
            .and_then(|tail| {
                let (id, action) = tail.split_once('/').unwrap_or((tail, ""));
                if id.is_empty() {
                    return None;
                }
                let action = match (method, action) {
                    ("DELETE", "") => "删除 SQLite 文件",
                    ("POST", "reconcile") => "重新核对 SQLite 文件",
                    ("DELETE", "registration") => "清理待处理 SQLite 文件",
                    _ => return None,
                };
                Some((id, action))
            });
        let account = path
            .strip_prefix("/api/security/users/")
            .filter(|id| !id.is_empty() && !id.contains('/'))
            .and_then(|id| match method {
                "PUT" => Some((id, "修改系统账号")),
                "DELETE" => Some((id, "删除系统账号")),
                _ => None,
            });
        let operation = match (method, path) {
            ("POST", "/api/auth/login") => Some(("auth", "登录面板")),
            ("POST", "/api/auth/logout") => Some(("auth", "退出登录")),
            ("POST", "/api/auth/password") => Some(("auth", "修改面板密码")),
            ("POST", "/api/auth/username") => Some(("auth", "修改面板用户名")),
            ("POST", "/api/auth/sessions/logout-others") => Some(("auth", "退出其他会话")),
            ("PUT", "/api/panel/ports") => Some(("security", "修改面板端口并重启")),
            ("POST", "/api/panel/restart") => Some(("security", "重启面板")),
            ("POST", "/api/logs/runtime/clear") => Some(("logs", "清空运行日志")),
            ("POST", "/api/logs/operation/clear") => Some(("logs", "清空操作日志")),
            ("POST", "/api/terminals/sessions/kill") => Some(("terminals", "结束终端会话")),
            ("POST", "/api/websites/proxy/reconcile") => Some(("websites", "重新下发反向代理配置")),
            ("POST", "/api/websites") => Some(("websites", "创建网站项目")),
            ("POST", "/api/files/rename") => Some(("files", "重命名")),
            ("POST", "/api/files/copy") => Some(("files", "复制文件")),
            ("POST", "/api/files/move") => Some(("files", "移动文件")),
            ("POST", "/api/files/compress") => Some(("files", "压缩文件")),
            ("POST", "/api/files/chmod") => Some(("files", "修改权限")),
            ("PUT", "/api/files/upload") => Some(("files", "上传文件")),
            ("POST", "/api/databases" | "/api/databases/") => {
                Some(("database", "创建或接管数据库"))
            }
            ("POST", "/api/databases/sqlite") => Some(("database", "新建 SQLite 文件")),
            ("POST", "/api/databases/sqlite/import") => Some(("database", "导入 SQLite 文件")),
            ("POST", "/api/docker/images/pull") => Some(("containers", "拉取镜像")),
            ("POST", "/api/docker/images/pull/stream") => Some(("containers", "发起镜像拉取")),
            ("POST", "/api/docker/containers") => Some(("containers", "创建容器")),
            ("POST", "/api/security/users") => Some(("security", "创建系统账号")),
            ("POST", "/api/security/users/sync") => Some(("security", "从系统同步账号清单")),
            _ if image_id.is_some() => Some(("containers", "删除镜像")),
            _ => container
                .map(|(_, action)| ("containers", action))
                .or_else(|| build.map(|(_, action)| ("containers", action)))
                .or_else(|| website.map(|(_, action)| ("websites", action)))
                .or_else(|| database.map(|(_, action)| ("database", action)))
                .or_else(|| sqlite.map(|(_, action)| ("database", action)))
                .or_else(|| firewall.map(|(action, _)| ("security", action)))
                .or_else(|| ssh.map(|(action, _)| ("security", action)))
                .or_else(|| account.map(|(_, action)| ("security", action))),
        };
        Self {
            method: method.into(),
            path: path.into(),
            operation,
            target: container
                .map(|(id, _)| format!("容器 {id}"))
                .or_else(|| {
                    build.or(website).or(database).or(sqlite).map(|(id, _)| {
                        percent_encoding::percent_decode_str(id)
                            .decode_utf8_lossy()
                            .into_owned()
                    })
                })
                .or_else(|| {
                    image_id.map(|id| {
                        format!(
                            "镜像 {}",
                            percent_encoding::percent_decode_str(id).decode_utf8_lossy()
                        )
                    })
                })
                .or_else(|| {
                    (operation == Some(("containers", "创建容器"))).then(|| "新容器".into())
                })
                .or_else(|| {
                    firewall.and_then(|(_, id)| id).map(|id| {
                        percent_encoding::percent_decode_str(id)
                            .decode_utf8_lossy()
                            .into_owned()
                    })
                })
                .or_else(|| {
                    ssh.and_then(|(_, target)| target).map(|target| {
                        percent_encoding::percent_decode_str(target)
                            .decode_utf8_lossy()
                            .into_owned()
                    })
                })
                .or_else(|| {
                    account.map(|(id, _)| {
                        format!(
                            "账号 {}",
                            percent_encoding::percent_decode_str(id).decode_utf8_lossy()
                        )
                    })
                }),
            login: (operation == Some(("auth", "登录面板"))).then(|| (peer, user_agent.to_owned())),
        }
    }

    pub(crate) fn with_target(mut self, target: Option<AuditTarget>) -> Self {
        if let Some(target) = target {
            self.target = Some(target.0);
        }
        self
    }

    pub(crate) fn captures(&self, status: u16) -> bool {
        self.operation.is_some()
            || (status >= 500 && status != 503 && !matches!(self.method.as_str(), "GET" | "HEAD"))
    }
}

fn ssh_operation<'a>(method: &str, path: &'a str) -> Option<(&'static str, Option<&'a str>)> {
    let relative = path.strip_prefix("/api/security/ssh/")?;
    Some(match (method, relative) {
        ("PUT", "service-enabled") => ("启停 SSH 服务", Some("sshd")),
        ("PUT", "auth-methods") => ("修改 SSH 登录方式", Some("sshd")),
        ("PUT", "port") => ("修改 SSH 监听端口", Some("sshd")),
        ("PUT", "root-login-policy") => ("修改 Root 登录策略", Some("sshd")),
        ("POST", "root-password") => ("重置 Root 密码", Some("root")),
        ("POST", "root-key") => ("生成 Root 密钥", Some("root")),
        ("POST", "keys") => ("创建登录密钥", None),
        ("DELETE", _) => {
            let id = relative
                .strip_prefix("keys/")
                .filter(|id| !id.is_empty() && !id.contains('/'))?;
            ("删除登录密钥", Some(id))
        }
        _ => return None,
    })
}

fn firewall_operation<'a>(method: &str, path: &'a str) -> Option<(&'static str, Option<&'a str>)> {
    let relative = path.strip_prefix("/api/security/firewall/")?;
    match (method, relative) {
        ("PUT", "toggles") => return Some(("修改防火墙开关", None)),
        ("POST", "sync") => return Some(("从系统同步防火墙规则", None)),
        ("POST", "scan/toggle") => return Some(("启停防扫描", None)),
        ("PUT", "scan/config") => return Some(("修改防扫描配置", None)),
        ("POST", "scan/unblock") => return Some(("解除 IP 封禁", None)),
        _ => (),
    }
    if method == "PUT"
        && let Some(id) = relative
            .strip_prefix("rules/")
            .and_then(|path| path.strip_suffix("/scan"))
        && !id.is_empty()
        && !id.contains('/')
    {
        return Some(("设置端口防扫描", Some(id)));
    }
    let (collection, id) = relative
        .split_once('/')
        .map_or((relative, None), |(name, id)| (name, Some(id)));
    let actions = match collection {
        "rules" => ["新增端口规则", "修改端口规则", "删除端口规则"],
        "ip-rules" => ["新增 IP 规则", "修改 IP 规则", "删除 IP 规则"],
        "forwards" => ["新增端口转发", "修改端口转发", "删除端口转发"],
        _ => return None,
    };
    match (method, id) {
        ("POST", None) => Some((actions[0], None)),
        ("PUT" | "DELETE", Some(id)) if !id.is_empty() && !id.contains('/') => {
            Some((actions[if method == "PUT" { 1 } else { 2 }], Some(id)))
        }
        _ => None,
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
