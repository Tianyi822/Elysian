use super::keys::{Directory, login_shell};
use crate::{
    accounts::{Passwd, getent, records},
    json_number::display,
    maintenance::Permit,
};
use serde::Serialize;
use serde_json::{Value, json};
use std::{
    collections::{HashMap, HashSet},
    future::Future,
    io,
    path::Path,
    process::Stdio,
    sync::{Arc, Mutex},
    time::Duration,
};
use time::OffsetDateTime;
use tokio::{io::AsyncWriteExt, process::Command, sync::RwLock, time::timeout};
use tokio_util::task::TaskTracker;

const MIN_UID: u32 = 1000;
const MAX_UID: u32 = 60000;
const BASH: &str = "/bin/bash";
const NO_LOGIN: &str = "/sbin/nologin";
const SYSTEM_PATH: &str = "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin";
const COMMAND_TIMEOUT: Duration = Duration::from_secs(30);

#[derive(Debug)]
pub(crate) enum Error {
    Invalid(String),
    Failed(String),
}

impl From<io::Error> for Error {
    fn from(error: io::Error) -> Self {
        Self::Failed(error.to_string())
    }
}

impl Error {
    fn invalid(message: impl Into<String>) -> Self {
        Self::Invalid(message.into())
    }

    fn failed(message: impl Into<String>) -> Self {
        Self::Failed(message.into())
    }
}

type Result<T> = std::result::Result<T, Error>;

#[derive(Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
enum Login {
    Password,
    Key,
    PasswordOrKey,
    None,
}

impl Login {
    fn password(self) -> bool {
        matches!(self, Self::Password | Self::PasswordOrKey)
    }

    fn shell(self) -> &'static str {
        if self == Self::None { NO_LOGIN } else { BASH }
    }
}

pub(crate) struct Input {
    method: Login,
    disabled: bool,
    admin: bool,
    note: Option<String>,
    password: Option<String>,
}

impl Input {
    pub(crate) fn read(body: &Value) -> Result<Self> {
        if body.is_null() {
            return Err(Error::failed(
                "Cannot destructure property 'loginMethod' of 'null' as it is null.",
            ));
        }
        let method = match body["loginMethod"].as_str() {
            Some("password") => Login::Password,
            Some("key") => Login::Key,
            Some("password-or-key") => Login::PasswordOrKey,
            Some("none") => Login::None,
            _ => {
                return Err(Error::invalid(format!(
                    "无效的登录方式：{}",
                    display(body.get("loginMethod"))
                )));
            }
        };
        let disabled = match body["status"].as_str() {
            Some("active") => false,
            Some("disabled") => true,
            _ => {
                return Err(Error::invalid(format!(
                    "无效的账号状态：{}",
                    display(body.get("status"))
                )));
            }
        };
        let Some(admin) = body["isAdmin"].as_bool() else {
            return Err(Error::invalid("管理员归属需为布尔值"));
        };
        let note = match body.get("note") {
            Some(Value::Null) => None,
            Some(Value::String(note)) => Some(note.to_owned()),
            _ => return Err(Error::invalid("备注需为字符串或 null")),
        };
        let password = match body.get("password") {
            None | Some(Value::Null) => None,
            Some(Value::String(password)) if password.is_empty() => None,
            Some(Value::String(password)) => Some(password.to_owned()),
            _ => return Err(Error::invalid("密码需为字符串")),
        };
        Ok(Self {
            method,
            disabled,
            admin,
            note,
            password,
        })
    }

    fn validate(&self, create: bool) -> Result<()> {
        if let Some(note) = &self.note {
            if controls(note) {
                return Err(Error::invalid("备注不能包含换行或控制字符"));
            }
            if note.contains(',') {
                return Err(Error::invalid("备注不能包含逗号（GECOS 里逗号用于分字段）"));
            }
        }
        if let Some(password) = &self.password {
            if !self.method.password() {
                return Err(Error::invalid("登录方式不含密码时不能设置密码"));
            }
            validate_password(password)?;
        } else if create && self.method.password() {
            return Err(Error::invalid("登录方式含密码时必须填写初始密码"));
        }
        Ok(())
    }
}

pub(crate) fn create_name(body: &Value) -> Result<String> {
    if body.is_null() {
        return Err(Error::failed(
            "Cannot read properties of null (reading 'name')",
        ));
    }
    body["name"]
        .as_str()
        .filter(|name| !name.is_empty())
        .map(str::to_owned)
        .ok_or_else(|| Error::invalid("用户名请求体无效"))
}

fn valid_name(name: &str) -> bool {
    let mut bytes = name.bytes();
    name.len() <= 32
        && bytes
            .next()
            .is_some_and(|byte| byte.is_ascii_lowercase() || byte == b'_')
        && bytes.all(|byte| {
            byte.is_ascii_lowercase() || byte.is_ascii_digit() || matches!(byte, b'_' | b'-')
        })
}

pub(super) fn controls(text: &str) -> bool {
    text.chars()
        .any(|ch| matches!(ch, '\0'..='\u{1f}' | '\u{7f}' | '\u{2028}' | '\u{2029}'))
}

fn validate_password(password: &str) -> Result<()> {
    password_strength(password).map(|_| ())
}

pub(super) fn password_strength(password: &str) -> Result<&'static str> {
    if controls(password) {
        return Err(Error::invalid("密码不能包含换行或控制字符"));
    }
    let (mut count, mut mask) = (0, 0u8);
    for ch in password.chars() {
        count += 1;
        mask |= match ch {
            'a'..='z' => 1,
            'A'..='Z' => 2,
            '0'..='9' => 4,
            _ => 8,
        };
    }
    if count < 8 || mask.count_ones() < 2 {
        return Err(Error::invalid(
            "密码强度不足：判定为弱密码，请加长密码并混合大小写字母、数字与符号",
        ));
    }
    Ok(if count >= 12 && mask.count_ones() >= 3 {
        "strong"
    } else {
        "medium"
    })
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct UserView {
    id: String,
    name: String,
    is_admin: bool,
    login_method: Login,
    status: &'static str,
    note: Option<String>,
    created_at: Option<()>,
}

#[derive(Clone, Copy)]
struct Shadow<'a> {
    hash: &'a str,
    expiry: Option<i64>,
}

impl Shadow<'_> {
    fn usable(self) -> bool {
        !self.hash.is_empty() && self.hash != "*" && !self.hash.starts_with('!')
    }

    fn has_hash(self) -> bool {
        Self {
            hash: self.hash.trim_start_matches('!'),
            ..self
        }
        .usable()
    }

    fn disabled(self, day: i64) -> bool {
        self.expiry.is_some_and(|expiry| expiry <= day)
    }
}

fn shadow_records(text: &str) -> impl Iterator<Item = (&str, Shadow<'_>)> {
    text.lines().filter_map(|line| {
        let mut fields = line.trim().split(':');
        let name = fields.next().filter(|name| !name.is_empty())?;
        let hash = fields.next()?;
        let expiry = fields.nth(5)?.parse().ok().filter(|day| *day >= 0);
        Some((name, Shadow { hash, expiry }))
    })
}

fn sudo_members(text: &str) -> HashSet<&str> {
    text.lines()
        .filter_map(|line| line.trim().split(':').nth(3))
        .flat_map(|members| members.split(',').map(str::trim))
        .filter(|user| !user.is_empty())
        .collect()
}

fn note(text: &str) -> Option<&str> {
    let text = text.trim();
    (!text.is_empty()).then_some(text)
}

fn today() -> i64 {
    OffsetDateTime::now_utc().unix_timestamp().div_euclid(86400)
}

async fn user_view(
    entry: &Passwd<'_>,
    shadow: Option<Shadow<'_>>,
    admin: bool,
    day: i64,
) -> UserView {
    let login_method = if !login_shell(entry.shell) {
        Login::None
    } else {
        let uid = entry.uid;
        let home = entry.home.to_owned();
        let keys = tokio::task::spawn_blocking(move || {
            Directory::for_account(Path::new(&home), uid)
                .ok()
                .flatten()
                .is_some_and(|dir| dir.has_keys().unwrap_or(false))
        })
        .await
        .unwrap_or(false);
        match (shadow.is_some_and(Shadow::usable), keys) {
            (true, true) => Login::PasswordOrKey,
            (true, false) => Login::Password,
            (false, true) => Login::Key,
            (false, false) => Login::None,
        }
    };
    UserView {
        id: entry.name.to_owned(),
        name: entry.name.to_owned(),
        is_admin: admin,
        login_method,
        status: if shadow.is_some_and(|shadow| shadow.disabled(day)) {
            "disabled"
        } else {
            "active"
        },
        note: note(entry.gecos).map(str::to_owned),
        created_at: None,
    }
}

pub(crate) enum Change {
    Create(String, Input),
    Update(String, Input),
    Remove(String),
}

#[derive(Clone, Default)]
pub(crate) struct Users {
    inner: Arc<Inner>,
}

#[derive(Default)]
struct Inner {
    state: RwLock<()>,
    tasks: TaskTracker,
    admission: Mutex<()>,
}

impl Users {
    pub(crate) async fn close(&self) {
        {
            let _admission = self.inner.admission.lock().unwrap();
            self.inner.tasks.close();
        }
        self.inner.tasks.wait().await;
    }

    pub(crate) async fn list(&self) -> Result<Vec<UserView>> {
        let _read = self.inner.state.read().await;
        let (entries, shadows, group) = tokio::try_join!(
            lookup(&["passwd"]),
            lookup(&["shadow"]),
            lookup(&["group", "sudo"])
        )?;
        let shadows: HashMap<_, _> = shadow_records(&shadows).collect();
        let members = sudo_members(&group);
        let day = today();
        let mut rows = Vec::new();
        for entry in records(&entries).filter(|row| manageable(row.uid) && row.name != "root") {
            rows.push(
                user_view(
                    &entry,
                    shadows.get(entry.name).copied(),
                    members.contains(entry.name),
                    day,
                )
                .await,
            );
        }
        rows.sort_by(|a, b| a.name.cmp(&b.name));
        Ok(rows)
    }

    pub(crate) async fn agent_list(&self) -> Result<Value> {
        let mut rows = self.list().await?;
        let truncated = rows.len() > 200;
        rows.truncate(200);
        for row in &mut rows {
            row.note = None;
        }
        Ok(json!({"users": rows, "truncated": truncated}))
    }

    pub(crate) async fn change(&self, action: Change, permit: Option<Permit>) -> Result<Value> {
        self.serialize(permit, async move {
            match action {
                Change::Create(name, input) => Ok(json!({"user": create(&name, &input).await?})),
                Change::Update(name, input) => Ok(json!({"user": update(&name, &input).await?})),
                Change::Remove(name) => {
                    remove(&name).await?;
                    Ok(json!({"ok": true}))
                }
            }
        })
        .await
    }

    pub(super) async fn read(&self) -> tokio::sync::RwLockReadGuard<'_, ()> {
        self.inner.state.read().await
    }

    pub(super) async fn serialize<T: Send + 'static>(
        &self,
        permit: Option<Permit>,
        work: impl Future<Output = Result<T>> + Send + 'static,
    ) -> Result<T> {
        let service = self.clone();
        let task = {
            let _admission = self.inner.admission.lock().unwrap();
            if self.inner.tasks.is_closed() {
                return Err(Error::failed("系统账号管理正在停止"));
            }
            self.inner.tasks.spawn(async move {
                let _permit = permit;
                let _write = service.inner.state.write().await;
                work.await
            })
        };
        task.await
            .map_err(|_| Error::failed("系统账号任务异常退出，请重新同步账号清单"))?
    }
}

async fn create(name: &str, input: &Input) -> Result<UserView> {
    if !valid_name(name) {
        return Err(Error::invalid(
            "用户名只能用小写字母、数字、下划线与连字符，且由字母或下划线开头",
        ));
    }
    if records(&lookup(&["passwd", name]).await?).any(|entry| entry.name == name) {
        return Err(Error::invalid(format!("用户名已存在：{name}")));
    }
    input.validate(true)?;
    if input.admin && lookup(&["group", "sudo"]).await?.is_empty() {
        return Err(Error::failed("未找到系统管理员组 sudo"));
    }
    let mut args = vec!["-m", "-s", input.method.shell()];
    if input.password.is_none() {
        args.extend(["-p", "*"]);
    }
    if let Some(note) = input.note.as_deref().filter(|note| !note.is_empty()) {
        args.extend(["-c", note]);
    }
    args.extend(["--", name]);
    write_command("useradd", &args).await?;

    let passwd = lookup(&["passwd", name]).await?;
    let entry = target(&passwd, name)?;
    if input.method == Login::Password {
        remove_keys(&entry, false).await?;
    }
    if input.admin {
        write_command("gpasswd", &["-a", name, "sudo"]).await?;
    }
    if let Some(password) = input.password.as_deref() {
        set_password(name, password).await?;
    }
    if input.disabled {
        usermod(&["-e", "1", "-L"], name).await?;
    }
    verify(name, input).await
}

async fn update(name: &str, input: &Input) -> Result<UserView> {
    let passwd = lookup(&["passwd", name]).await?;
    let entry = target(&passwd, name)?;
    input.validate(false)?;
    let shadow_query = ["shadow", name];
    let (shadow, group) = tokio::try_join!(lookup(&shadow_query), lookup(&["group", "sudo"]))?;
    let shadow = shadow_records(&shadow).find_map(|(user, row)| (user == name).then_some(row));
    let members = sudo_members(&group);
    let current_admin = members.contains(name);
    if !input.admin {
        protect_last(name, &members, "降级")?;
    } else if !current_admin && group.is_empty() {
        return Err(Error::failed("未找到系统管理员组 sudo"));
    }
    if input.method.password() && input.password.is_none() && !shadow.is_some_and(Shadow::usable) {
        return Err(Error::invalid(
            "当前未设置可用密码，请填写新密码后再启用密码登录",
        ));
    }
    let dir = if input.method == Login::Password {
        key_dir(&entry).await?
    } else {
        None
    };
    if note(entry.gecos) != input.note.as_deref() {
        usermod(&["-c", input.note.as_deref().unwrap_or("")], name).await?;
    }
    if input.admin != current_admin {
        write_command(
            "gpasswd",
            &[if input.admin { "-a" } else { "-d" }, name, "sudo"],
        )
        .await?;
    }
    if let Some(password) = &input.password {
        set_password(name, password).await?;
    }
    if !input.method.password() && shadow.is_some_and(Shadow::has_hash) {
        usermod(&["-p", "*"], name).await?;
    }
    if entry.shell != input.method.shell() {
        usermod(&["-s", input.method.shell()], name).await?;
    }
    if let Some(dir) = dir {
        unlink_keys(dir, false).await?;
    }
    if input.disabled {
        usermod(&["-e", "1", "-L"], name).await?;
    } else if shadow.is_some_and(|shadow| shadow.disabled(today())) {
        usermod(&["-e", ""], name).await?;
    }
    verify(name, input).await
}

async fn remove(name: &str) -> Result<()> {
    let passwd = lookup(&["passwd", name]).await?;
    let entry = target(&passwd, name)?;
    let group = lookup(&["group", "sudo"]).await?;
    protect_last(name, &sudo_members(&group), "删除")?;
    let dir = key_dir(&entry).await?;
    write_command("userdel", &["--", name]).await?;
    if records(&lookup(&["passwd", name]).await?).any(|entry| entry.name == name) {
        return Err(Error::failed(format!(
            "删除未生效：系统里仍存在账号 {name}"
        )));
    }
    if let Some(dir) = dir {
        unlink_keys(dir, true).await?;
    }
    Ok(())
}

async fn verify(name: &str, input: &Input) -> Result<UserView> {
    let passwd_query = ["passwd", name];
    let shadow_query = ["shadow", name];
    let (passwd, shadow, group) = tokio::try_join!(
        lookup(&passwd_query),
        lookup(&shadow_query),
        lookup(&["group", "sudo"])
    )?;
    let entry = target(&passwd, name)
        .map_err(|_| Error::failed(format!("写入后未找到系统账号：{name}")))?;
    let shadow = shadow_records(&shadow).find_map(|(user, row)| (user == name).then_some(row));
    let admin = sudo_members(&group).contains(name);
    let day = today();
    let view = user_view(&entry, shadow, admin, day).await;
    let password_confirmed = match (input.method.password(), input.disabled) {
        (true, true) => shadow.is_some_and(|row| row.has_hash() && !row.usable()),
        (true, false) => shadow.is_some_and(Shadow::usable),
        (false, _) => !shadow.is_some_and(Shadow::has_hash),
    };
    if admin != input.admin
        || (view.status == "disabled") != input.disabled
        || entry.shell != input.method.shell()
        || note(entry.gecos) != input.note.as_deref().and_then(note)
        || !password_confirmed
        || (input.method == Login::Password
            && matches!(view.login_method, Login::Key | Login::PasswordOrKey))
    {
        return Err(Error::failed(format!(
            "账号 {name} 的写入结果未确认，请从系统同步后重试"
        )));
    }
    Ok(view)
}

fn manageable(uid: u32) -> bool {
    (MIN_UID..=MAX_UID).contains(&uid)
}

fn target<'a>(raw: &'a str, name: &str) -> Result<Passwd<'a>> {
    let row = records(raw)
        .find(|row| row.name == name)
        .ok_or_else(|| Error::invalid(format!("未找到系统账号：{name}")))?;
    if row.name == "root" || !manageable(row.uid) {
        return Err(Error::invalid(format!(
            "拒绝操作系统账号：{name}（仅管理 uid {MIN_UID}-{MAX_UID} 的账号）"
        )));
    }
    Ok(row)
}

fn protect_last(name: &str, sudo: &HashSet<&str>, action: &str) -> Result<()> {
    if sudo.len() == 1 && sudo.contains(name) {
        return Err(Error::invalid(format!(
            "拒绝{action} {name}：它是 sudo 组最后一个成员，操作后容器内将没有任何可提权账号"
        )));
    }
    Ok(())
}

async fn key_dir(entry: &Passwd<'_>) -> Result<Option<Directory>> {
    let uid = entry.uid;
    let home = entry.home.to_owned();
    tokio::task::spawn_blocking(move || Directory::for_account(Path::new(&home), uid))
        .await
        .map_err(|_| Error::failed("读取账号 SSH 目录失败"))?
        .map_err(|error| Error::failed(format!("无法读取账号 SSH 目录：{error}")))
}

async fn unlink_keys(dir: Directory, include_backup: bool) -> Result<()> {
    tokio::task::spawn_blocking(move || dir.remove_keys(include_backup))
        .await
        .map_err(|_| Error::failed("清理账号授权密钥异常退出"))?
        .map_err(|error| Error::failed(format!("清理账号授权密钥失败：{error}")))
}

async fn remove_keys(entry: &Passwd<'_>, include_backup: bool) -> Result<()> {
    if let Some(dir) = key_dir(entry).await? {
        unlink_keys(dir, include_backup).await?;
    }
    Ok(())
}

async fn lookup(args: &[&str]) -> Result<String> {
    getent(args).await.map_err(|error| {
        Error::failed(format!(
            "getent 执行失败（getent {}）：{error}",
            args.join(" ")
        ))
    })
}

fn command(binary: &str) -> Command {
    let mut command = Command::new(binary);
    command
        .env_clear()
        .env("PATH", SYSTEM_PATH)
        .env("LANG", "C.UTF-8")
        .env("HOME", "/root")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .kill_on_drop(true);
    command
}

async fn write_command(binary: &str, args: &[&str]) -> Result<()> {
    let output = timeout(
        COMMAND_TIMEOUT,
        command(binary).args(args).stderr(Stdio::piped()).output(),
    )
    .await
    .map_err(|_| Error::failed(format!("{binary} 执行超时，请从系统同步后重试")))?
    .map_err(|error| Error::failed(format!("{binary} 执行失败：{error}")))?;
    if output.status.success() {
        return Ok(());
    }
    let stderr = String::from_utf8_lossy(&output.stderr);
    let brief: String = stderr
        .trim()
        .chars()
        .filter(|ch| !ch.is_control())
        .take(512)
        .collect();
    Err(Error::failed(format!(
        "{binary} 执行失败（{binary} {}）：{brief}",
        args.join(" ")
    )))
}

async fn usermod(args: &[&str], name: &str) -> Result<()> {
    let mut flags = Vec::from(args);
    flags.extend(["--", name]);
    write_command("usermod", &flags).await
}

async fn set_password(name: &str, password: &str) -> Result<()> {
    if name.contains(':') || controls(name) || controls(password) {
        return Err(Error::invalid("密码不能包含换行或控制字符"));
    }
    let operation = async {
        let mut child = command("chpasswd")
            .stdin(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()?;
        if let Some(mut pipe) = child.stdin.take() {
            pipe.write_all(name.as_bytes()).await?;
            pipe.write_all(b":").await?;
            pipe.write_all(password.as_bytes()).await?;
            pipe.write_all(b"\n").await?;
            pipe.shutdown().await?;
        }
        let exit = child.wait().await?;
        if exit.success() {
            Ok(())
        } else {
            Err(io::Error::other(exit.to_string()))
        }
    };
    timeout(COMMAND_TIMEOUT, operation)
        .await
        .map_err(|_| Error::failed("chpasswd 执行超时，请从系统同步后重试"))?
        .map_err(|error| Error::failed(format!("chpasswd 执行失败：{error}")))
}
