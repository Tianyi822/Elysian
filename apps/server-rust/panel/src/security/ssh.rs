mod config;
mod credentials;
mod history;
mod runtime;

use super::{
    keys::{Directory, login_shell},
    users::Users,
};
use crate::accounts::{Passwd, getent, records};
pub(crate) use config::ConfigChange;
pub(crate) use credentials::CredentialChange;
use history::History;
use regex::Regex;
use serde::Serialize;
use std::{
    collections::HashMap,
    io,
    path::{Path, PathBuf},
    process::Stdio,
    sync::{Arc, LazyLock, Mutex},
    time::Duration,
};
use time::OffsetDateTime;
use tokio::{fs, io::AsyncWriteExt, process::Command, time::timeout};

const SSHD: &str = "/usr/sbin/sshd";
const CONFIG: &str = "/etc/ssh/sshd_config";
const PID: &str = "/run/sshd.pid";
const TIMEOUT: Duration = Duration::from_secs(30);
const SYSTEM_PATH: &str = "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin";
static FINGERPRINT: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^([0-9]+)[ \t]+(SHA256:\S+)[ \t]+.*?\(([a-zA-Z0-9_]+)\)$").unwrap()
});

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Mode {
    Docker,
    BareMetal,
}

impl Mode {
    fn name(self) -> &'static str {
        match self {
            Self::Docker => "docker",
            Self::BareMetal => "bare-metal",
        }
    }
}

#[derive(Clone)]
pub(crate) struct Ssh(Arc<Inner>);

struct Inner {
    root: PathBuf,
    mode: Mode,
    users: Users,
    firewall: Option<crate::firewall::Service>,
    history: History,
    key_first_seen: Mutex<HashMap<String, String>>,
}

impl Ssh {
    pub(crate) fn new(
        root: &Path,
        mode: Mode,
        users: Users,
        firewall: Option<crate::firewall::Service>,
    ) -> Self {
        Self(Arc::new(Inner {
            root: root.to_owned(),
            mode,
            users,
            firewall,
            history: History::default(),
            key_first_seen: Mutex::default(),
        }))
    }

    pub(crate) async fn overview(&self) -> io::Result<serde_json::Value> {
        let _read = self.0.users.read().await;
        self.overview_locked().await
    }

    async fn overview_locked(&self) -> io::Result<serde_json::Value> {
        let enabled = runtime::Runtime::read(self.0.mode).await?.running();
        let history = self.history().await;
        Ok(serde_json::json!({
            "enabled": enabled,
            "status": if enabled { "running" } else { "stopped" },
            "changedAt": self.stamp("ssh-changed-at").await,
            "runtimeMode": self.0.mode.name(),
            "stats": history.stats,
            "logInfo": history.info,
        }))
    }

    pub(crate) async fn login_records(&self) -> serde_json::Value {
        serde_json::json!({ "records": self.history().await.records })
    }

    pub(crate) async fn agent_login_records(&self) -> serde_json::Value {
        let history = self.history().await;
        serde_json::json!({
            "records": &history.records[..history.records.len().min(200)],
            "truncated": history.records.len() > 200,
        })
    }

    pub(crate) async fn agent_snapshot(&self) -> Result<serde_json::Value, &'static str> {
        let overview = self.overview().await.map_err(|_| "读取 SSH 状态失败")?;
        let settings = self.settings().await.map_err(|_| "读取 SSH 设置失败")?;
        let root = self
            .root_auth()
            .await
            .map_err(|_| "读取 Root 认证状态失败")?;
        let key = match root.key {
            Some(key) => serde_json::json!({
                "present": true,
                "algorithm": key.algorithm,
                "fingerprint": key.fingerprint,
            }),
            None => serde_json::json!({ "present": false }),
        };
        Ok(serde_json::json!({
            "ssh": overview, "settings": settings, "rootPolicy": root.policy, "rootKey": key
        }))
    }

    pub(crate) async fn settings(&self) -> io::Result<Settings> {
        let _read = self.0.users.read().await;
        self.settings_locked().await
    }

    async fn settings_locked(&self) -> io::Result<Settings> {
        let values = effective_settings(None).await?;
        Ok(Settings::from_effective(&values))
    }

    pub(crate) async fn root_auth(&self) -> io::Result<RootAuth> {
        let _read = self.0.users.read().await;
        self.root_auth_locked().await
    }

    async fn root_auth_locked(&self) -> io::Result<RootAuth> {
        timeout(TIMEOUT, async {
            let values = effective_settings(Some("root")).await?;
            let root_policy = root_policy(&values)?;
            let accounts = getent(&["passwd", "root"]).await?;
            let root = records(&accounts)
                .find(|account| account.name == "root")
                .ok_or_else(|| io::Error::other("未找到系统账号：root"))?;
            let mut key = None;
            for line in key_lines(&root).await {
                if let Some((algorithm, fingerprint)) = fingerprint(&line).await {
                    key = Some(Key {
                        algorithm,
                        fingerprint,
                        created_at: self.first_seen(ssh_key_id(None, &line)),
                        public_key: line,
                        private_key: None,
                    });
                    break;
                }
            }
            Ok(RootAuth {
                policy: root_policy,
                key,
                password_reset_at: self.stamp("ssh-root-password-reset-at").await,
            })
        })
        .await
        .map_err(|_| io::Error::other("读取 Root SSH 认证超时"))?
    }

    pub(crate) async fn key_accounts(&self) -> io::Result<serde_json::Value> {
        let _read = self.0.users.read().await;
        let passwd = getent(&["passwd"]).await?;
        let accounts: Vec<_> = key_accounts(&passwd)
            .map(|account| serde_json::json!({ "id": account.name, "name": account.name }))
            .collect();
        Ok(serde_json::json!({ "accounts": accounts }))
    }

    pub(crate) async fn keys(&self) -> io::Result<KeyReport> {
        let _read = self.0.users.read().await;
        self.keys_locked().await
    }

    async fn keys_locked(&self) -> io::Result<KeyReport> {
        timeout(TIMEOUT, async {
            let passwd = getent(&["passwd"]).await?;
            let mut keys = Vec::new();
            let mut ignored_invalid_lines = 0;
            for account in key_accounts(&passwd) {
                for line in key_lines(&account).await {
                    let Some((algorithm, fingerprint)) = fingerprint(&line).await else {
                        ignored_invalid_lines += 1;
                        continue;
                    };
                    let name = line
                        .split_whitespace()
                        .skip(2)
                        .collect::<Vec<_>>()
                        .join(" ");
                    let id = ssh_key_id(Some(account.name), &line);
                    let created_at = self.first_seen(id.clone());
                    keys.push(LoginKey {
                        id,
                        name: if name.is_empty() {
                            "未命名".into()
                        } else {
                            name.strip_prefix("elysian-").unwrap_or(&name).into()
                        },
                        user_id: account.name.into(),
                        key: Key {
                            algorithm,
                            fingerprint,
                            created_at,
                            public_key: line,
                            private_key: None,
                        },
                    });
                }
            }
            Ok(KeyReport {
                keys,
                ignored_invalid_lines,
            })
        })
        .await
        .map_err(|_| io::Error::other("读取 SSH 登录密钥超时"))?
    }

    async fn history(&self) -> Arc<history::Snapshot> {
        self.0
            .history
            .snapshot(self.0.mode, &self.0.root.join("logs/sshd.log"))
            .await
    }

    async fn stamp(&self, name: &str) -> Option<String> {
        let text = fs::read_to_string(self.0.root.join("state").join(name))
            .await
            .ok()?;
        let text = text.trim();
        (!text.is_empty()).then(|| text.to_owned())
    }

    async fn write_stamp(&self, name: &str) -> io::Result<()> {
        let file = self.0.root.join("state").join(name);
        let timestamp = history::iso(OffsetDateTime::now_utc());
        tokio::task::spawn_blocking(move || {
            crate::atomic_file::atomic_write(&file, format!("{timestamp}\n").as_bytes())
        })
        .await?
    }

    fn first_seen(&self, key: String) -> String {
        self.0
            .key_first_seen
            .lock()
            .unwrap()
            .entry(key)
            .or_insert_with(|| history::iso(OffsetDateTime::now_utc()))
            .clone()
    }
}

fn key_accounts(passwd: &str) -> impl Iterator<Item = Passwd<'_>> {
    records(passwd).filter(|account| {
        account.uid >= 1000 && account.name != "root" && login_shell(account.shell)
    })
}

async fn key_lines(account: &Passwd<'_>) -> Vec<String> {
    let home = PathBuf::from(account.home);
    let uid = account.uid;
    tokio::task::spawn_blocking(move || {
        Directory::for_account(&home, uid)
            .ok()
            .flatten()
            .and_then(|dir| dir.key_lines().ok())
            .unwrap_or_default()
    })
    .await
    .unwrap_or_default()
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Settings {
    password_auth_enabled: bool,
    key_auth_enabled: bool,
    port: u16,
    #[serde(skip_serializing_if = "Option::is_none")]
    firewall_port: Option<crate::firewall::SshPortSync>,
}

impl Settings {
    fn from_effective(config: &str) -> Self {
        let password =
            directive(config, "passwordauthentication").is_none_or(|value| value != "no");
        let keyboard = directive(config, "kbdinteractiveauthentication") == Some("yes");
        let key = directive(config, "pubkeyauthentication").is_none_or(|value| value != "no");
        let port = directive(config, "port")
            .and_then(|value| value.parse().ok())
            .filter(|port| *port > 0)
            .unwrap_or(22);
        Self {
            password_auth_enabled: password || keyboard,
            key_auth_enabled: key,
            port,
            firewall_port: None,
        }
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct RootAuth {
    policy: String,
    key: Option<Key>,
    password_reset_at: Option<String>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Key {
    algorithm: String,
    fingerprint: String,
    created_at: String,
    public_key: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    private_key: Option<String>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct KeyReport {
    keys: Vec<LoginKey>,
    ignored_invalid_lines: usize,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct LoginKey {
    id: String,
    name: String,
    user_id: String,
    #[serde(flatten)]
    key: Key,
}

fn ssh_key_id(account: Option<&str>, line: &str) -> String {
    let mut hash = 0x811c9dc5u32;
    for unit in account
        .into_iter()
        .flat_map(|name| name.encode_utf16().chain([u16::from(b'\n')]))
        .chain(line.trim().encode_utf16())
    {
        hash = (hash ^ u32::from(unit)).wrapping_mul(0x01000193);
    }
    format!("sshkey-{hash:08x}")
}

async fn fingerprint(line: &str) -> Option<(String, String)> {
    let input = format!("{line}\n");
    let out = run("ssh-keygen", &["-lf", "-"], Some(input.as_bytes()))
        .await
        .ok()?;
    let fields = FINGERPRINT.captures(out.lines().next()?.trim())?;
    let bits = fields[1].parse::<u32>().ok()?;
    let label = match &fields[3] {
        "ED25519" => "ssh-ed25519",
        "RSA" => "ssh-rsa",
        "ECDSA" => "ecdsa-sha2-nistp256",
        "DSA" => "ssh-dss",
        type_name => type_name,
    };
    Some((format!("{label} {bits}"), fields[2].to_owned()))
}

fn directive<'a>(config: &'a str, name: &str) -> Option<&'a str> {
    config.lines().find_map(|line| {
        let mut fields = line.split_whitespace();
        (fields.next()? == name).then(|| fields.next()).flatten()
    })
}

fn root_policy(config: &str) -> io::Result<String> {
    match directive(config, "permitrootlogin").unwrap_or("prohibit-password") {
        "without-password" => Ok("prohibit-password".into()),
        policy @ ("no" | "prohibit-password" | "forced-commands-only" | "yes") => Ok(policy.into()),
        value => Err(io::Error::other(format!(
            "sshd 配置里的 PermitRootLogin 取值无法识别：{value}"
        ))),
    }
}

async fn effective_settings(user: Option<&str>) -> io::Result<String> {
    config::effective(CONFIG, user).await
}

async fn verified_pid() -> Option<i32> {
    let pid: i32 = fs::read_to_string(PID).await.ok()?.trim().parse().ok()?;
    if pid <= 0 {
        return None;
    }
    let comm = fs::read_to_string(format!("/proc/{pid}/comm")).await.ok()?;
    (comm.trim() == "sshd").then_some(pid)
}

fn command(binary: &str) -> Command {
    let mut command = Command::new(binary);
    command
        .env("PATH", SYSTEM_PATH)
        .env("LC_ALL", "C")
        .stdin(Stdio::null())
        .kill_on_drop(true);
    command
}

async fn run(binary: &str, args: &[&str], input: Option<&[u8]>) -> io::Result<String> {
    let work = async {
        let mut command = command(binary);
        command
            .args(args)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        if input.is_some() {
            command.stdin(Stdio::piped());
        }
        let mut child = command.spawn()?;
        let pipe = child.stdin.take();
        let (_, output) = tokio::try_join!(
            async move {
                if let (Some(mut pipe), Some(input)) = (pipe, input) {
                    pipe.write_all(input).await?;
                }
                Ok::<_, io::Error>(())
            },
            child.wait_with_output()
        )?;
        if !output.status.success() {
            let stderr = elysian_go_compat::repair_utf8(&output.stderr);
            let stderr = stderr.trim();
            return Err(if stderr.is_empty() {
                io::Error::other(output.status.to_string())
            } else {
                io::Error::other(stderr.chars().take(1024).collect::<String>())
            });
        }
        Ok(elysian_go_compat::repair_utf8(&output.stdout))
    };
    timeout(TIMEOUT, work)
        .await
        .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, format!("{binary} 执行超时")))?
}
