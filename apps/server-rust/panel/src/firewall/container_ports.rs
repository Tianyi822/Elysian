use super::{
    host::{self, Host, Linux},
    kernel::{Action, Kernel, join},
    projection::{Existing, existing_policy, project},
};
use crate::{
    docker::{Engine, PublishedPort},
    task_records::{self, hex_id},
};
use nix::{fcntl::OFlag, unistd::geteuid};
use regex::Regex;
use serde::{Deserialize, Serialize};
use std::{
    collections::HashSet,
    fs::OpenOptions,
    io::{self, Read},
    net::IpAddr,
    os::unix::fs::{MetadataExt, OpenOptionsExt},
    path::{Path, PathBuf},
    sync::LazyLock,
    time::Duration,
};
use tokio::{sync::Mutex, time::timeout};
use tokio_util::sync::CancellationToken;

const PREFIX: &str = "Elysian Docker v4 ";
const MAX_LEDGER: u64 = 2 << 20;
const MAX_RULES: usize = 200;
static MARKER: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^Elysian Docker v4 [0-9a-f]{8}(-[0-9a-f]{4}){3}-[0-9a-f]{12}$")
        .expect("ownership marker")
});

pub(super) fn owned_comment(comment: &str) -> bool {
    MARKER.is_match(comment)
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
struct Ownership {
    binding: PublishedPort,
    comment: String,
}

impl Ownership {
    fn present(&self, raw: &str) -> bool {
        let PublishedPort {
            protocol,
            host_port: port,
            ..
        } = &self.binding;
        let marker: String = self
            .comment
            .bytes()
            .map(|byte| format!("{byte:02x}"))
            .collect();
        let tuple = format!(
            "### tuple ### allow {protocol} {port} 0.0.0.0/0 any 0.0.0.0/0 in comment={marker}"
        );
        let rule = format!("-A ufw-user-input -p {protocol} --dport {port} -j ACCEPT");
        let mut previous = "";
        let mut matches = 0;
        for line in raw.lines() {
            if line == rule {
                if previous != tuple {
                    return false;
                }
                matches += 1;
            }
            previous = line;
        }
        matches == 1
    }

    fn args<'a>(&'a self, port: &'a str) -> [&'a str; 8] {
        [
            "allow",
            "from",
            "0.0.0.0/0",
            "to",
            "any",
            "port",
            port,
            "proto",
        ]
    }

    async fn provision<H: Host>(&self, host: &H) -> io::Result<()> {
        let port = self.binding.host_port.to_string();
        let mut args = self.args(&port).to_vec();
        args.extend([self.binding.protocol.as_str(), "comment", &self.comment]);
        let change = host.run("ufw", &args, "").await;
        let fact = host.read(host::USER).await;
        match (change, fact) {
            (Ok(_), Ok(raw)) if self.present(&raw) => Ok(()),
            (Ok(_), Ok(_)) => Err(io::Error::other("未能回读本次新增的放行规则")),
            (change, fact) => Err(join(change.err(), fact.err())),
        }
    }

    async fn release<H: Host>(&self, host: &H) -> io::Result<()> {
        if !self.present(&host.read(host::USER).await?) {
            return Ok(());
        }
        let port = self.binding.host_port.to_string();
        let mut args = vec!["delete"];
        args.extend(self.args(&port));
        args.push(&self.binding.protocol);
        host.run("ufw", &args, "").await?;
        if self.present(&host.read(host::USER).await?) {
            return Err(io::Error::other("Docker 放行规则删除结果未确认"));
        }
        Ok(())
    }
}

pub(crate) struct ContainerFirewall {
    engine: Engine,
    ledger: PathBuf,
    kernel: Mutex<Kernel>,
    host: Linux,
}

impl ContainerFirewall {
    pub(crate) fn new(engine: Engine, root: &Path) -> Self {
        Self {
            engine,
            ledger: root.join("data/docker-firewall-ownership.json"),
            kernel: Mutex::new(Kernel::new(
                Path::new("/proc/sys/net/ipv6/conf/all").exists(),
            )),
            host: Linux,
        }
    }

    pub(crate) async fn allow(&self, binding: &PublishedPort) -> (&'static str, String) {
        if !valid(binding) {
            return ("skipped", "此绑定不支持自动放行".into());
        }
        let mut kernel = self.kernel.lock().await;
        if !matches!(super::installed(), Ok(true)) {
            return ("unknown", "无法确认宿主 Docker 防火墙已接管".into());
        }
        let _guard = match host::lock(host::LOCK, &CancellationToken::new()).await {
            Ok(guard) => guard,
            Err(error) => return ("failed", error.to_string()),
        };
        let mut intent_written = false;
        let result = self.provision(binding, &mut intent_written).await;
        let sync = kernel.reconcile(&self.host, Action::Sync).await;
        match (result, sync) {
            (Ok((state, detail)), Ok(())) => (state, detail.into()),
            (result, synchronization) => {
                let existing = result.as_ref().is_ok_and(|(state, _)| *state == "existing");
                let fault = synchronization.err().map(|error| {
                    io::Error::other(format!(
                        "Docker 防火墙同步未确认，请同步规则后重试：{error}"
                    ))
                });
                let error = join(result.err(), fault);
                (
                    if intent_written || existing {
                        "unknown"
                    } else {
                        "failed"
                    },
                    error.to_string(),
                )
            }
        }
    }

    async fn provision(
        &self,
        binding: &PublishedPort,
        intent_written: &mut bool,
    ) -> io::Result<(&'static str, &'static str)> {
        let live = self.engine.running_ports().await;
        if !live.is_ok_and(|live| {
            live.into_iter().any(|mut port| {
                port.container_name.clear();
                &port == binding
            })
        }) {
            return Ok(("unknown", "Docker 当前发布端口与创建请求不一致"));
        }
        let (user, before, conf) = tokio::try_join!(
            self.host.read(host::USER),
            self.host.read(host::BEFORE),
            self.host.read(host::CONF)
        )?;
        let rules = project(&user, &before, false)?;
        match existing_policy(&rules, binding.host_port, &binding.protocol) {
            Existing::Grant => return Ok(("existing", "")),
            Existing::Conditional => return Ok(("skipped", "保留已有的来源限制、拒绝或限连策略")),
            Existing::None => (),
        }
        let count = user
            .lines()
            .filter(|line| {
                line.starts_with("### tuple ### ")
                    && line
                        .split_ascii_whitespace()
                        .nth(5)
                        .is_some_and(|port| port != "any")
                    && line.split_ascii_whitespace().nth(9).is_some()
            })
            .count();
        if count >= MAX_RULES {
            return Err(io::Error::other("端口规则已达上限"));
        }
        let mut rows = load(&self.ledger)?;
        let row = Ownership {
            binding: binding.clone(),
            comment: format!("{PREFIX}{}", crate::random_id::uuid_v4()?),
        };
        rows.push(row.clone());
        // Persist intent before touching UFW, including if the command result is lost.
        save(&self.ledger, &rows)?;
        *intent_written = true;
        row.provision(&self.host).await?;
        Ok((
            "added",
            if host::setting(&conf, "ENABLED") == "no" {
                "放行规则已保存，防火墙当前关闭"
            } else {
                ""
            },
        ))
    }

    pub(crate) async fn reconcile(&self, max: Duration) -> io::Result<()> {
        let mut kernel = self.kernel.lock().await;
        let rows = load(&self.ledger)?;
        if rows.is_empty() {
            return Ok(());
        }
        let ids = timeout(max, self.engine.firewall_inventory(false))
            .await
            .map_err(io::Error::other)??
            .0;
        if rows
            .iter()
            .all(|row| ids.contains(&row.binding.container_id))
        {
            return Ok(());
        }
        if !super::installed()? {
            // During installation or rollback the ledger is still needed once ownership is verified.
            return Err(io::Error::other("无法确认宿主 Docker 防火墙已接管"));
        }
        let _guard = host::lock(host::LOCK, &CancellationToken::new()).await?;
        let result = async {
            let (ids, bindings) = timeout(max, self.engine.firewall_inventory(true))
                .await
                .map_err(io::Error::other)??;
            release_orphans(&self.host, &self.ledger, rows, &ids, &bindings).await
        }
        .await;
        let sync = kernel.reconcile(&self.host, Action::Sync).await;
        match (result, sync) {
            (Ok(()), Ok(())) => Ok(()),
            (result, sync) => Err(join(result.err(), sync.err())),
        }
    }

    pub(crate) async fn transfer(
        &self,
        old: &str,
        next: &str,
        bindings: &[PublishedPort],
    ) -> io::Result<()> {
        if !hex_id(old) || !hex_id(next) || old == next {
            return Err(io::Error::other("Docker 防火墙规则转移身份无效"));
        }
        let _serialize = self.kernel.lock().await;
        let mut rows = load(&self.ledger)?;
        if transfer_rows(&mut rows, old, next, bindings) {
            save(&self.ledger, &rows)?;
        }
        Ok(())
    }
}

async fn release_orphans<H: Host>(
    host: &H,
    ledger: &Path,
    rows: Vec<Ownership>,
    ids: &HashSet<String>,
    bindings: &[PublishedPort],
) -> io::Result<()> {
    let count = rows.len();
    let mut retained = Vec::with_capacity(count);
    let mut faults = None;
    for row in rows {
        if ids.contains(&row.binding.container_id) {
            retained.push(row);
            continue;
        }
        if !shared_binding(&row.binding, bindings)
            && let Err(error) = row.release(host).await
        {
            faults = Some(join(faults, Some(error)));
            retained.push(row);
        }
    }
    if retained.len() != count
        && let Err(error) = save(ledger, &retained)
    {
        faults = Some(join(faults, Some(error)));
    }
    faults.map_or(Ok(()), Err)
}

fn shared_binding(binding: &PublishedPort, existing: &[PublishedPort]) -> bool {
    existing.iter().any(|row| {
        row.host_port == binding.host_port
            && row.protocol == binding.protocol
            && (row.host_ip.is_empty()
                || row
                    .host_ip
                    .parse::<IpAddr>()
                    .is_ok_and(|ip| ip.to_canonical().is_ipv4()))
    })
}

fn transfer_rows(
    rows: &mut [Ownership],
    old: &str,
    next: &str,
    bindings: &[PublishedPort],
) -> bool {
    let mut changed = false;
    for row in rows
        .iter_mut()
        .filter(|row| row.binding.container_id == old)
    {
        let mut binding = row.binding.clone();
        binding.container_id = next.into();
        if bindings.contains(&binding) {
            row.binding = binding;
            changed = true;
        }
    }
    changed
}

fn valid(row: &PublishedPort) -> bool {
    hex_id(&row.container_id)
        && row.host_ip == "0.0.0.0"
        && row.host_port != 0
        && row.container_port != 0
        && matches!(row.protocol.as_str(), "tcp" | "udp")
}

fn load(path: &Path) -> io::Result<Vec<Ownership>> {
    let file = match OpenOptions::new()
        .read(true)
        .custom_flags((OFlag::O_NOFOLLOW | OFlag::O_NONBLOCK).bits())
        .open(path)
    {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error),
    };
    let info = file.metadata()?;
    if !info.is_file()
        || info.uid() != geteuid().as_raw()
        || info.mode() & 0o077 != 0
        || info.nlink() != 1
        || info.len() > MAX_LEDGER
    {
        return Err(io::Error::other("Docker 防火墙规则归属账本权限无效"));
    }
    let mut data = Vec::new();
    file.take(MAX_LEDGER + 1).read_to_end(&mut data)?;
    if data.len() as u64 > MAX_LEDGER {
        return Err(io::Error::other("Docker 防火墙规则归属账本过大"));
    }
    let rows: Vec<Ownership> = serde_json::from_slice::<Option<_>>(&data)?.unwrap_or_default();
    let mut seen = HashSet::new();
    if rows.iter().any(|row| {
        !valid(&row.binding) || !MARKER.is_match(&row.comment) || !seen.insert(&row.comment)
    }) {
        return Err(io::Error::other("Docker 防火墙规则归属记录无效"));
    }
    Ok(rows)
}

fn save(path: &Path, rows: &[Ownership]) -> io::Result<()> {
    task_records::write(path, &serde_json::to_vec(rows)?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{fs, sync::Mutex};

    const OLD: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    const NEXT: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
    const COMMENT: &str = "Elysian Docker v4 aaaaaaaa-bbbb-4ccc-addd-eeeeeeeeeeee";

    fn original() -> Ownership {
        Ownership {
            binding: PublishedPort {
                container_id: OLD.into(),
                container_name: String::new(),
                host_ip: "0.0.0.0".into(),
                host_port: 18080,
                container_port: 80,
                protocol: "tcp".into(),
            },
            comment: COMMENT.into(),
        }
    }

    struct Fake {
        user: Mutex<String>,
        actions: Mutex<Vec<String>>,
    }

    impl Host for Fake {
        async fn read(&self, path: &str) -> io::Result<String> {
            assert_eq!(path, host::USER);
            Ok(self.user.lock().unwrap().clone())
        }
        async fn run(&self, name: &str, args: &[&str], _: &str) -> io::Result<String> {
            assert_eq!(name, "ufw");
            self.actions.lock().unwrap().push(args.join(" "));
            let mut raw = self.user.lock().unwrap();
            *raw = match args[0] {
                "allow" => {
                    let comment: String = args
                        .last()
                        .unwrap()
                        .bytes()
                        .map(|byte| format!("{byte:02x}"))
                        .collect();
                    format!(
                        ":ufw-user-input - [0:0]\n### tuple ### allow tcp 18080 0.0.0.0/0 any 0.0.0.0/0 in comment={comment}\n-A ufw-user-input -p tcp --dport 18080 -j ACCEPT\nCOMMIT"
                    )
                }
                "delete" => ":ufw-user-input - [0:0]\nCOMMIT".into(),
                _ => unreachable!(),
            };
            Ok(String::new())
        }
    }

    struct Scratch(PathBuf);
    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[tokio::test]
    async fn go_ledger_survives_transfer_and_owned_cleanup_preserves_shared_and_edited_rules() {
        for mode in ["owned", "shared", "edited", "duplicate"] {
            let root = Scratch(std::env::temp_dir().join(format!(
                "ely-ownership-{}",
                crate::random_id::uuid_v4().unwrap()
            )));
            fs::create_dir(&root.0).unwrap();
            let ledger = root.0.join("ownership.json");
            let raw = format!(
                r#"[{{"binding":{{"containerId":"{OLD}","containerName":"","hostIp":"0.0.0.0","hostPort":18080,"containerPort":80,"protocol":"tcp"}},"comment":"{COMMENT}"}}]"#
            );
            task_records::write(&ledger, raw.as_bytes()).unwrap();
            let mut rows = load(&ledger).unwrap();
            assert_eq!(rows, [original()]);
            let host = Fake {
                user: Mutex::default(),
                actions: Mutex::default(),
            };
            rows[0].provision(&host).await.unwrap();
            let mut candidate = rows[0].binding.clone();
            candidate.container_id = NEXT.into();
            assert!(transfer_rows(
                &mut rows,
                OLD,
                NEXT,
                std::slice::from_ref(&candidate)
            ));
            assert!(!transfer_rows(
                &mut rows,
                OLD,
                NEXT,
                std::slice::from_ref(&candidate)
            ));
            save(&ledger, &rows).unwrap();
            let known = HashSet::from([NEXT.to_owned()]);
            release_orphans(&host, &ledger, load(&ledger).unwrap(), &known, &[])
                .await
                .unwrap();
            assert_eq!(host.actions.lock().unwrap().len(), 1);
            let mut other_bindings = Vec::new();
            match mode {
                "shared" => {
                    candidate.host_ip = "::ffff:0.0.0.0".into();
                    other_bindings.push(candidate);
                }
                "edited" => {
                    let mut raw = host.user.lock().unwrap();
                    *raw = raw.replace("comment=", "comment=6d616e75616c");
                }
                "duplicate" => host
                    .user
                    .lock()
                    .unwrap()
                    .push_str("\n-A ufw-user-input -p tcp --dport 18080 -j ACCEPT"),
                _ => (),
            }
            release_orphans(
                &host,
                &ledger,
                load(&ledger).unwrap(),
                &HashSet::new(),
                &other_bindings,
            )
            .await
            .unwrap();
            assert!(load(&ledger).unwrap().is_empty());
            let actions = host.actions.lock().unwrap();
            if mode == "owned" {
                assert_eq!(
                    actions[1],
                    "delete allow from 0.0.0.0/0 to any port 18080 proto tcp"
                );
            } else {
                assert_eq!(actions.len(), 1, "{mode}");
            }
        }
    }
}
