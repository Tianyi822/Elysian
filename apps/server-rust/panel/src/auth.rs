pub(crate) mod reset;

use crate::{atomic_file::atomic_write, fixed_window::FixedWindow};
use base64::{
    Engine,
    engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD},
};
use nix::{
    errno::Errno,
    fcntl::{Flock, FlockArg, OFlag},
    unistd::getuid,
};
use scrypt::{Params, scrypt};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    fs::{self, File, OpenOptions},
    io::{self, Read},
    os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt},
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::Duration,
};
use subtle::ConstantTimeEq;
use time::{OffsetDateTime, format_description::well_known::Rfc3339};
use tokio::sync::watch;

const IDLE_MS: i64 = 12 * 60 * 60 * 1000;
const ABSOLUTE_MS: i64 = 7 * 24 * 60 * 60 * 1000;
const DUMMY_HASH: &str =
    "scrypt:16384:8:1:gHVny9OjiCIiWu2eOy7x2w==:xyuNcMcJqD1p6oVNyGvkB4wS8bA6OR/5ydmSZUo30o4=";

#[derive(Clone, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
struct Credentials {
    version: u32,
    username: String,
    password_hash: String,
    password_changed_at: String,
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Session {
    pub id: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub username: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub client: String,
    created_at: i64,
    last_used_at: i64,
    pub(crate) pwd_epoch: String,
}

impl Session {
    fn expired(&self, now: i64) -> bool {
        now.saturating_sub(self.last_used_at) > IDLE_MS
            || now.saturating_sub(self.created_at) > ABSOLUTE_MS
    }
}

#[derive(Serialize)]
struct SessionFile<'a> {
    version: u32,
    sessions: &'a [Session],
}

#[derive(Clone)]
pub struct Auth(Arc<Inner>);

struct Inner {
    credentials: PathBuf,
    session_file: PathBuf,
    origins: PathBuf,
    password_audit: PathBuf,
    sessions: Mutex<Vec<Session>>,
    session_changes: watch::Sender<()>,
    login_window: FixedWindow,
    dev: bool,
    secure: bool,
}

impl Auth {
    pub(crate) fn first_boot(root: &Path, dev: bool) -> io::Result<bool> {
        if dev {
            println!("[警告] 开发固定账号已启用（ELYSIAN_AUTH_DEV=1），禁止用于生产部署");
            return Ok(false);
        }
        let dir = root.join("config");
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&dir)?;
        let path = dir.join("panel-credentials.json");
        let _init = lock(&path.with_extension("json.init.lock"))?;
        let _write = lock(&path.with_extension("json.write.lock"))?;
        if read_credentials(&path)?.is_some() {
            return Ok(false);
        }
        match fs::symlink_metadata(&path) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
            Ok(_) => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "面板凭据文件已存在但不可用，拒绝自动生成替代密码",
                ));
            }
        }
        let password = initial_password()?;
        let credentials = Credentials {
            version: 1,
            username: "admin".into(),
            password_hash: hash(&password)?,
            password_changed_at: iso(now_ms()),
        };
        save_credentials(&path, &credentials)?;
        println!("==================================================");
        println!("Elysian 面板已生成初始管理员账号");
        println!("用户名：admin");
        println!("初始密码：{password}");
        println!("密码只显示这一次，请立即登录并妥善保管。");
        println!("修改密码：sudo ely resetpwd（脚本通道：HOME=/var/lib/elysian elysian resetpwd）");
        println!("==================================================");
        Ok(true)
    }

    pub fn open(root: &Path, dev: bool, secure: bool) -> io::Result<Self> {
        let session_file = root.join("state/panel-sessions.json");
        let sessions = load_sessions(&session_file)?;
        Ok(Self(Arc::new(Inner {
            credentials: root.join("config/panel-credentials.json"),
            session_file,
            origins: root.join("config/sso-return-origins.json"),
            password_audit: root.join("logs/panel-password-audit.jsonl"),
            sessions: Mutex::new(sessions),
            session_changes: watch::channel(()).0,
            login_window: FixedWindow::new(5, Duration::from_secs(60)),
            dev,
            secure,
        })))
    }

    pub(crate) fn dev(&self) -> bool {
        self.0.dev
    }

    pub(crate) fn take_login(&self) -> Result<(), u64> {
        self.0.login_window.take()
    }

    fn credentials(&self) -> io::Result<Option<Credentials>> {
        read_credentials(&self.0.credentials)
    }

    pub(crate) fn terminal_epoch(&self) -> io::Result<String> {
        let credentials = self.credentials()?;
        if credentials.is_none() {
            match fs::symlink_metadata(&self.0.credentials) {
                Err(error) if self.0.dev && error.kind() == io::ErrorKind::NotFound => {}
                Err(error) => return Err(error),
                Ok(_) => return Err(io::Error::new(io::ErrorKind::InvalidData, "面板凭据不可用")),
            }
        }
        Ok(epoch(&credentials).to_owned())
    }

    pub(crate) fn login(
        &self,
        username: String,
        password: String,
        client: String,
    ) -> io::Result<Option<Session>> {
        let credentials = self.credentials()?;
        let dev = self.0.dev && equal(&username, "dev") && equal(&password, "dev-elysian");
        let candidate = credentials
            .as_ref()
            .filter(|cred| equal(&username, &cred.username));
        let hash = if dev {
            DUMMY_HASH
        } else {
            candidate.map_or(DUMMY_HASH, |cred| cred.password_hash.as_str())
        };
        let matched = verify(&password, hash);
        if !dev && !(matched && candidate.is_some()) {
            return Ok(None);
        }

        let mut sessions = self.0.sessions.lock().unwrap();
        if self.credentials()? != credentials {
            return Ok(None);
        }
        let now = now_ms();
        let session = Session {
            id: random_id()?,
            username,
            client,
            created_at: now,
            last_used_at: now,
            pwd_epoch: epoch(&credentials).to_owned(),
        };
        let mut next: Vec<_> = sessions
            .iter()
            .filter(|row| row.client != session.client)
            .cloned()
            .collect();
        next.push(session.clone());
        self.save(&next)?;
        *sessions = next;
        self.0.session_changes.send_replace(());
        Ok(Some(session))
    }

    pub(crate) fn session(&self, id: &str, touch: bool) -> io::Result<Option<Session>> {
        let mut sessions = self.0.sessions.lock().unwrap();
        let credentials = self.credentials()?;
        let epoch = epoch(&credentials);
        let now = now_ms();
        let mut next: Vec<_> = sessions
            .iter()
            .filter(|s| !s.expired(now) && (s.id != id || s.pwd_epoch == epoch))
            .cloned()
            .collect();
        let mut current = next.iter_mut().find(|s| s.id == id).map(|s| {
            if touch {
                s.last_used_at = now;
            }
            s.clone()
        });
        if next.len() != sessions.len() {
            self.save(&next)?;
            self.0.session_changes.send_replace(());
        }
        *sessions = next;
        if let Some(session) = &mut current {
            if self.credentials()? != credentials {
                return Ok(None);
            }
            if session.username.is_empty() {
                session.username = credentials.map(|cred| cred.username).unwrap_or_else(|| {
                    if self.0.dev {
                        "dev".into()
                    } else {
                        "admin".into()
                    }
                });
            }
        }
        Ok(current)
    }

    pub(crate) fn session_changes(&self) -> watch::Receiver<()> {
        self.0.session_changes.subscribe()
    }

    pub(crate) fn logout(&self, id: &str) -> io::Result<()> {
        self.remove_sessions(|session| session.id != id)
    }

    pub(crate) fn logout_others(&self, id: &str) -> io::Result<()> {
        self.remove_sessions(|session| session.id == id)
    }

    fn remove_sessions(&self, retain: impl Fn(&Session) -> bool) -> io::Result<()> {
        let mut sessions = self.0.sessions.lock().unwrap();
        let next: Vec<_> = sessions.iter().filter(|s| retain(s)).cloned().collect();
        if next.len() != sessions.len() {
            self.save(&next)?;
            *sessions = next;
            self.0.session_changes.send_replace(());
        }
        Ok(())
    }

    pub(crate) fn list(&self) -> Vec<Session> {
        let now = now_ms();
        let sessions = self.0.sessions.lock().unwrap();
        sessions
            .iter()
            .filter(|s| !s.expired(now))
            .cloned()
            .collect()
    }

    pub(crate) fn change(
        &self,
        session: &Session,
        current_password: &str,
        change: Change,
    ) -> Result<(), ChangeError> {
        let expected = self
            .credentials()?
            .ok_or(ChangeError::Rejected(match &change {
                Change::Username(_) => "面板凭据不可用，无法修改用户名",
                Change::Password { .. } => "面板凭据不可用，无法修改密码",
            }))?;
        if session.pwd_epoch != expected.password_changed_at {
            return Err(ChangeError::Rejected(
                "账号凭据已发生变化，请重新登录后再试",
            ));
        }
        if let Change::Username(name) = &change {
            if !(3..=32).contains(&name.len())
                || !name
                    .bytes()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'-'))
            {
                return Err(ChangeError::Rejected(
                    "用户名须为 3–32 位英文字母、数字、下划线或短横线",
                ));
            }
            if name == "dev" {
                return Err(ChangeError::Rejected("不能使用开发保留用户名 dev"));
            }
            if name == &expected.username {
                return Err(ChangeError::Rejected("新用户名不能与当前用户名相同"));
            }
        }
        if !verify(current_password, &expected.password_hash) {
            return Err(ChangeError::Rejected("当前密码不正确"));
        }
        let (username, password_hash) = match change {
            Change::Username(name) => (name, expected.password_hash.clone()),
            Change::Password { next, confirm } => {
                if next != confirm {
                    return Err(ChangeError::Rejected("两次输入的密码不一致"));
                }
                if next.encode_utf16().count() < 8 {
                    return Err(ChangeError::Rejected("密码至少需要 8 位"));
                }
                (expected.username.clone(), hash(&next)?)
            }
        };
        let _lock = lock(&self.0.credentials.with_extension("json.write.lock"))?;
        let sessions = self.0.sessions.lock().unwrap();
        if !sessions
            .iter()
            .any(|row| row.id == session.id && !row.expired(now_ms()))
            || self.credentials()?.as_ref() != Some(&expected)
        {
            return Err(ChangeError::Rejected(
                "账号凭据已发生变化，请重新登录后再试",
            ));
        }
        let updated = Credentials {
            version: 1,
            username,
            password_hash,
            password_changed_at: next_epoch(Some(&expected))?,
        };
        save_credentials(&self.0.credentials, &updated)?;
        self.0.session_changes.send_replace(());
        Ok(())
    }

    pub(crate) fn record_password_change(&self, actor: &str, reason: Option<&'static str>) {
        let path = &self.0.password_audit;
        if let Err(error) = append_password_audit(path, "panel-http", actor, reason) {
            eprintln!("面板改密审计不可用：{error}");
        }
    }

    fn save(&self, sessions: &[Session]) -> io::Result<()> {
        atomic_write(
            &self.0.session_file,
            &serde_json::to_vec_pretty(&SessionFile {
                version: 1,
                sessions,
            })?,
        )
    }

    pub(crate) fn cookie(&self, id: &str) -> String {
        let max_age = if id.is_empty() { 0 } else { ABSOLUTE_MS / 1000 };
        let secure = if self.0.secure { "; Secure" } else { "" };
        format!("elysian_session={id}; Path=/; HttpOnly; SameSite=Lax; Max-Age={max_age}{secure}")
    }

    pub(crate) fn return_to(&self, raw: &str) -> Option<String> {
        let raw = raw.trim();
        if raw.encode_utf16().count() > 2048 {
            return None;
        }
        let (origin, tail) = loopback_url(raw)?;
        let data = read_file(&self.0.origins, 16 * 1024, false).ok()??;
        let file: serde_json::Value = serde_json::from_slice(&data).ok()?;
        let allowed = file["version"].as_f64() == Some(1.0)
            && file["origins"]
                .as_array()?
                .iter()
                .any(|v| v.as_str() == Some(&origin));
        allowed.then(|| format!("{origin}{tail}"))
    }
}

pub(crate) enum Change {
    Username(String),
    Password { next: String, confirm: String },
}

pub(crate) enum ChangeError {
    Rejected(&'static str),
    Storage,
}
impl From<io::Error> for ChangeError {
    fn from(error: io::Error) -> Self {
        eprintln!("面板凭据更新失败：{error}");
        Self::Storage
    }
}

fn append_password_audit(
    path: &Path,
    source: &str,
    actor: &str,
    reason: Option<&str>,
) -> io::Result<()> {
    const MAX: usize = 1024 * 1024;
    let parent = path.parent().expect("audit file has parent");
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(parent)?;
    let _lock = lock(&path.with_extension("jsonl.lock"))?;
    let actor = actor.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut used = 0;
    let actor: String = actor
        .chars()
        .filter(|c| !c.is_control())
        .take_while(|c| {
            used += c.len_utf16();
            used <= 100
        })
        .collect();
    let now = now_ms();
    let mut record = serde_json::json!({
        "at": iso(now), "source": source, "actor": actor,
        "result": if reason.is_some() { "failure" } else { "success" },
    });
    if let Some(reason) = reason {
        record["reason"] = reason.into();
    }
    let line = serde_json::to_string(&record)?;
    let old = read_file(path, (MAX * 2) as u64, true)?;
    if old.is_none() && fs::symlink_metadata(path).is_ok() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "audit file is not trusted",
        ));
    }
    let old = old.unwrap_or_default();
    let mut kept = Vec::new();
    let mut size = line.len() + 1;
    for entry in old.rsplit(|byte| *byte == b'\n') {
        let valid = serde_json::from_slice::<serde_json::Value>(entry)
            .ok()
            .and_then(|row| timestamp_ms(row["at"].as_str()?))
            .is_some_and(|at| now.saturating_sub(at) <= 30 * 86_400_000);
        if !valid {
            continue;
        }
        if size + entry.len() + 1 > MAX {
            break;
        }
        size += entry.len() + 1;
        kept.push(entry);
    }
    let mut output = Vec::with_capacity(size);
    for entry in kept.into_iter().rev() {
        output.extend_from_slice(entry);
        output.push(b'\n');
    }
    output.extend_from_slice(line.as_bytes());
    output.push(b'\n');
    atomic_write(path, &output)
}

fn timestamp_ms(timestamp: &str) -> Option<i64> {
    let at = OffsetDateTime::parse(timestamp, &Rfc3339).ok()?;
    i64::try_from(at.unix_timestamp_nanos() / 1_000_000).ok()
}

fn lock(path: &Path) -> io::Result<Flock<File>> {
    let flags = OFlag::O_NOFOLLOW | OFlag::O_NONBLOCK;
    let file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .mode(0o600)
        .custom_flags(flags.bits())
        .open(path)?;
    let info = file.metadata()?;
    if !info.is_file()
        || info.nlink() != 1
        || info.mode() & 0o077 != 0
        || info.uid() != getuid().as_raw()
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "lock file is not trusted",
        ));
    }
    let mut pending = file;
    loop {
        match Flock::lock(pending, FlockArg::LockExclusive) {
            Ok(locked) => return Ok(locked),
            Err((file, Errno::EINTR)) => pending = file,
            Err((_, error)) => return Err(error.into()),
        }
    }
}

fn hash(password: &str) -> io::Result<String> {
    hash_bytes(password.as_bytes())
}

fn hash_bytes(password: &[u8]) -> io::Result<String> {
    let mut salt = [0; 16];
    getrandom::fill(&mut salt).map_err(|e| io::Error::other(e.to_string()))?;
    let mut hash = [0; 32];
    let params = Params::new(14, 8, 1, 32).expect("panel scrypt parameters");
    scrypt(password, &salt, &params, &mut hash).map_err(io::Error::other)?;
    Ok(format!(
        "scrypt:16384:8:1:{}:{}",
        STANDARD.encode(salt),
        STANDARD.encode(hash)
    ))
}

fn next_epoch(current: Option<&Credentials>) -> io::Result<String> {
    let now = iso(now_ms());
    let Some(credential) = current.filter(|row| row.password_changed_at >= now) else {
        return Ok(now);
    };
    let prior = timestamp_ms(&credential.password_changed_at)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "invalid credential epoch"))?;
    let next = prior
        .checked_add(1)
        .ok_or_else(|| io::Error::other("credential epoch overflow"))?;
    Ok(iso(next))
}

impl Session {
    pub(crate) fn created_at_iso(&self) -> String {
        iso(self.created_at)
    }
    pub(crate) fn last_used_at_iso(&self) -> String {
        iso(self.last_used_at)
    }
}

fn iso(millis: i64) -> String {
    let timestamp = OffsetDateTime::from_unix_timestamp_nanos(i128::from(millis) * 1_000_000)
        .unwrap_or(OffsetDateTime::UNIX_EPOCH);
    format!(
        "{}T{:02}:{:02}:{:02}.{:03}Z",
        timestamp.date(),
        timestamp.hour(),
        timestamp.minute(),
        timestamp.second(),
        timestamp.millisecond()
    )
}

fn loopback_url(raw: &str) -> Option<(String, String)> {
    let (scheme, rest) = raw.split_once("://")?;
    let scheme = scheme.to_ascii_lowercase();
    if scheme != "http" && scheme != "https" {
        return None;
    }
    let normalized = rest.replace('\\', "/");
    let host_end = normalized.find(['/', '?', '#']).unwrap_or(normalized.len());
    let authority: axum::http::uri::Authority = normalized[..host_end].parse().ok()?;
    let host = authority.host().to_ascii_lowercase();
    if !matches!(host.as_str(), "localhost" | "127.0.0.1" | "[::1]")
        || authority.as_str().contains('@')
    {
        return None;
    }
    let port = authority.port_u16();
    let origin = match (scheme.as_str(), port) {
        ("http", Some(80)) | ("https", Some(443)) | (_, None) => format!("{scheme}://{host}"),
        (_, Some(port)) => format!("{scheme}://{host}:{port}"),
    };
    let tail = &rest[host_end..];
    if tail.contains(['\r', '\n', '\t']) {
        return None;
    }
    let tail = if tail.starts_with('/') {
        tail.to_owned()
    } else {
        format!("/{tail}")
    };
    Some((origin, tail))
}

fn now_ms() -> i64 {
    (OffsetDateTime::now_utc().unix_timestamp_nanos() / 1_000_000) as i64
}
fn epoch(credentials: &Option<Credentials>) -> &str {
    credentials
        .as_ref()
        .map_or("none", |value| value.password_changed_at.as_str())
}

fn equal(a: &str, b: &str) -> bool {
    Sha256::digest(a).ct_eq(&Sha256::digest(b)).into()
}

fn verify(password: &str, stored: &str) -> bool {
    fn derive(password: &str, stored: &str) -> Option<bool> {
        let ["scrypt", n, r, p, salt, expected]: [&str; 6] =
            stored.split(':').collect::<Vec<_>>().try_into().ok()?
        else {
            return None;
        };
        let (n, r, p) = (
            n.parse::<u64>().ok()?,
            r.parse::<u32>().ok()?,
            p.parse::<u32>().ok()?,
        );
        let cost = n.checked_mul(r.into())?.checked_mul(p.into())?;
        if n <= 1 || !n.is_power_of_two() || cost > 1 << 30 {
            return None;
        }
        let salt = STANDARD.decode(salt).ok()?;
        let expected = STANDARD.decode(expected).ok()?;
        if salt.is_empty() || expected.is_empty() {
            return None;
        }
        // The low-level scrypt API takes its output size from the destination buffer.
        let params = Params::new(n.trailing_zeros() as u8, r, p, 32).ok()?;
        let mut actual = vec![0; expected.len()];
        scrypt(password.as_bytes(), &salt, &params, &mut actual).ok()?;
        Some(actual.ct_eq(&expected).into())
    }
    derive(password, stored).unwrap_or(false)
}

fn random_id() -> io::Result<String> {
    let mut bytes = [0; 32];
    getrandom::fill(&mut bytes).map_err(|e| io::Error::other(e.to_string()))?;
    Ok(URL_SAFE_NO_PAD.encode(bytes))
}

fn read_file(path: &Path, max: u64, private: bool) -> io::Result<Option<Vec<u8>>> {
    let flags = OFlag::O_NOFOLLOW | OFlag::O_NONBLOCK;
    let file = match OpenOptions::new()
        .read(true)
        .custom_flags(flags.bits())
        .open(path)
    {
        Ok(file) => file,
        Err(error)
            if error.kind() == io::ErrorKind::NotFound
                || error.raw_os_error() == Some(Errno::ELOOP as i32) =>
        {
            return Ok(None);
        }
        Err(error) => return Err(error),
    };
    let Ok(info) = file.metadata() else {
        return Ok(None);
    };
    if !info.is_file()
        || info.len() > max
        || (private && (info.mode() & 0o077 != 0 || info.uid() != getuid().as_raw()))
    {
        return Ok(None);
    }
    let mut data = Vec::new();
    if file.take(max + 1).read_to_end(&mut data).is_err() || data.len() as u64 > max {
        return Ok(None);
    }
    Ok(Some(data))
}

fn load_sessions(path: &Path) -> io::Result<Vec<Session>> {
    let Some(data) = read_file(path, 1024 * 1024, true)? else {
        return Ok(Vec::new());
    };
    let Ok(value) = serde_json::from_slice::<serde_json::Value>(&data) else {
        return Ok(Vec::new());
    };
    if value["version"] != 1 {
        return Ok(Vec::new());
    }
    let sessions = value["sessions"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|s| serde_json::from_value::<Session>(s.clone()).ok())
        .filter(|s| !s.id.is_empty() && !s.pwd_epoch.is_empty())
        .map(|mut s| {
            if s.client != "cli" {
                s.client.clear();
            }
            s
        })
        .collect();
    Ok(sessions)
}

fn read_credentials(path: &Path) -> io::Result<Option<Credentials>> {
    let data = read_file(path, 64 * 1024, true)?;
    Ok(data
        .and_then(|bytes| serde_json::from_slice::<Credentials>(&bytes).ok())
        .filter(|value| {
            value.version == 1
                && !value.username.is_empty()
                && !value.password_changed_at.is_empty()
                && !value.password_hash.is_empty()
        }))
}

fn save_credentials(path: &Path, credentials: &Credentials) -> io::Result<()> {
    atomic_write(path, &serde_json::to_vec_pretty(credentials)?)
}

fn initial_password() -> io::Result<String> {
    const ALPHABET: &[u8] = b"ABCDEFGHJKLMNPQRSTUVWXYZabcdefghijkmnopqrstuvwxyz23456789";
    const LIMIT: usize = 256 / ALPHABET.len() * ALPHABET.len();
    let mut password = String::with_capacity(16);
    while password.len() < 16 {
        let mut entropy = [0; 32];
        getrandom::fill(&mut entropy).map_err(|err| io::Error::other(err.to_string()))?;
        let remaining = 16 - password.len();
        password.extend(
            entropy
                .into_iter()
                .map(usize::from)
                .filter(|&byte| byte < LIMIT)
                .take(remaining)
                .map(|byte| ALPHABET[byte % ALPHABET.len()] as char),
        );
    }
    Ok(password)
}
