use super::host::{self, Host, Linux};
use crate::{
    atomic_file::{self, ReplaceError},
    http::Ports,
    maintenance::valid_ports,
};
use regex::Regex;
use serde::{Deserialize, Serialize};
use std::{collections::BTreeSet, fs, io, path::Path, sync::LazyLock};
use tokio_util::sync::CancellationToken;

const COMMENTS: [&str; 2] = ["Elysian 面板", "面板保底"];
static PORT: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^[0-9]+(?::[0-9]+)?(?:,[0-9]+(?::[0-9]+)?)*(?:/(?:tcp|udp))?$")
        .expect("UFW port pattern")
});

#[derive(Clone)]
struct Rule {
    text: String,
    args: Vec<String>,
}

impl Rule {
    fn parse(text: &str) -> io::Result<Self> {
        let mut args = Vec::new();
        let mut word = String::new();
        let mut quote = None;
        let mut escaped = false;
        for ch in text.chars() {
            if escaped {
                word.push(ch);
                escaped = false;
            } else if ch == '\\' && quote != Some('\'') {
                escaped = true;
            } else if let Some(delimiter) = quote {
                if ch == delimiter {
                    quote = None;
                } else {
                    word.push(ch);
                }
            } else if matches!(ch, '\'' | '"') {
                quote = Some(ch);
            } else if matches!(ch, ' ' | '\t') {
                if !word.is_empty() {
                    args.push(std::mem::take(&mut word));
                }
            } else {
                word.push(ch);
            }
        }
        if !word.is_empty() {
            args.push(word);
        }
        if quote.is_some() || escaped || args.is_empty() {
            return Err(io::Error::other("防火墙规则格式无效"));
        }
        Ok(Self {
            text: text.into(),
            args,
        })
    }

    fn managed(&self) -> bool {
        self.args
            .windows(2)
            .find(|pair| pair[0] == "comment")
            .is_some_and(|pair| COMMENTS.contains(&pair[1].as_str()))
    }

    fn standard(&self) -> bool {
        matches!(&self.args[..], [allow, port, comment, _] if allow == "allow"
            && comment == "comment" && port.strip_suffix("/tcp")
                .and_then(|port| port.parse::<u16>().ok())
                .is_some_and(|port| port != 0))
    }

    fn covers(&self, port: u16) -> bool {
        let mut found = false;
        for arg in self.args.iter().take_while(|arg| *arg != "comment") {
            if !PORT.is_match(arg) {
                continue;
            }
            found = true;
            let list = arg.split_once('/').map_or(arg.as_str(), |(list, _)| list);
            for range in list.split(',') {
                let (lo, hi) = range.split_once(':').unwrap_or((range, range));
                let lo = lo.parse::<u16>().unwrap_or(0);
                let hi = hi.parse::<u16>().unwrap_or(0);
                if (lo..=hi).contains(&port) {
                    return true;
                }
            }
        }
        !found
            && self
                .args
                .get(1)
                .is_none_or(|arg| matches!(arg.as_str(), "from" | "to" | "in" | "out" | "on"))
    }

    fn relevant(&self, ports: Ports) -> bool {
        self.covers(ports.frontend_port) || self.covers(ports.backend_port)
    }

    async fn apply(&self, host: &impl Host, delete: bool) -> io::Result<()> {
        let mut args = Vec::with_capacity(self.args.len() + 2);
        if delete {
            args.extend(["--force", "delete"]);
        }
        args.extend(self.args.iter().map(String::as_str));
        host.run("ufw", &args, "").await.map(|_| ())
    }
}

async fn rules(host: &impl Host) -> io::Result<Vec<Rule>> {
    let text = host.run("ufw", &["show", "added"], "").await?;
    let mut rules = Vec::new();
    for line in text
        .lines()
        .filter_map(|line| line.trim().strip_prefix("ufw "))
    {
        let rule = Rule::parse(line)?;
        if let [action, profile, ..] = &rule.args[..]
            && action != "route"
            && !matches!(profile.as_str(), "from" | "to" | "in" | "out")
            && !PORT.is_match(profile)
        {
            let info = host
                .run("ufw", &["app", "info", profile], "")
                .await
                .map_err(|error| {
                    io::Error::other(format!("无法核对 UFW 应用配置 {profile}：{error}"))
                })?;
            let list = info
                .split_once("Ports:")
                .or_else(|| info.split_once("Port:"))
                .map(|(_, list)| list)
                .ok_or_else(|| io::Error::other(format!("UFW 应用端口格式无效：{profile}")))?;
            for port in list.split_whitespace() {
                if !PORT.is_match(port) {
                    return Err(io::Error::other(format!("UFW 应用端口格式无效：{profile}")));
                }
                rules.push(Rule::parse(&format!(
                    "{action} {port} comment 'UFW 应用配置'"
                ))?);
            }
        }
        rules.push(rule);
    }
    Ok(rules)
}

fn validate(rules: &[Rule], ports: Ports) -> io::Result<()> {
    for rule in rules.iter().filter(|rule| rule.relevant(ports)) {
        if !rule.managed() {
            return Err(io::Error::other(format!(
                "面板端口与非面板防火墙规则冲突，请先在安全页处理：{}",
                rule.text
            )));
        }
        if !rule.standard() {
            return Err(io::Error::other(format!(
                "面板端口存在共享或非标准规则，无法安全迁移：{}",
                rule.text
            )));
        }
    }
    Ok(())
}

pub(crate) async fn check(ports: Ports) -> io::Result<()> {
    let _guard = host::lock(host::LOCK, &CancellationToken::new()).await?;
    validate(&rules(&Linux).await?, ports)
}

#[derive(Deserialize, Serialize)]
struct Backup {
    ports: Ports,
    rules: Option<Vec<String>>,
}

pub(crate) async fn save(ports: Ports, path: &Path) -> io::Result<()> {
    let _guard = host::lock(host::LOCK, &CancellationToken::new()).await?;
    let rules = rules(&Linux).await?;
    validate(&rules, ports)?;
    let saved: Vec<_> = rules
        .into_iter()
        .filter(|rule| rule.managed() && rule.relevant(ports))
        .map(|rule| rule.text)
        .collect();
    let backup = Backup {
        ports,
        rules: (!saved.is_empty()).then_some(saved),
    };
    let mut data = serde_json::to_vec_pretty(&backup)?;
    data.push(b'\n');
    let path = if path.is_absolute() {
        path.to_owned()
    } else {
        std::env::current_dir()?.join(path)
    };
    atomic_file::replace(&path, &data).map_err(|error| match error {
        ReplaceError::BeforeRename(error) | ReplaceError::DirectorySync(error) => error,
    })
}

pub(crate) async fn restore(path: &Path) -> io::Result<()> {
    let backup: Backup = serde_json::from_slice(&fs::read(path)?)?;
    if !valid_ports(backup.ports) {
        return Err(io::Error::other("防火墙引导备份的端口无效"));
    }
    restore_journal(&[backup.ports], &backup.rules.unwrap_or_default()).await
}

pub(crate) async fn restore_journal(ports: &[Ports], saved: &[String]) -> io::Result<()> {
    let saved = saved
        .iter()
        .map(|line| {
            let rule = Rule::parse(line)?;
            if !ports.iter().any(|ports| rule.relevant(*ports))
                || !rule.standard()
                || !rule.managed()
            {
                return Err(io::Error::other("防火墙引导备份含非面板规则"));
            }
            Ok(rule)
        })
        .collect::<io::Result<Vec<_>>>()?;
    let _guard = host::lock(host::LOCK, &CancellationToken::new()).await?;
    let original = rules(&Linux).await?;
    restore_rules(&Linux, ports, &original, &saved).await
}

fn panel_rules(rules: &[Rule], ports: Ports) -> impl Iterator<Item = &Rule> {
    rules
        .iter()
        .filter(move |rule| rule.managed() && rule.relevant(ports))
}

pub(crate) async fn begin_maintenance(
    old: Ports,
    next: Ports,
    persist: impl FnOnce(Vec<String>) -> io::Result<()>,
) -> io::Result<()> {
    let _guard = host::lock(host::LOCK, &CancellationToken::new()).await?;
    prepare_switch(&Linux, old, next, persist).await
}

async fn prepare_switch(
    host: &impl Host,
    old: Ports,
    next: Ports,
    persist: impl FnOnce(Vec<String>) -> io::Result<()>,
) -> io::Result<()> {
    let rules = rules(host).await?;
    validate(&rules, old)?;
    validate(&rules, next)?;
    let relevant: Vec<_> = rules
        .iter()
        .filter(|rule| rule.managed() && (rule.relevant(old) || rule.relevant(next)))
        .collect();
    persist(relevant.iter().map(|rule| rule.text.clone()).collect())?;
    for rule in relevant
        .into_iter()
        .filter(|rule| rule.covers(next.backend_port))
    {
        rule.apply(host, true).await?;
    }
    Rule::parse(&format!(
        "allow {}/tcp comment '{}'",
        next.frontend_port, COMMENTS[0]
    ))?
    .apply(host, false)
    .await
}

pub(crate) async fn finish_maintenance(old: Ports, next: Ports) -> io::Result<()> {
    let _guard = host::lock(host::LOCK, &CancellationToken::new()).await?;
    complete_switch(&Linux, old, next).await
}

async fn complete_switch(host: &impl Host, old: Ports, next: Ports) -> io::Result<()> {
    let original = rules(host).await?;
    validate(&original, old)?;
    validate(&original, next)?;
    for rule in original.iter().filter(|rule| {
        rule.managed()
            && (rule.relevant(old) || rule.relevant(next))
            && !rule.covers(next.frontend_port)
    }) {
        rule.apply(host, true).await?;
    }
    verify(host, next).await?;
    if panel_rules(&rules(host).await?, old).any(|rule| !rule.covers(next.frontend_port)) {
        return Err(io::Error::other("旧面板端口规则仍然存在"));
    }
    Ok(())
}

async fn restore_rules(
    host: &impl Host,
    ports: &[Ports],
    current: &[Rule],
    saved: &[Rule],
) -> io::Result<()> {
    let select = |entries: &[Rule]| -> BTreeSet<Vec<String>> {
        entries
            .iter()
            .filter(|rule| rule.managed() && ports.iter().any(|ports| rule.relevant(*ports)))
            .map(|rule| rule.args.clone())
            .collect()
    };
    let desired = select(saved);
    let existing = select(current);
    for ports in ports {
        validate(current, *ports)?;
    }
    for rule in current
        .iter()
        .filter(|rule| existing.contains(&rule.args) && !desired.contains(&rule.args))
    {
        rule.apply(host, true).await?;
    }
    for rule in saved
        .iter()
        .filter(|rule| desired.contains(&rule.args) && !existing.contains(&rule.args))
    {
        rule.apply(host, false).await?;
    }
    if select(&rules(host).await?) != desired {
        return Err(io::Error::other("防火墙引导规则恢复回读不符"));
    }
    Ok(())
}

pub(crate) async fn bootstrap(ports: Ports) -> io::Result<()> {
    let _guard = host::lock(host::LOCK, &CancellationToken::new()).await?;
    bootstrap_rules(&Linux, ports).await
}

async fn bootstrap_rules(host: &impl Host, ports: Ports) -> io::Result<()> {
    let original = rules(host).await?;
    validate(&original, ports)?;
    let change = async {
        for rule in panel_rules(&original, ports).filter(|rule| rule.covers(ports.backend_port)) {
            rule.apply(host, true).await?;
        }
        Rule::parse(&format!(
            "allow {}/tcp comment '{}'",
            ports.frontend_port, COMMENTS[0]
        ))?
        .apply(host, false)
        .await?;
        verify(host, ports).await
    }
    .await;
    if let Err(cause) = change {
        let rollback = async {
            let current = rules(host).await?;
            restore_rules(host, &[ports], &current, &original).await
        }
        .await;
        return match rollback {
            Ok(()) => Err(cause),
            Err(error) => Err(io::Error::other(format!(
                "{cause}；引导规则恢复失败：{error}"
            ))),
        };
    }
    Ok(())
}

async fn verify(host: &impl Host, ports: Ports) -> io::Result<()> {
    let installed = rules(host).await?;
    if installed.iter().any(|rule| rule.covers(ports.backend_port)) {
        return Err(io::Error::other("后端端口仍存在防火墙规则"));
    }
    if !panel_rules(&installed, ports).any(|rule| rule.covers(ports.frontend_port)) {
        return Err(io::Error::other("前端端口放行规则未写入"));
    }
    let status = host.run("ufw", &["status", "verbose"], "").await?;
    if status.contains("Status: inactive") {
        return Ok(());
    }
    let prefix = format!("{}/tcp ", ports.frontend_port);
    let mut v4 = false;
    let mut v6 = false;
    for line in status.lines().map(str::trim).filter(|line| {
        line.starts_with(&prefix) && line.contains("ALLOW IN") && line.contains("Anywhere")
    }) {
        if line.contains("(v6)") {
            v6 = true;
        } else {
            v4 = true;
        }
    }
    let ipv6 = host.read(host::DEFAULT).await?.contains("IPV6=yes");
    if !v4 || (ipv6 && !v6) {
        return Err(io::Error::other("前端 IPv4/IPv6 放行规则未生效"));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    const PORTS: Ports = Ports {
        frontend_port: 48100,
        backend_port: 48101,
    };
    const FRONT: &str = "allow 48100/tcp comment 'Elysian 面板'";
    const BACK: &str = "allow 48101/tcp comment '面板保底'";
    const UNRELATED: &str = "allow 22/tcp comment 'SSH'";
    const RANGE: &str = "allow 48099:48101/tcp comment 'Elysian 面板'";

    struct Ufw {
        rules: Mutex<Vec<Rule>>,
        status: &'static str,
        edits: Mutex<Vec<Vec<String>>>,
    }

    impl Ufw {
        fn new(rules: &[&str], status: &'static str) -> Self {
            Self {
                rules: Mutex::new(
                    rules
                        .iter()
                        .map(|line| Rule::parse(line).unwrap())
                        .collect(),
                ),
                status,
                edits: Mutex::default(),
            }
        }

        fn lines(&self) -> Vec<String> {
            self.rules
                .lock()
                .unwrap()
                .iter()
                .map(|rule| rule.text.clone())
                .collect()
        }
    }

    impl Host for Ufw {
        async fn read(&self, path: &str) -> io::Result<String> {
            assert_eq!(path, host::DEFAULT);
            Ok("IPV6=yes\n".into())
        }

        async fn run(&self, bin: &str, args: &[&str], _: &str) -> io::Result<String> {
            assert_eq!(bin, "ufw");
            match args {
                ["show", "added"] => Ok(self
                    .lines()
                    .iter()
                    .map(|line| format!("ufw {line}\n"))
                    .collect()),
                ["status", "verbose"] => Ok(self.status.into()),
                ["app", "info", "PanelStub"] => {
                    Ok("Profile: PanelStub\nPorts:\n  48100/tcp\n".into())
                }
                _ => {
                    self.edits
                        .lock()
                        .unwrap()
                        .push(args.iter().map(ToString::to_string).collect());
                    let mut current = self.rules.lock().unwrap();
                    if let ["--force", "delete", args @ ..] = args {
                        current.retain(|rule| rule.args != args);
                    } else if let [action, port, "comment", comment] = args {
                        current.retain(|rule| rule.args != args);
                        current.push(
                            Rule::parse(&format!("{action} {port} comment '{comment}'")).unwrap(),
                        );
                    } else {
                        return Err(io::Error::other("unexpected rule"));
                    }
                    Ok(String::new())
                }
            }
        }
    }

    #[tokio::test]
    async fn switching_ports_journals_rules_before_touching_either_listener() {
        let host = Ufw::new(&[UNRELATED, FRONT], "Status: inactive\n");
        let swapped = Ports {
            frontend_port: PORTS.backend_port,
            backend_port: PORTS.frontend_port,
        };
        let persist = |saved: Vec<String>| {
            assert_eq!(saved, [FRONT]);
            assert!(host.edits.lock().unwrap().is_empty());
            Err(io::Error::other("journal unavailable"))
        };
        assert!(
            prepare_switch(&host, PORTS, swapped, persist)
                .await
                .is_err()
        );
        assert_eq!(host.lines(), [UNRELATED, FRONT]);
        prepare_switch(&host, PORTS, swapped, |_| Ok(()))
            .await
            .unwrap();
        complete_switch(&host, PORTS, swapped).await.unwrap();
        assert_eq!(
            host.lines(),
            [UNRELATED, "allow 48101/tcp comment 'Elysian 面板'"]
        );
        let current = rules(&host).await.unwrap();
        restore_rules(
            &host,
            &[PORTS, swapped],
            &current,
            &[Rule::parse(FRONT).unwrap()],
        )
        .await
        .unwrap();
        assert_eq!(host.lines(), [UNRELATED, FRONT]);
    }

    #[tokio::test]
    async fn bootstrap_removes_only_backend_and_does_not_enable_ufw() {
        let host = Ufw::new(&[UNRELATED, BACK], "Status: inactive\n");
        bootstrap_rules(&host, PORTS).await.unwrap();
        assert_eq!(host.lines(), [UNRELATED, FRONT]);
        assert_eq!(host.edits.lock().unwrap().len(), 2);
    }

    #[tokio::test]
    async fn missing_ipv6_readback_restores_the_original_managed_rules() {
        let host = Ufw::new(
            &[UNRELATED, BACK],
            "Status: active\n48100/tcp ALLOW IN Anywhere",
        );
        let error = bootstrap_rules(&host, PORTS).await.unwrap_err();
        assert!(error.to_string().contains("IPv4/IPv6"));
        assert_eq!(host.lines(), [UNRELATED, BACK]);
        assert_eq!(host.edits.lock().unwrap().len(), 4);
    }

    #[tokio::test]
    async fn shared_and_application_rules_block_changes_before_the_first_write() {
        for rule in [RANGE, "allow PanelStub"] {
            let host = Ufw::new(&[rule], "Status: inactive\n");
            assert!(bootstrap_rules(&host, PORTS).await.is_err());
            assert!(host.edits.lock().unwrap().is_empty());
        }
    }

    #[tokio::test]
    async fn restoration_preserves_unrelated_rules_and_checks_final_state() {
        let host = Ufw::new(&[UNRELATED, FRONT], "Status: inactive\n");
        let current = rules(&host).await.unwrap();
        restore_rules(&host, &[PORTS], &current, &[Rule::parse(BACK).unwrap()])
            .await
            .unwrap();
        assert_eq!(host.lines(), [UNRELATED, BACK]);
    }

    #[tokio::test]
    async fn restoration_rejects_a_port_claimed_by_an_external_rule() {
        let external = "allow 48101/tcp comment '外部规则'";
        let host = Ufw::new(&[FRONT, external], "Status: inactive\n");
        let current = rules(&host).await.unwrap();
        assert!(
            restore_rules(&host, &[PORTS], &current, &[Rule::parse(BACK).unwrap()])
                .await
                .is_err()
        );
        assert_eq!(host.lines(), [FRONT, external]);
        assert!(host.edits.lock().unwrap().is_empty());
    }
}
