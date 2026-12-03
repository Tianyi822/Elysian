use super::{
    forward::{self, Forward},
    host::{self, Host, Linux},
    kernel::{Action, Kernel},
    rules::{self, Kind, Rule, Toggles},
    scan::{self, Config as ScanConfig, Family, ScanChange},
};
use crate::maintenance::Permit;
use axum::http::StatusCode;
use rusqlite::{Connection, OptionalExtension, params};
use serde_json::{Value, json};
use std::{
    collections::{HashMap, HashSet},
    io,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};
use time::{OffsetDateTime, macros::format_description};
use tokio_util::{sync::CancellationToken, task::TaskTracker};

mod agent;
pub(crate) use agent::AgentMutation;

const IP_FORWARD: &str = "/proc/sys/net/ipv4/ip_forward";
const MAX_USER_RULES: usize = 200;
const MAX_FORWARD_RULES: usize = 32;
const FILES: [&str; 2] = [host::BEFORE, host::BEFORE_V6];

#[derive(Debug)]
pub(crate) struct Error {
    pub(crate) status: StatusCode,
    pub(crate) message: String,
}

impl Error {
    pub(super) fn invalid(message: impl Into<String>) -> Self {
        Self {
            status: StatusCode::BAD_REQUEST,
            message: message.into(),
        }
    }

    fn conflict(message: String) -> Self {
        Self {
            status: StatusCode::CONFLICT,
            message,
        }
    }

    pub(super) fn system(message: impl Into<String>) -> Self {
        Self {
            status: StatusCode::INTERNAL_SERVER_ERROR,
            message: message.into(),
        }
    }
}

impl From<io::Error> for Error {
    fn from(error: io::Error) -> Self {
        Self::system(error.to_string())
    }
}

pub(crate) enum Mutation {
    Toggles(Value),
    Upsert(Kind, Option<String>, Value),
    Delete(Kind, String),
    Scan(ScanChange),
    Sync,
}

#[derive(serde::Serialize)]
pub(crate) struct SshPortSync {
    state: &'static str,
    port: u16,
    detail: Option<&'static str>,
}

#[derive(serde::Serialize)]
pub(crate) struct PortOpening {
    state: &'static str,
    port: u16,
    detail: Option<String>,
}

impl PortOpening {
    pub(crate) fn unavailable(port: u16) -> Self {
        Self {
            state: "skipped",
            port,
            detail: Some("防火墙片不可用，端口未自动开放".into()),
        }
    }

    pub(crate) fn failed(port: u16, detail: impl Into<String>) -> Self {
        Self {
            state: "failed",
            port,
            detail: Some(detail.into()),
        }
    }
}

#[derive(Clone)]
pub(crate) struct Service {
    inner: Arc<Inner>,
}

struct Inner {
    ports: [u16; 3],
    host_mode: bool,
    backup: PathBuf,
    times: Mutex<Times>,
    scan_seen: Mutex<HashMap<String, String>>,
    tasks: TaskTracker,
}

impl Service {
    pub(crate) fn open(
        root: &Path,
        frontend: u16,
        backend: u16,
        entry: u16,
        host_mode: bool,
    ) -> Self {
        Self {
            inner: Arc::new(Inner {
                ports: [frontend, backend, entry],
                host_mode,
                backup: root.join("backups"),
                times: Mutex::new(Times::open(root)),
                scan_seen: Mutex::default(),
                tasks: TaskTracker::new(),
            }),
        }
    }

    pub(crate) async fn restore(&self) -> Result<(), Error> {
        let host = Linux;
        let _lock = host::lock(host::LOCK, &CancellationToken::new()).await?;
        if host::setting(&host.read(host::CONF).await?, "ENABLED") != "yes" {
            return Ok(());
        }
        if !matches!(self.ensure_entry(&host).await, Ok(true)) {
            if self.enable(&host).await.is_err() {
                for path in FILES {
                    let backup = self.backup_path(path);
                    match host
                        .read(
                            backup
                                .to_str()
                                .ok_or_else(|| Error::system("防火墙备份路径无效"))?,
                        )
                        .await
                    {
                        Ok(content) => host.write(Path::new(path), &content).await?,
                        Err(error) if error.kind() == io::ErrorKind::NotFound => (),
                        Err(error) => return Err(error.into()),
                    }
                }
                self.enable(&host).await?;
            }
            self.verify_entry(&host).await?;
        }
        let before = host.read(host::BEFORE).await?;
        let forwards = forward::read(&before);
        self.apply_nat(&host, &forwards).await?;
        if let Some(scan) = ScanConfig::read(&before) {
            let ipv6 = host::setting(&host.read(host::DEFAULT).await?, "IPV6") != "no";
            Self::verify_scan(&host, ipv6, Some(&scan)).await?;
        }
        self.sync_docker().await
    }

    pub(crate) async fn close(&self) {
        self.inner.tasks.close();
        self.inner.tasks.wait().await;
    }

    pub(crate) async fn ensure_public_tcp(&self, port: u16, note: &str) -> PortOpening {
        if port == self.inner.ports[1] {
            return PortOpening::failed(port, "面板后端端口不能对外开放");
        }
        let host = Linux;
        let _lock = match host::lock(host::LOCK, &CancellationToken::new()).await {
            Ok(lock) => lock,
            Err(error) => return PortOpening::failed(port, error.to_string()),
        };
        match self.finish(ensure_tcp_rule(&host, port, note).await).await {
            Ok(result) => result,
            Err(error) => PortOpening::failed(port, error.message),
        }
    }

    pub(crate) async fn ensure_ssh_port(&self, port: u16) -> Result<SshPortSync, Error> {
        if port == self.inner.ports[1] {
            return Err(Error::invalid("面板后端端口不能对外开放"));
        }
        let host = Linux;
        let _lock = host::lock(host::LOCK, &CancellationToken::new()).await?;
        let status = ufw(&host, &["status", "verbose"]).await?;
        if !status
            .lines()
            .any(|line| matches!(line.trim(), "Status: active" | "Status: inactive"))
        {
            return Err(Error::system("无法确认防火墙启用状态"));
        }
        let skipped = |detail| SshPortSync {
            port,
            state: "skipped",
            detail: Some(detail),
        };
        if !rules::active(&status)? {
            return Ok(skipped("防火墙未启用，启用前请确认 SSH 端口已放行"));
        }
        let rules = read_rules(&host).await?;
        if rules.iter().any(|rule| {
            !rule.outbound
                && matches!(rule.action.as_str(), "deny" | "reject")
                && rule
                    .port
                    .as_ref()
                    .is_some_and(|(range, protocol)| protocol == "tcp" && range.contains(port))
        }) {
            return Err(Error::invalid(format!(
                "端口 {port} 存在入站拒绝规则，请先到防火墙页处理"
            )));
        }
        let existing = rules.iter().any(|rule| {
            !rule.outbound
                && rule.source == "any"
                && matches!(rule.action.as_str(), "allow" | "limit")
                && rule.port.as_ref().is_some_and(|(range, protocol)| {
                    protocol == "tcp" && range.start == port && range.end.is_none()
                })
        });
        if !existing {
            if rules
                .iter()
                .filter(|rule| rule.kind() == Kind::Port)
                .count()
                >= MAX_USER_RULES
            {
                return Err(Error::invalid("防火墙端口规则已达上限"));
            }
            ufw(
                &host,
                &[
                    "allow",
                    &format!("{port}/tcp"),
                    "comment",
                    "SSH 端口联动放行",
                ],
            )
            .await?;
        }
        let after = ufw(&host, &["status", "verbose"]).await?;
        let ipv6 = host::setting(&host.read(host::DEFAULT).await?, "IPV6") != "no";
        if !rules::active(&after)? || !rules::ssh_allowed(&after, port, ipv6) {
            return Err(Error::system(
                "SSH 端口放行复核失败：缺少 IPv4 或已启用的 IPv6 入站规则",
            ));
        }
        if existing {
            return Ok(skipped("防火墙已有该端口的入站放行规则"));
        }
        Ok(SshPortSync {
            port,
            state: "opened",
            detail: None,
        })
    }

    pub(crate) async fn list(&self, kind: Kind) -> Result<Value, Error> {
        let state = State::read(&Linux).await?;
        let times = self.inner.times.lock().unwrap();
        if kind == Kind::Forward {
            let rows: Vec<_> = state
                .forwards
                .iter()
                .map(|rule| rule.row(times.get(&rule.key()).as_deref()))
                .collect();
            return Ok(json!({"rules": rows}));
        }
        let rows = state.rows(kind, &times);
        if kind == Kind::Port {
            return Ok(json!({"toggles": state.toggles, "rules": rows}));
        }
        Ok(json!({"rules": rows}))
    }

    pub(crate) async fn agent_snapshot(&self) -> Result<Value, Error> {
        let state = State::read(&Linux).await?;
        let times = self.inner.times.lock().unwrap();
        Ok(state.agent_snapshot(&times))
    }

    pub(crate) async fn scan_status(&self) -> Result<Value, Error> {
        let _lock = host::lock(host::LOCK, &CancellationToken::new()).await?;
        self.read_scan(&Linux).await
    }

    pub(crate) async fn mutate(
        &self,
        mutation: Mutation,
        permit: Option<Permit>,
    ) -> Result<Value, Error> {
        let service = self.clone();
        self.inner
            .tasks
            .spawn(async move {
                let _permit = permit;
                let _lock = host::lock(host::LOCK, &CancellationToken::new()).await?;
                service.change(&Linux, mutation).await
            })
            .await
            .map_err(|error| Error::system(error.to_string()))?
    }

    async fn change(&self, host: &impl Host, mutation: Mutation) -> Result<Value, Error> {
        let result = match mutation {
            Mutation::Toggles(body) => self.set_toggles(host, body).await,
            Mutation::Upsert(Kind::Forward, id, body) => {
                self.change_forward(host, id, Some(body)).await
            }
            Mutation::Delete(Kind::Forward, id) => self.change_forward(host, Some(id), None).await,
            Mutation::Upsert(kind, id, body) => self.change_rule(host, kind, id, Some(body)).await,
            Mutation::Delete(kind, id) => self.change_rule(host, kind, Some(id), None).await,
            Mutation::Scan(change) => {
                self.finish(self.change_scan(host, change).await).await?;
                return self.read_scan(host).await;
            }
            Mutation::Sync => {
                let state = State::read(host).await?;
                let times = self.inner.times.lock().unwrap();
                Ok(json!({"total": state.rows(Kind::Port, &times).len() +
                    state.rows(Kind::Ip, &times).len() + state.forwards.len()}))
            }
        };
        self.finish(result).await
    }

    async fn finish<T>(&self, result: Result<T, Error>) -> Result<T, Error> {
        if result
            .as_ref()
            .is_err_and(|error| error.status != StatusCode::INTERNAL_SERVER_ERROR)
        {
            return result;
        }
        match (result, self.sync_docker().await) {
            (result, Ok(())) => result,
            (Ok(_), Err(error)) => Err(error),
            (Err(failure), Err(error)) => Err(Error::system(format!(
                "{}；{}",
                failure.message, error.message
            ))),
        }
    }

    async fn sync_docker(&self) -> Result<(), Error> {
        if self.inner.host_mode && super::installed()? {
            Kernel::new(super::ipv6_available())
                .reconcile(&Linux, Action::Sync)
                .await
                .map_err(|error| {
                    Error::system(format!(
                        "Docker 防火墙同步未确认，请同步规则后重试：{error}"
                    ))
                })?;
        }
        Ok(())
    }

    async fn change_rule(
        &self,
        host: &impl Host,
        kind: Kind,
        id: Option<String>,
        body: Option<Value>,
    ) -> Result<Value, Error> {
        let [frontend, backend, entry] = self.inner.ports;
        let next = body
            .as_ref()
            .map(|body| Rule::input(kind, body, frontend, backend, entry))
            .transpose()?;
        let key = id
            .as_ref()
            .map(|id| Rule::parse_id(kind, id).ok_or_else(|| invalid_id(kind, id)))
            .transpose()?;
        let rules = read_rules(host).await?;
        let old = key
            .as_ref()
            .map(|key| {
                rules
                    .iter()
                    .find(|rule| rule.key() == *key)
                    .ok_or_else(|| missing(kind, id.as_deref().unwrap_or_default()))
            })
            .transpose()?;
        if old.is_some_and(|old| old.is_entry(entry)) {
            let action = if next.is_some() { "变更" } else { "删除" };
            return Err(Error::system(format!(
                "面板端口规则不允许{action}：它是保证工作台可访问的保底规则"
            )));
        }
        if let Some(next) = &next {
            if rules
                .iter()
                .any(|rule| Some(rule) != old && rule.conflicts(next))
            {
                return Err(Error::conflict(match &next.port {
                    Some((range, proto)) => format!(
                        "端口规则已存在：{proto} {}（IPv4 与 IPv6 由同一条规则覆盖，不能按地址族重复添加）",
                        range.start
                    ),
                    None => format!("IP 规则已存在：{}", next.source),
                }));
            }
            if old.is_none()
                && rules.iter().filter(|rule| rule.kind() == kind).count() >= MAX_USER_RULES
            {
                return Err(limit(kind, MAX_USER_RULES));
            }
        }

        match (old, &next) {
            (Some(old), Some(next))
                if old.same_rule(next) && old.visible_note() != next.visible_note() =>
            {
                delete(host, old).await?;
                if let Err(failure) = confirm_rule(host, next).await {
                    if let Err(recovery) = confirm_rule(host, old).await {
                        return Err(Error::system(format!(
                            "{}；原规则恢复未确认：{}",
                            failure.message, recovery.message
                        )));
                    }
                    return Err(failure);
                }
            }
            (Some(old), Some(next)) if !old.same_rule(next) => {
                confirm_rule(host, next).await?;
                if let Err(failure) = delete(host, old).await {
                    let latest = read_rules(host).await?;
                    if latest.iter().any(|rule| rule.same_rule(old))
                        && let Err(recovery) = delete(host, next).await
                    {
                        return Err(Error::system(format!(
                            "{}；新增规则撤销未确认：{}",
                            failure.message, recovery.message
                        )));
                    }
                    return Err(failure);
                }
            }
            (None, Some(next)) => confirm_rule(host, next).await?,
            (Some(old), None) => delete(host, old).await?,
            _ => (),
        }

        let Some(next) = next else {
            self.inner
                .times
                .lock()
                .unwrap()
                .change(key.as_deref(), None);
            return Ok(json!({"ok": true}));
        };
        let state = State::read(host).await?;
        let found = state
            .user
            .iter()
            .find(|rule| rule.same_rule(&next) && rule.visible_note() == next.visible_note())
            .ok_or_else(|| Error::system("防火墙规则写入结果未确认，请先同步"))?;
        let mut times = self.inner.times.lock().unwrap();
        let updated = times.change(key.as_deref(), Some(&found.key()));
        let row = found
            .rows(state.ipv6, &state.listeners, updated.as_deref())
            .into_iter()
            .next()
            .ok_or_else(|| Error::system("规则行生成失败：没有可用地址族"))?;
        Ok(json!({"rule": row}))
    }

    async fn change_forward(
        &self,
        host: &impl Host,
        id: Option<String>,
        body: Option<Value>,
    ) -> Result<Value, Error> {
        let state = State::read(host).await?;
        let mut all = state.forwards.clone();
        let key = id
            .as_ref()
            .map(|id| Forward::parse_id(id).ok_or_else(|| invalid_id(Kind::Forward, id)))
            .transpose()?;
        if let Some(key) = &key {
            let old = all
                .iter()
                .position(|rule| rule.key() == *key)
                .ok_or_else(|| missing(Kind::Forward, id.as_deref().unwrap_or_default()))?;
            all.remove(old);
        }
        let next = body
            .as_ref()
            .map(|body| Forward::input(body, &self.inner.ports))
            .transpose()?;
        if let Some(next) = &next {
            if all.len() >= MAX_FORWARD_RULES {
                return Err(limit(Kind::Forward, MAX_FORWARD_RULES));
            }
            if let Some(old) = all.iter().find(|old| old.conflicts(next)) {
                return Err(Error::conflict(format!(
                    "端口转发已存在：{} {} 与既有转发 {} {} 的端口区间重叠",
                    next.proto,
                    next.range.text(),
                    old.proto,
                    old.range.text()
                )));
            }
            all.push(next.clone());
        }
        let file = FileChange::new(
            host::BEFORE,
            state.before.clone(),
            forward::rewrite(&state.before, &all)?,
        );
        let active = state.toggles.firewall_enabled;
        let result = async {
            self.prepare_files(host, std::slice::from_ref(&file))
                .await?;
            self.apply_nat(host, &all).await?;
            if active {
                self.reload(host, &all).await?;
            }
            if forward::read(&host.read(host::BEFORE).await?) != all {
                return Err(Error::system("端口转发落盘结果未确认"));
            }
            Ok(())
        }
        .await;
        if let Err(failure) = result {
            return self.recover(host, &[file], &state, failure).await;
        }
        let mut times = self.inner.times.lock().unwrap();
        let updated = times.change(key.as_deref(), next.as_ref().map(Forward::key).as_deref());
        Ok(next.map_or_else(
            || json!({"ok": true}),
            |rule| json!({"rule": rule.row(updated.as_deref())}),
        ))
    }

    async fn read_scan(&self, host: &impl Host) -> Result<Value, Error> {
        let (before, defaults, status) = tokio::try_join!(
            async { Ok(host.read(host::BEFORE).await?) },
            async { Ok(host.read(host::DEFAULT).await?) },
            ufw(host, &["status", "verbose"]),
        )?;
        let config = ScanConfig::read(&before);
        let active = rules::active(&status)?;
        let (ips, drops) = if config.is_some() && active {
            scan::counters(
                host,
                host::setting(&defaults, "IPV6") != "no",
                self.inner.host_mode,
            )
            .await?
        } else {
            (Vec::new(), 0)
        };
        Ok(scan::report(
            config,
            &mut self.inner.scan_seen.lock().unwrap(),
            ips,
            drops,
            &now_iso(),
        ))
    }

    async fn change_scan(&self, host: &impl Host, change: ScanChange) -> Result<(), Error> {
        let reserved = &self.inner.ports;
        let requested = match &change {
            ScanChange::Configure(body) => Some(ScanConfig::input(body, reserved)?),
            _ => None,
        };
        let before = host.read(host::BEFORE).await?;
        let current = ScanConfig::read(&before);
        let next = match change {
            ScanChange::Configure(_) => {
                if current.is_none() {
                    return Err(Error::conflict("防扫描未启用：先开启开关再调整配置".into()));
                }
                requested
            }
            ScanChange::Toggle(body) => {
                scan::enabled_body(&body)?.then(|| current.clone().unwrap_or_default())
            }
            ScanChange::Rule(id, body) => {
                let enabled = scan::enabled_body(&body)?;
                let state = State::read(host).await?;
                let target = Rule::parse_id(Kind::Port, &id)
                    .and_then(|key| {
                        state.user.iter().find(|rule| {
                            rule.key() == key
                                && rule
                                    .rows(state.ipv6, &state.listeners, None)
                                    .iter()
                                    .any(|row| row["id"] == id)
                        })
                    })
                    .ok_or_else(|| Error::invalid("端口规则不存在，请先刷新规则"))?;
                let (range, protocol) = target.port.as_ref().expect("port rule");
                if target.outbound || protocol != "tcp" {
                    return Err(Error::invalid("防扫描仅适用于 TCP 入站端口"));
                }
                ScanConfig::changed_range(current.as_ref(), range, enabled, reserved)?
            }
            ScanChange::Unblock(body) => {
                let target = body["ip"]
                    .as_str()
                    .map(str::trim)
                    .filter(|ip| !ip.is_empty())
                    .ok_or_else(|| Error::invalid("IP 无效"))?;
                if current.is_none() {
                    return Err(Error::system("防扫描未启用：没有可解封的 IP"));
                }
                return Family::unblock(host, target).await;
            }
        };
        if let Some(config) = next.as_ref() {
            config.check_ports(reserved)?;
        }
        if current == next {
            return Ok(());
        }
        let state = State::read(host).await?;
        let mut files = Vec::new();
        for family in [Family::V4, Family::V6] {
            let original = if family.file == host::BEFORE {
                state.before.clone()
            } else {
                match host.read(family.file).await {
                    Ok(content) => content,
                    Err(error) if error.kind() == io::ErrorKind::NotFound && !state.ipv6 => {
                        continue;
                    }
                    Err(error) => return Err(error.into()),
                }
            };
            let next_file = scan::rewrite(&original, next.as_ref(), family)?;
            files.push(FileChange::new(family.file, original, next_file));
        }
        let update = async {
            self.prepare_files(host, &files).await?;
            if state.toggles.firewall_enabled {
                self.reload(host, &state.forwards).await?;
                Self::verify_scan(host, state.ipv6, next.as_ref()).await?;
            }
            for file in &files {
                if host.read(file.path).await? != file.next {
                    return Err(Error::system("防扫描配置落盘结果未确认"));
                }
            }
            Ok(())
        }
        .await;
        match update {
            Ok(()) => Ok(()),
            Err(failure) => self.recover(host, &files, &state, failure).await,
        }
    }

    async fn verify_scan(
        host: &impl Host,
        ipv6: bool,
        config: Option<&ScanConfig>,
    ) -> Result<(), Error> {
        Family::V4.verify(host, config).await?;
        if ipv6 {
            Family::V6.verify(host, config).await?;
        }
        Ok(())
    }

    async fn set_toggles(&self, host: &impl Host, body: Value) -> Result<Value, Error> {
        rules::object(&body, "开关请求体无效")?;
        let (Some(active), Some(ping_blocked)) = (
            body["firewallEnabled"].as_bool(),
            body["pingBlocked"].as_bool(),
        ) else {
            return Err(Error::invalid("开关请求体缺少布尔字段"));
        };
        let state = State::read(host).await?;
        let mut files = Vec::new();
        if ping_blocked != state.toggles.ping_blocked {
            for path in FILES {
                let original = if path == host::BEFORE {
                    state.before.clone()
                } else {
                    match host.read(path).await {
                        Ok(content) => content,
                        Err(error) if error.kind() == io::ErrorKind::NotFound && !state.ipv6 => {
                            continue;
                        }
                        Err(error) => return Err(error.into()),
                    }
                };
                let next = rules::set_ping(&original, ping_blocked);
                if path == host::BEFORE
                    && Toggles::read(&state.status, &next)?.ping_blocked != ping_blocked
                {
                    return Err(Error::system("找不到可更新的 UFW ICMP 规则"));
                }
                files.push(FileChange::new(path, original, next));
            }
        }
        let result = async {
            if active {
                self.ensure_entry(host).await?;
            }
            self.prepare_files(host, &files).await?;
            if state.toggles.firewall_enabled && active && !files.is_empty() {
                self.reload(host, &state.forwards).await?;
            } else if !state.toggles.firewall_enabled && active {
                self.enable(host).await?;
                self.apply_nat(host, &state.forwards).await?;
            } else if state.toggles.firewall_enabled && !active {
                ufw(host, &["disable"]).await?;
            }
            let after = State::read(host).await?;
            if after.toggles.firewall_enabled != active
                || after.toggles.ping_blocked != ping_blocked
            {
                return Err(Error::system(
                    "防火墙开关或禁 ping 未达到请求状态，请重新读取状态后重试",
                ));
            }
            if active {
                self.verify_entry(host).await?;
                if let Some(scan) = ScanConfig::read(&after.before) {
                    Self::verify_scan(host, after.ipv6, Some(&scan)).await?;
                }
                if !files.is_empty() {
                    self.verify_ping(host, after.ipv6, ping_blocked).await?;
                }
            }
            Ok(json!({"toggles": after.toggles}))
        }
        .await;
        match result {
            Ok(value) => Ok(value),
            Err(failure) => self.recover(host, &files, &state, failure).await,
        }
    }

    async fn prepare_files(&self, host: &impl Host, changes: &[FileChange]) -> Result<(), Error> {
        for file in changes {
            host.write(&self.backup_path(file.path), &file.original)
                .await?;
        }
        for file in changes {
            host.write(Path::new(file.path), &file.next).await?;
        }
        Ok(())
    }

    fn backup_path(&self, path: &str) -> PathBuf {
        let name = path.rsplit('/').next().unwrap_or(path);
        self.inner.backup.join(format!("{name}.elysian"))
    }

    async fn recover<T>(
        &self,
        host: &impl Host,
        files: &[FileChange],
        state: &State,
        failure: Error,
    ) -> Result<T, Error> {
        let restored = async {
            for file in files {
                if host.read(file.path).await? != file.original {
                    host.write(Path::new(file.path), &file.original).await?;
                }
            }
            if state.toggles.firewall_enabled {
                self.reload(host, &state.forwards).await?;
                if !files.is_empty() {
                    Self::verify_scan(host, state.ipv6, ScanConfig::read(&state.before).as_ref())
                        .await?;
                    self.verify_ping(host, state.ipv6, state.toggles.ping_blocked)
                        .await?;
                }
            } else {
                if rules::active(&ufw(host, &["status", "verbose"]).await?)? {
                    ufw(host, &["disable"]).await?;
                }
                self.apply_nat(host, &state.forwards).await?;
            }
            if rules::active(&ufw(host, &["status", "verbose"]).await?)?
                != state.toggles.firewall_enabled
            {
                return Err(Error::system("原防火墙启停状态未确认"));
            }
            for file in files {
                if host.read(file.path).await? != file.original {
                    return Err(Error::system("原防火墙文件恢复未确认"));
                }
            }
            Ok(())
        }
        .await;
        match restored {
            Ok(()) => Err(Error::system(format!(
                "{}；已恢复原防火墙规则",
                failure.message
            ))),
            Err(error) => Err(Error::system(format!(
                "{}；防火墙规则恢复未确认：{}",
                failure.message, error.message
            ))),
        }
    }

    async fn reload(&self, host: &impl Host, forwards: &[Forward]) -> Result<(), Error> {
        if self.ensure_entry(host).await? {
            ufw(host, &["--force", "disable"]).await?;
        }
        self.enable(host).await?;
        self.verify_entry(host).await?;
        self.apply_nat(host, forwards).await?;
        let active = host
            .run("iptables", &["-w", "-S", "ufw-before-forward"], "")
            .await?;
        if !forward::matches_filter(&forward::live_filter(&active), forwards) {
            return Err(Error::system("端口转发过滤规则未达到请求状态"));
        }
        Ok(())
    }

    async fn enable(&self, host: &impl Host) -> Result<(), Error> {
        ufw(host, &["--force", "enable"]).await?;
        if rules::active(&ufw(host, &["status", "verbose"]).await?)? {
            return Ok(());
        }
        Err(Error::system("ufw enable 执行后防火墙仍未激活"))
    }

    async fn ensure_entry(&self, host: &impl Host) -> Result<bool, Error> {
        let port = self.inner.ports[2];
        let (status, defaults) = tokio::try_join!(ufw(host, &["status", "verbose"]), async {
            Ok(host.read(host::DEFAULT).await?)
        })?;
        let active = rules::active(&status)?;
        let ipv6 = host::setting(&defaults, "IPV6") != "no";
        if active && rules::entry_allowed(&status, port, ipv6) {
            return Ok(true);
        }
        ufw(
            host,
            &["allow", &format!("{port}/tcp"), "comment", "Elysian 面板"],
        )
        .await?;
        if active {
            self.verify_entry(host).await?;
        } else if !read_rules(host)
            .await?
            .iter()
            .any(|rule| rule.is_entry(port))
        {
            return Err(Error::system(format!("面板端口保底规则未保存：{port}/tcp")));
        }
        Ok(active)
    }

    async fn verify_entry(&self, host: &impl Host) -> Result<(), Error> {
        let port = self.inner.ports[2];
        let status = ufw(host, &["status", "verbose"]).await?;
        let ipv6 = host::setting(&host.read(host::DEFAULT).await?, "IPV6") != "no";
        if rules::active(&status)? && rules::entry_allowed(&status, port, ipv6) {
            return Ok(());
        }
        Err(Error::system(format!(
            "面板端口保底规则未生效：{port}/tcp 缺少 IPv4 或已启用的 IPv6 放行规则，请检查 UFW 规则"
        )))
    }

    async fn verify_ping(&self, host: &impl Host, ipv6: bool, blocked: bool) -> Result<(), Error> {
        for (ip6, binary, chain) in [
            (false, "iptables", "ufw-before-input"),
            (true, "ip6tables", "ufw6-before-input"),
        ] {
            if ip6 && !ipv6 {
                continue;
            }
            let active = host.run(binary, &["-w", "-S", chain], "").await?;
            if !rules::ping_matches(&active, blocked) {
                return Err(Error::system("禁 ping 内核规则未达到请求状态"));
            }
        }
        Ok(())
    }

    async fn apply_nat(&self, host: &impl Host, forwards: &[Forward]) -> Result<(), Error> {
        if !forwards.is_empty()
            && let Ok(current) = host.read(IP_FORWARD).await
            && current.trim() != "1"
        {
            host.write(Path::new(IP_FORWARD), "1\n").await.map_err(|error| {
                Error::system(format!("内核转发未开启且不可写（{IP_FORWARD} 当前为 {}）：{error}。请在宿主机开启 net.ipv4.ip_forward=1 后重试", current.trim()))
            })?;
            if host.read(IP_FORWARD).await?.trim() != "1" {
                return Err(Error::system("内核转发开启结果未确认"));
            }
        }
        let raw = host.run("iptables", &["-w", "-t", "nat", "-S"], "").await?;
        let live = forward::live_rules(&raw);
        if forward::matches_nat(&live, forwards) {
            return Ok(());
        }
        let batch = forward::kernel_batch(&live, forwards);
        host.run("iptables-restore", &["-w", "--noflush", "--test"], &batch)
            .await?;
        host.run("iptables-restore", &["-w", "--noflush"], &batch)
            .await?;
        let after = host.run("iptables", &["-w", "-t", "nat", "-S"], "").await?;
        if forward::matches_nat(&forward::live_rules(&after), forwards) {
            return Ok(());
        }
        Err(Error::system("端口转发内核规则未达到请求状态"))
    }
}

struct State {
    status: String,
    toggles: Toggles,
    user: Vec<Rule>,
    forwards: Vec<Forward>,
    ipv6: bool,
    listeners: HashSet<(String, u16)>,
    before: String,
}

impl State {
    async fn read(host: &impl Host) -> Result<Self, Error> {
        let (status, user, defaults, ss, before) = tokio::try_join!(
            ufw(host, &["status", "verbose"]),
            read_rules(host),
            async { Ok(host.read(host::DEFAULT).await?) },
            async { Ok(host.run("ss", &["-Hultn"], "").await?) },
            async { Ok(host.read(host::BEFORE).await?) },
        )?;
        let toggles = Toggles::read(&status, &before)?;
        Ok(Self {
            status,
            toggles,
            user,
            forwards: forward::read(&before),
            ipv6: host::setting(&defaults, "IPV6") != "no",
            listeners: rules::listeners(&ss),
            before,
        })
    }

    fn rows(&self, kind: Kind, times: &Times) -> Vec<Value> {
        self.user
            .iter()
            .filter(|rule| rule.kind() == kind)
            .flat_map(|rule| {
                rule.rows(
                    self.ipv6,
                    &self.listeners,
                    times.get(&rule.key()).as_deref(),
                )
            })
            .collect()
    }

    fn agent_snapshot(&self, times: &Times) -> Value {
        let redacted = |kind| {
            let mut rows = self.rows(kind, times);
            for row in &mut rows {
                row["note"] = Value::Null;
            }
            rows
        };
        json!({"rules": redacted(Kind::Port), "ipRules": redacted(Kind::Ip), "toggles": self.toggles})
    }
}

struct FileChange {
    path: &'static str,
    original: String,
    next: String,
}

impl FileChange {
    fn new(path: &'static str, original: String, next: String) -> Self {
        Self {
            path,
            original,
            next,
        }
    }
}

struct Times {
    memory: HashMap<String, Option<String>>,
    connection: Option<Connection>,
}

impl Times {
    fn open(root: &Path) -> Self {
        let connection = Connection::open(root.join("data/firewall.sqlite")).and_then(|connection| {
            connection.execute_batch("CREATE TABLE IF NOT EXISTS rule_touches (canonical_id TEXT PRIMARY KEY, updated_at TEXT NOT NULL);")?;
            Ok(connection)
        });
        if let Err(error) = &connection {
            eprintln!("防火墙规则时间账本不可用：{error}");
        }
        Self {
            memory: HashMap::new(),
            connection: connection.ok(),
        }
    }

    fn get(&self, key: &str) -> Option<String> {
        if let Some(time) = self.memory.get(key) {
            return time.clone();
        }
        self.connection
            .as_ref()?
            .query_row(
                "SELECT updated_at FROM rule_touches WHERE canonical_id = ?",
                [key],
                |row| row.get(0),
            )
            .optional()
            .ok()
            .flatten()
    }

    fn change(&mut self, old: Option<&str>, new: Option<&str>) -> Option<String> {
        let timestamp = new.map(|_| now_iso());
        if let Some(old) = old.filter(|old| Some(*old) != new) {
            self.memory.insert(old.into(), None);
        }
        if let Some(new) = new {
            self.memory.insert(new.into(), timestamp.clone());
        }
        if let Some(connection) = &mut self.connection {
            let result = (|| -> rusqlite::Result<()> {
                let transaction = connection.transaction()?;
                if let Some(old) = old.filter(|old| Some(*old) != new) {
                    transaction
                        .execute("DELETE FROM rule_touches WHERE canonical_id = ?", [old])?;
                }
                if let Some(new) = new {
                    transaction.execute(
                        "INSERT INTO rule_touches (canonical_id, updated_at) VALUES (?, ?)
                        ON CONFLICT(canonical_id) DO UPDATE SET updated_at = excluded.updated_at",
                        params![new, timestamp],
                    )?;
                }
                transaction.commit()
            })();
            if let Err(error) = result {
                eprintln!("防火墙规则时间账本写入失败：{error}");
            }
        }
        timestamp
    }
}

fn now_iso() -> String {
    OffsetDateTime::now_utc()
        .format(format_description!(
            "[year]-[month]-[day]T[hour]:[minute]:[second].[subsecond digits:3]Z"
        ))
        .expect("UTC timestamp")
}

fn invalid_id(kind: Kind, id: &str) -> Error {
    let name = match kind {
        Kind::Port => "规则",
        Kind::Ip => "IP 规则",
        Kind::Forward => "转发",
    };
    Error::system(format!("无效的{name}标识：{id}"))
}

fn missing(kind: Kind, id: &str) -> Error {
    Error::system(format!(
        "未找到{} {id}（可能已在系统侧变更，请先同步）",
        kind.name()
    ))
}

fn limit(kind: Kind, max: usize) -> Error {
    let name = kind.name();
    let suffix = if kind == Kind::Forward {
        "转发"
    } else {
        "规则"
    };
    Error::system(format!(
        "{name}已达上限（最多 {max} 条）：请先删除不再需要的{suffix}"
    ))
}

async fn ufw(host: &impl Host, args: &[&str]) -> Result<String, Error> {
    host.run("ufw", args, "")
        .await
        .map_err(|error| Error::system(format!("ufw 执行失败（{}）：{error}", args.join(" "))))
}

async fn read_rules(host: &impl Host) -> Result<Vec<Rule>, Error> {
    Ok(ufw(host, &["show", "added"])
        .await?
        .lines()
        .filter_map(Rule::parse)
        .collect())
}

async fn ensure_tcp_rule(host: &impl Host, port: u16, note: &str) -> Result<PortOpening, Error> {
    let grants = |rule: &Rule| {
        !rule.outbound
            && rule.action == "allow"
            && rule.port.as_ref().is_some_and(|(range, protocol)| {
                protocol == "tcp" && range.start == port && range.end.is_none()
            })
    };
    let listed = read_rules(host).await?;
    if listed.iter().any(grants) {
        return Ok(PortOpening {
            state: "skipped",
            port,
            detail: Some("防火墙已有该端口的放行规则".into()),
        });
    }
    if listed
        .iter()
        .filter(|rule| rule.kind() == Kind::Port)
        .count()
        >= MAX_USER_RULES
    {
        return Err(Error::system(format!(
            "端口规则已达上限（最多 {MAX_USER_RULES} 条），请先删除不再需要的规则"
        )));
    }
    let binding = format!("{port}/tcp");
    ufw(host, &["allow", &binding, "comment", note]).await?;
    if !read_rules(host).await?.iter().any(grants) {
        return Err(Error::system(format!(
            "ufw allow 执行后规则账本仍无 {binding}，请到安全页核对"
        )));
    }
    Ok(PortOpening {
        state: "opened",
        port,
        detail: None,
    })
}

async fn confirm_rule(host: &impl Host, rule: &Rule) -> Result<(), Error> {
    let args = rule.args();
    let mut refs: Vec<_> = args.iter().map(String::as_str).collect();
    if let Some(note) = rule.note.as_deref().filter(|note| !note.is_empty()) {
        refs.extend(["comment", note]);
    }
    ufw(host, &refs).await?;
    if read_rules(host)
        .await?
        .iter()
        .any(|actual| actual.same_rule(rule) && actual.visible_note() == rule.visible_note())
    {
        return Ok(());
    }
    Err(Error::system("防火墙规则新增结果未确认，请先同步"))
}

async fn delete(host: &impl Host, rule: &Rule) -> Result<(), Error> {
    let args = rule.args();
    let mut refs = vec!["delete"];
    refs.extend(args.iter().map(String::as_str));
    ufw(host, &refs).await?;
    if read_rules(host)
        .await?
        .iter()
        .any(|actual| actual.same_rule(rule))
    {
        return Err(Error::system("防火墙规则删除结果未确认，请先同步"));
    }
    Ok(())
}

#[cfg(test)]
mod agent_tests {
    use super::*;

    #[test]
    fn agent_snapshot_omits_port_and_ip_rule_notes() {
        let state = State {
            status: "Status: active".into(),
            toggles: Toggles::read("Status: active", "").unwrap(),
            user: [
                "ufw allow 8080/tcp comment 'private'",
                "ufw deny from 192.0.2.1 comment 'private'",
            ]
            .into_iter()
            .map(|text| Rule::parse(text).unwrap())
            .collect(),
            forwards: Vec::new(),
            ipv6: true,
            listeners: HashSet::new(),
            before: String::new(),
        };
        let times = Times {
            memory: HashMap::new(),
            connection: None,
        };
        let snapshot = state.agent_snapshot(&times);
        for (kind, key) in [(Kind::Port, "rules"), (Kind::Ip, "ipRules")] {
            let mut expected = state.rows(kind, &times);
            assert!(!expected.is_empty());
            for row in &mut expected {
                assert_eq!(row["note"], "private");
                row["note"] = Value::Null;
            }
            assert_eq!(snapshot[key], json!(expected));
        }
        assert_eq!(snapshot["toggles"]["firewallEnabled"], true);
    }
}
