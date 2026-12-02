use super::{
    CONFIG, SSHD, Settings, Ssh, directive, run,
    runtime::{self, Runtime},
};
use crate::{
    firewall::SshPortSync, maintenance::Permit, random_id::uuid_v4, security::users::Error,
};
use nix::{
    libc,
    sys::stat::{Mode, fchmod},
    unistd::{Gid, Uid, fchown},
};
use regex::Regex;
use serde_json::{Value, json};
use std::{
    fs::{self, File, OpenOptions},
    io::{self, Read, Write},
    os::unix::fs::{MetadataExt, OpenOptionsExt},
    path::{Path, PathBuf},
};

const MAX_CONFIG_BYTES: usize = 2 << 20;
const ROOT_POLICY: &str = "PermitRootLogin";
const AUTH_SCOPE: &[&str] = &["PasswordAuthentication", "PubkeyAuthentication"];
const NO_PASSWORD_SCOPE: &[&str] = &[
    "PasswordAuthentication",
    "PubkeyAuthentication",
    "KbdInteractiveAuthentication",
    "ChallengeResponseAuthentication",
];

pub(crate) enum ConfigChange {
    Enabled(bool),
    Auth { password: bool, key: bool },
    Port(u16),
    RootPolicy(&'static str),
}

impl Ssh {
    pub(crate) async fn change_config(
        &self,
        change: ConfigChange,
        permit: Option<Permit>,
    ) -> Result<Value, Error> {
        let ssh = self.clone();
        self.0
            .users
            .serialize(permit, async move {
                match change {
                    ConfigChange::Enabled(enabled) => {
                        let runtime = Runtime::read(ssh.0.mode).await?;
                        let port = if enabled {
                            runtime.validate().await?;
                            Some(ssh.settings_locked().await?.port)
                        } else {
                            None
                        };
                        runtime.set_enabled(enabled, &ssh.0.root, port).await?;
                        ssh.write_stamp("ssh-changed-at").await?;
                        Ok(ssh.overview_locked().await?)
                    }
                    ConfigChange::Auth { password, key } => {
                        let yes = |enabled| if enabled { "yes" } else { "no" };
                        let mut changes =
                            vec![(AUTH_SCOPE[0], yes(password)), (AUTH_SCOPE[1], yes(key))];
                        let scope = if password {
                            AUTH_SCOPE
                        } else {
                            changes.push((NO_PASSWORD_SCOPE[2], "no"));
                            NO_PASSWORD_SCOPE
                        };
                        ssh.patch(&changes, scope, None).await?;
                        Ok(json!(ssh.settings_locked().await?))
                    }
                    ConfigChange::Port(port) => {
                        let firewall_port = ssh
                            .patch(&[("Port", &port.to_string())], &["Port"], Some(port))
                            .await?;
                        let mut settings = ssh.settings_locked().await?;
                        settings.firewall_port = firewall_port;
                        Ok(json!(settings))
                    }
                    ConfigChange::RootPolicy(policy) => {
                        ssh.patch(&[(ROOT_POLICY, policy)], &[ROOT_POLICY], None)
                            .await?;
                        Ok(json!(ssh.root_auth_locked().await?))
                    }
                }
            })
            .await
    }

    async fn patch(
        &self,
        changes: &[(&str, &str)],
        scope: &'static [&'static str],
        port: Option<u16>,
    ) -> Result<Option<SshPortSync>, Error> {
        let runtime = Runtime::read(self.0.mode).await?;
        runtime.validate().await?;
        let original = tokio::task::spawn_blocking(Original::read)
            .await
            .map_err(io::Error::other)??;
        validate_scope(scope).await?;
        let updated = patched(&original.text, changes);
        if updated == original.text {
            let effective = effective(CONFIG, None).await?;
            validate_effective(&effective, changes, port)?;
            if let Some(port) = port
                && runtime.running()
            {
                runtime::verify_listeners(self.0.mode, port).await?;
            }
            return self.open_port(port).await;
        }
        let (original, updated, candidate) = tokio::task::spawn_blocking(move || {
            let candidate = original.stage(&updated)?;
            Ok::<_, io::Error>((original, updated, candidate))
        })
        .await
        .map_err(io::Error::other)??;
        let candidate_path = candidate
            .path
            .to_str()
            .ok_or_else(|| io::Error::other("SSH 配置预检路径无效"))?;
        tokio::fs::create_dir_all("/run/sshd").await?;
        run(SSHD, &["-t", "-f", candidate_path], None)
            .await
            .map_err(|error| {
                Error::Invalid(format!("sshd 配置预检未通过，原配置未改动：{error}"))
            })?;
        let effective = effective(candidate_path, None).await?;
        validate_effective(&effective, changes, port)?;
        let old_port = if port.is_some() {
            let old = Settings::from_effective(&super::effective_settings(None).await?);
            Some(old.port)
        } else {
            None
        };
        let drop_in = runtime.drop_in(port).await?;
        let firewall = self.open_port(port).await?;
        let original = tokio::task::spawn_blocking(move || {
            let current = Original::read()?;
            if !original.same_snapshot(&current) {
                return Err(Error::Invalid(
                    "sshd 配置在预检后发生变化，请刷新后重试".into(),
                ));
            }
            let backup = Path::new("/etc/ssh/sshd_config.bak");
            match fs::symlink_metadata(backup) {
                Ok(meta) if meta.is_file() => (),
                Ok(_) => return Err(Error::Invalid("SSH 配置备份不是普通文件".into())),
                Err(error) if error.kind() == io::ErrorKind::NotFound => (),
                Err(error) => return Err(error.into()),
            }
            original.stage(&original.text)?.publish(backup)?;
            candidate.publish(Path::new(CONFIG))?;
            Ok::<_, Error>(original)
        })
        .await
        .map_err(io::Error::other)??;
        if let Err(error) = runtime.apply(&effective, port, drop_in.as_ref()).await {
            let restoration = tokio::task::spawn_blocking(move || {
                let current = Original::read().map_err(|error| match error {
                    Error::Invalid(message) | Error::Failed(message) => io::Error::other(message),
                })?;
                if current.text != updated {
                    return Err(io::Error::other("应用期间 sshd 配置被其他进程修改"));
                }
                original.stage(&original.text)?.publish(Path::new(CONFIG))
            })
            .await
            .map_err(io::Error::other)?;
            if let Err(restore_error) = restoration {
                return Err(Error::Failed(format!(
                    "应用 SSH 配置失败：{error}；恢复 SSH 原配置失败：{restore_error}"
                )));
            }
            if let Err(restore_error) = runtime
                .recover(&self.0.root, drop_in.as_ref(), old_port)
                .await
            {
                return Err(Error::Failed(format!(
                    "应用 SSH 配置失败：{error}；原配置已恢复，但恢复 SSH 服务失败：{restore_error}"
                )));
            }
            return Err(Error::Failed(format!(
                "应用 SSH 配置失败：{error}；已恢复 SSH 原配置和服务状态"
            )));
        }
        Ok(firewall)
    }

    async fn open_port(&self, port: Option<u16>) -> Result<Option<SshPortSync>, Error> {
        let (Some(port), Some(firewall)) = (port, &self.0.firewall) else {
            return Ok(None);
        };
        firewall
            .ensure_ssh_port(port)
            .await
            .map(Some)
            .map_err(|error| Error::Invalid(format!("SSH 端口未修改：{}", error.message)))
    }
}

fn validate_effective(
    effective: &str,
    changes: &[(&str, &str)],
    port: Option<u16>,
) -> Result<(), Error> {
    if let Some(port) = port {
        let has_conflict = ["port ", "listenaddress "].into_iter().any(|key| {
            let values: Vec<_> = effective
                .lines()
                .filter_map(|line| line.strip_prefix(key))
                .map(|value| {
                    if key == "port " {
                        value.parse().ok()
                    } else {
                        runtime::listener_port(value)
                    }
                })
                .collect();
            values.is_empty() || values.iter().any(|value| *value != Some(port))
        });
        if has_conflict {
            return Err(Error::Invalid(
                "Include 或监听地址配置仍声明其他端口，无法安全切换为单端口，请人工检查 sshd 配置"
                    .into(),
            ));
        }
    }
    for (name, value) in changes.iter().copied().filter(|(name, _)| *name != "Port") {
        let matches = if name == ROOT_POLICY {
            super::root_policy(effective)? == value
        } else {
            directive(effective, &name.to_ascii_lowercase()) == Some(value)
        };
        if !matches {
            return Err(Error::Invalid(format!(
                "SSH 生效配置与请求不一致，请检查 {name} 的外部覆盖"
            )));
        }
    }
    Ok(())
}

fn patched(text: &str, changes: &[(&str, &str)]) -> String {
    let mut lines: Vec<_> = text.split('\n').map(str::to_owned).collect();
    let first_match = lines
        .iter()
        .position(|line| fields(line).0.eq_ignore_ascii_case("Match"))
        .unwrap_or(lines.len());
    let first_include = lines
        .iter()
        .position(|line| fields(line).0.eq_ignore_ascii_case("Include"))
        .unwrap_or(lines.len());
    let mut insert = first_match.min(first_include);
    if insert == lines.len() && lines.last().is_some_and(|line| line.is_empty()) {
        insert -= 1;
    }
    let mut remaining: Vec<_> = changes
        .iter()
        .map(|(name, value)| (*name, *value, true))
        .collect();
    for (index, line) in lines.iter_mut().enumerate().take(first_match) {
        let (keyword, _) = fields(line);
        if let Some((name, value, unfinished)) = remaining
            .iter_mut()
            .find(|(name, _, _)| keyword.eq_ignore_ascii_case(name))
        {
            if *unfinished && (*name == "Port" || index < first_include) {
                *line = format!("{name} {value}");
                *unfinished = false;
            } else if *name == "Port" {
                line.insert(0, '#');
            }
        }
    }
    lines.splice(
        insert..insert,
        remaining
            .into_iter()
            .filter(|(_, _, unfinished)| *unfinished)
            .map(|(name, value, _)| format!("{name} {value}")),
    );
    lines.join("\n")
}

struct Original {
    text: String,
    mode: Mode,
    uid: Uid,
    gid: Gid,
}

impl Original {
    fn read() -> Result<Self, Error> {
        let mut file = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(CONFIG)
            .map_err(|error| {
                if error.raw_os_error() == Some(libc::ELOOP) {
                    Error::Invalid("sshd 配置不能是符号链接".into())
                } else {
                    error.into()
                }
            })?;
        let meta = file.metadata()?;
        if !meta.is_file() || meta.len() > MAX_CONFIG_BYTES as u64 {
            return Err(Error::Invalid("SSH 配置文件类型或大小无效".into()));
        }
        let mut text = String::new();
        (&mut file)
            .take(MAX_CONFIG_BYTES as u64 + 1)
            .read_to_string(&mut text)?;
        if text.len() > MAX_CONFIG_BYTES {
            return Err(Error::Invalid("SSH 配置文件总大小超出上限".into()));
        }
        Ok(Self {
            text,
            uid: Uid::from_raw(meta.uid()),
            gid: Gid::from_raw(meta.gid()),
            mode: Mode::from_bits_truncate((meta.mode() & 0o7777) as libc::mode_t),
        })
    }

    fn same_snapshot(&self, other: &Self) -> bool {
        self.text == other.text
            && self.mode == other.mode
            && self.uid == other.uid
            && self.gid == other.gid
    }

    fn stage(&self, text: &str) -> io::Result<Staged> {
        let path = Path::new(CONFIG).with_file_name(format!(".elysian-{}.conf", uuid_v4()?));
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&path)?;
        let staged = Staged { path };
        file.write_all(text.as_bytes())?;
        fchown(&file, Some(self.uid), Some(self.gid))?;
        fchmod(&file, self.mode)?;
        file.sync_all()?;
        Ok(staged)
    }
}

struct Staged {
    path: PathBuf,
}

impl Staged {
    fn publish(&self, path: &Path) -> io::Result<()> {
        fs::rename(&self.path, path)?;
        if let Err(error) = File::open(path.parent().unwrap()).and_then(|dir| dir.sync_all()) {
            eprintln!("同步 SSH 配置目录失败：{error}");
        }
        Ok(())
    }
}

impl Drop for Staged {
    fn drop(&mut self) {
        if let Err(error) = fs::remove_file(&self.path)
            && error.kind() != io::ErrorKind::NotFound
        {
            eprintln!("清理 SSH 配置预检文件失败：{error}");
        }
    }
}

fn fields(line: &str) -> (&str, &str) {
    let line = line.trim_start();
    if line.starts_with('#') {
        return ("", "");
    }
    let end = line.find([' ', '\t', '\r', '=']).unwrap_or(line.len());
    let rest = line[end..].trim_start();
    (
        &line[..end],
        rest.strip_prefix('=').unwrap_or(rest).trim_start(),
    )
}

pub(super) fn read(path: &Path, remaining: &mut usize) -> Result<String, Error> {
    let file = File::open(path)?;
    if !file.metadata()?.is_file() {
        return Err(Error::Invalid("SSH 配置文件类型无效".into()));
    }
    let mut text = String::new();
    file.take(*remaining as u64 + 1).read_to_string(&mut text)?;
    if text.len() > *remaining {
        return Err(Error::Invalid("SSH 配置文件总大小超出上限".into()));
    }
    *remaining -= text.len();
    Ok(text)
}

pub(super) async fn validate_scope(names: &'static [&'static str]) -> Result<(), Error> {
    tokio::task::spawn_blocking(move || {
        let path = Path::new(CONFIG);
        let mut remaining = MAX_CONFIG_BYTES;
        let text = read(path, &mut remaining)?;
        let mut scope = Scope {
            names,
            base: path.parent().unwrap(),
            remaining,
            conditional: false,
        };
        scope.check(&text, 0)
    })
    .await
    .map_err(io::Error::other)?
}

struct Scope<'a> {
    names: &'a [&'a str],
    base: &'a Path,
    remaining: usize,
    conditional: bool,
}

impl Scope<'_> {
    fn check(&mut self, text: &str, depth: u8) -> Result<(), Error> {
        if depth >= 16 {
            return Err(Error::Invalid(
                "Include 嵌套过深或存在循环，无法完整核对 SSH 配置".into(),
            ));
        }
        for line in text.lines() {
            let (name, value) = fields(line);
            if name.eq_ignore_ascii_case("Match") {
                self.conditional = true;
            } else if name.eq_ignore_ascii_case("Include") {
                for pattern in value
                    .split_whitespace()
                    .take_while(|part| !part.starts_with('#'))
                {
                    for path in include_paths(self.base, pattern)? {
                        match read(&path, &mut self.remaining) {
                            Ok(text) => self.check(&text, depth + 1)?,
                            Err(Error::Failed(_)) if !path.exists() => (),
                            Err(error) => return Err(error),
                        }
                    }
                }
            } else if self.conditional
                && let Some(name) = self
                    .names
                    .iter()
                    .find(|item| item.eq_ignore_ascii_case(name))
            {
                return Err(Error::Invalid(format!(
                    "Match 条件覆盖了 {name}，请先人工整理该条件配置"
                )));
            } else if name.eq_ignore_ascii_case("AuthenticationMethods")
                && value
                    .split_whitespace()
                    .next()
                    .is_some_and(|value| value != "any")
                && self.names.contains(&"PasswordAuthentication")
            {
                return Err(Error::Invalid(
                    "存在自定义 AuthenticationMethods 认证组合，请先人工核对登录方式".into(),
                ));
            }
        }
        Ok(())
    }
}

fn include_paths(base: &Path, pattern: &str) -> Result<Vec<PathBuf>, Error> {
    if pattern.contains(['"', '\'', '[', ']', '\\']) {
        return Err(Error::Invalid(
            "Include 含引号或不支持的通配符，无法完整核对条件配置，请人工整理后修改".into(),
        ));
    }
    if pattern
        .rsplit_once('/')
        .is_some_and(|(dir, _)| dir.contains(['*', '?']))
    {
        return Err(Error::Invalid(
            "Include 目录含通配符，无法完整核对条件配置，请人工整理后修改".into(),
        ));
    }
    let path = base.join(pattern);
    if !pattern.contains(['*', '?']) {
        return Ok(vec![path]);
    }
    let glob = path.file_name().unwrap().to_string_lossy();
    let mut pattern = String::from("^");
    for character in glob.chars() {
        match character {
            '*' => pattern.push_str(".*"),
            '?' => pattern.push('.'),
            other => pattern.push_str(&regex::escape(&other.to_string())),
        }
    }
    pattern.push('$');
    let regex = Regex::new(&pattern).map_err(io::Error::other)?;
    let entries = match fs::read_dir(path.parent().unwrap()) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error.into()),
    };
    let mut paths = Vec::new();
    for entry in entries {
        let entry = entry?;
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if (!name.starts_with('.') || glob.starts_with('.')) && regex.is_match(&name) {
            paths.push(entry.path());
        }
    }
    paths.sort_unstable();
    Ok(paths)
}

pub(super) async fn effective(path: &str, user: Option<&str>) -> io::Result<String> {
    tokio::fs::create_dir_all("/run/sshd").await?;
    let mut args = vec!["-T", "-f", path];
    let context = user.map(|user| format!("user={user},host=localhost,addr=127.0.0.1"));
    if let Some(context) = &context {
        args.extend(["-C", context]);
    }
    run(SSHD, &args, None)
        .await
        .map_err(|error| io::Error::other(format!("读取 SSH 生效配置失败：{error}")))
}

pub(super) async fn validate_key_file(user: &str, home: &str) -> Result<(), Error> {
    validate_scope(&["AuthorizedKeysFile"]).await?;
    let settings = effective(CONFIG, Some(user)).await?;
    let expected = Path::new(home).join(".ssh/authorized_keys");
    for line in settings.lines() {
        let mut fields = line.split_whitespace();
        if fields.next() == Some("authorizedkeysfile") {
            if fields.any(|file| {
                matches!(file, ".ssh/authorized_keys" | "%h/.ssh/authorized_keys")
                    || Path::new(file) == expected
            }) {
                return Ok(());
            }
            return Err(Error::Invalid(format!(
                "账号 {user} 使用自定义 AuthorizedKeysFile，面板未写入，请人工管理该授权文件"
            )));
        }
    }
    debug_assert!(directive(&settings, "authorizedkeysfile").is_none());
    Err(Error::Invalid(format!(
        "无法确定账号 {user} 的 SSH 授权文件"
    )))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn candidate_respects_include_precedence_and_replaces_accumulating_ports() {
        let input = "# comment\nInclude=/etc/ssh/example.conf\nPort 22\nPort 2222\nPasswordAuthentication yes\nMatch User root\n    PermitRootLogin no\n";
        assert_eq!(
            patched(input, &[("Port", "2022"), ("PasswordAuthentication", "no")]),
            "# comment\nPasswordAuthentication no\nInclude=/etc/ssh/example.conf\nPort 2022\n#Port 2222\nPasswordAuthentication yes\nMatch User root\n    PermitRootLogin no\n"
        );
        assert!(
            validate_effective(
                "port 2022\nlistenaddress 127.0.0.1:22\n",
                &[("Port", "2022")],
                Some(2022)
            )
            .is_err()
        );
        assert!(
            validate_effective(
                "permitrootlogin without-password\n",
                &[(ROOT_POLICY, "prohibit-password")],
                None
            )
            .is_ok()
        );
    }
}
