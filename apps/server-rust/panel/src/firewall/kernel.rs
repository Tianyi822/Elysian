use super::{
    host::{self, Host},
    projection::{ESTABLISHED, project},
};
use sha2::{Digest, Sha256};
use std::{collections::HashMap, io};

pub(super) const INPUT: &str = "ELYSIAN-DOCKER-IN";
const USER_CHAIN: &str = "DOCKER-USER";
const OWNER: &str = "ELYSIAN-DOCKER-UFW";
const ENTRY: &str = "-m conntrack --ctstate DNAT --ctdir ORIGINAL -m comment --comment ELYSIAN-DOCKER-UFW -j ELYSIAN-DOCKER-IN";
const USER_JUMP: &str = "-j DOCKER-USER";

#[derive(Default, PartialEq, Eq)]
struct Filter {
    has_input: bool,
    forward: Vec<String>,
    docker: Vec<String>,
    input: Vec<String>,
}

impl Filter {
    fn read(raw: &str) -> Self {
        let mut filter = Self::default();
        for line in raw.lines() {
            if line == "-N ELYSIAN-DOCKER-IN" {
                filter.has_input = true;
            } else if let Some(rule) = line.strip_prefix("-A FORWARD ") {
                filter.forward.push(rule.to_owned());
            } else if let Some(rule) = line.strip_prefix("-A DOCKER-USER ") {
                filter.docker.push(rule.to_owned());
            } else if let Some(rule) = line.strip_prefix("-A ELYSIAN-DOCKER-IN ") {
                filter.input.push(rule.to_owned());
            }
        }
        filter
    }

    fn owned(&self) -> bool {
        entries(&self.docker) != 0
            || entries(&self.forward) != 0
            || self
                .input
                .last()
                .is_some_and(|rule| rule.starts_with("-m comment --comment ELYSIAN-DOCKER-UFW-"))
    }

    fn matches(&self, rules: &[String]) -> bool {
        if rules.is_empty() {
            return !self.has_input && entries(&self.forward) == 0 && entries(&self.docker) == 0;
        }
        if !self.has_input || self.input.len() != rules.len() || self.input.last() != rules.last() {
            return false;
        }
        match self.forward.first().map(String::as_str) {
            Some(USER_JUMP) => {
                self.docker.first().is_some_and(|rule| rule == ENTRY)
                    && entries(&self.docker) == 1
                    && entries(&self.forward) == 0
            }
            Some(ENTRY) => entries(&self.forward) == 1 && entries(&self.docker) == 0,
            _ => false,
        }
    }

    fn batch(&self, desired: &[String], restore: Option<&Self>) -> String {
        let mut batch = vec!["*filter".to_owned()];
        if self.has_input {
            batch.push(format!("-F {INPUT}"));
        }
        for (chain, rules) in [(USER_CHAIN, &self.docker), ("FORWARD", &self.forward)] {
            batch.extend(
                rules
                    .iter()
                    .filter(|rule| *rule == ENTRY)
                    .map(|rule| format!("-D {chain} {rule}")),
            );
        }
        let input = restore.map_or(desired, |source| &source.input);
        if input.is_empty() && !restore.is_some_and(|source| source.has_input) {
            if self.has_input {
                batch.push(format!("-X {INPUT}"));
            }
        } else {
            if !self.has_input {
                batch.push(format!("-N {INPUT}"));
            }
            batch.extend(input.iter().map(|rule| format!("-A {INPUT} {rule}")));
            if let Some(restore) = restore {
                for (chain, rules) in [(USER_CHAIN, &restore.docker), ("FORWARD", &restore.forward)]
                {
                    batch.extend(
                        rules
                            .iter()
                            .enumerate()
                            .filter(|(_, rule)| *rule == ENTRY)
                            .map(|(offset, rule)| format!("-I {chain} {} {rule}", offset + 1)),
                    );
                }
            } else {
                let chain = if self.forward.first().is_some_and(|rule| rule == USER_JUMP) {
                    USER_CHAIN
                } else {
                    "FORWARD"
                };
                batch.push(format!("-I {chain} 1 {ENTRY}"));
            }
        }
        batch.extend(["COMMIT".into(), String::new()]);
        batch.join("\n")
    }
}

fn entries(rules: &[String]) -> usize {
    rules.iter().filter(|rule| *rule == ENTRY).count()
}

fn stamp(mut rules: Vec<String>) -> Vec<String> {
    let hash = Sha256::digest(rules.join("\n"));
    *rules.last_mut().expect("default verdict") =
        format!("-m comment --comment {OWNER}-{hash:x} -j DROP");
    rules
}

const FAMILY: [(&str, &str, &str, &str); 2] = [
    ("iptables", "iptables-restore", host::USER, host::BEFORE),
    (
        "ip6tables",
        "ip6tables-restore",
        "/etc/ufw/user6.rules",
        "/etc/ufw/before6.rules",
    ),
];

pub(super) struct Kernel {
    ipv6: bool,
    cache: HashMap<&'static str, Vec<String>>,
}

struct Plan {
    binary: &'static str,
    restore: &'static str,
    prior: Filter,
    rules: Vec<String>,
    batch: String,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Action {
    Sync,
    TestExisting,
    TestInitial,
    Remove,
    Restrict,
}

impl Kernel {
    pub(super) fn new(ipv6: bool) -> Self {
        Self {
            ipv6,
            cache: HashMap::new(),
        }
    }

    pub(super) async fn verified(&mut self, host: &impl Host) -> io::Result<bool> {
        let (plans, fault) = self.plans(host, Action::TestExisting).await?;
        Ok(plans.is_empty() && fault.is_none())
    }

    pub(super) async fn reconcile<H: Host>(&mut self, host: &H, action: Action) -> io::Result<()> {
        let (plans, projection) = self.plans(host, action).await?;
        if matches!(action, Action::TestExisting | Action::TestInitial) {
            if let Some(error) = projection {
                return Err(error);
            }
            return test(host, &plans).await;
        }
        let applied = self.apply(host, &plans).await;
        if let Err(error) = applied {
            if action == Action::Sync {
                let fallback = match self.plans(host, Action::Restrict).await {
                    Ok((restricted, _)) => self.apply(host, &restricted).await,
                    Err(error) => Err(error),
                };
                return Err(join(projection, Some(join(Some(error), fallback.err()))));
            }
            return Err(join(projection, Some(error)));
        }
        projection.map_or(Ok(()), Err)
    }

    async fn plans<H: Host>(
        &mut self,
        host: &H,
        action: Action,
    ) -> io::Result<(Vec<Plan>, Option<io::Error>)> {
        let immediate = matches!(action, Action::TestExisting | Action::TestInitial);
        let (mut active, mut restrict, mut ipv6) = (false, action == Action::Restrict, false);
        let mut faults = None;
        if action != Action::Remove {
            let configuration = async {
                let (ufw, defaults) =
                    tokio::try_join!(host.read(host::CONF), host.read(host::DEFAULT))?;
                let active = match host::setting(&ufw, "ENABLED") {
                    "yes" => true,
                    "no" => false,
                    _ => return Err(io::Error::other("无法确认 UFW 启停配置")),
                };
                if host::setting(&defaults, "MANAGE_BUILTINS") == "yes" {
                    return Err(io::Error::other(
                        "UFW MANAGE_BUILTINS=yes 会清空 Docker 所依赖的转发链",
                    ));
                }
                Ok((active, host::setting(&defaults, "IPV6") != "no"))
            };
            match configuration.await {
                Ok((enabled, v6)) => {
                    active = enabled;
                    ipv6 = v6;
                }
                Err(error) if immediate => return Err(error),
                Err(error) => {
                    active = true;
                    restrict = true;
                    faults = Some(error);
                }
            }
        }
        let mut plans = Vec::new();
        for (index, (binary, restore, user, before)) in FAMILY
            .iter()
            .copied()
            .take(if self.ipv6 { 2 } else { 1 })
            .enumerate()
        {
            let current = filter(host, binary).await?;
            if current.has_input && !current.owned() {
                return Err(io::Error::other(format!(
                    "{binary} 已有无法确认归属的 {INPUT} 链"
                )));
            }
            if action == Action::TestInitial && current.owned() {
                return Err(io::Error::other(format!(
                    "{binary} 已存在 Docker 防火墙接管规则，请先确认原管理组件"
                )));
            }
            let mut rules = Vec::new();
            if active {
                rules = vec![ESTABLISHED.into(), "-j DROP".into()];
                if !restrict && (index == 0 || ipv6) {
                    let result = async {
                        let (user, before) = tokio::try_join!(host.read(user), host.read(before))?;
                        project(&user, &before, index == 1)
                    };
                    match result.await {
                        Ok(projected) => rules = projected,
                        Err(error) if immediate => return Err(error),
                        Err(error) => faults = Some(join(faults, Some(error))),
                    }
                }
                rules = stamp(rules);
            }
            let known = self.cache.get(binary);
            let changed = known.is_some_and(|old| {
                !old.is_empty() && old.last() == current.input.last() && *old != current.input
            });
            if current.matches(&rules) && !changed {
                self.cache.insert(binary, current.input);
                continue;
            }
            let batch = current.batch(&rules, None);
            plans.push(Plan {
                binary,
                restore,
                prior: current,
                rules,
                batch,
            });
        }
        Ok((plans, faults))
    }

    async fn apply<H: Host>(&mut self, host: &H, plans: &[Plan]) -> io::Result<()> {
        test(host, plans).await?;
        for (index, plan) in plans.iter().enumerate() {
            let result = async {
                host.run(plan.restore, &["-w", "5", "--noflush"], &plan.batch)
                    .await?;
                let fresh = filter(host, plan.binary).await?;
                if !fresh.matches(&plan.rules) {
                    return Err(io::Error::other(format!(
                        "{} 回读未确认 Docker 规则或跳转顺序",
                        plan.binary
                    )));
                }
                self.cache.insert(plan.binary, fresh.input);
                Ok(())
            }
            .await;
            if let Err(error) = result {
                let mut fault = Some(error);
                for rollback in plans[..=index].iter().rev() {
                    let restored = async {
                        let fresh = filter(host, rollback.binary).await?;
                        if fresh.has_input && !fresh.owned() {
                            return Err(io::Error::other("无法确认待恢复的 Docker 链归属"));
                        }
                        let batch = fresh.batch(&[], Some(&rollback.prior));
                        host.run(rollback.restore, &["-w", "5", "--noflush"], &batch)
                            .await?;
                        if filter(host, rollback.binary).await? != rollback.prior {
                            return Err(io::Error::other("回读未确认 Docker 防火墙恢复结果"));
                        }
                        Ok(())
                    }
                    .await;
                    self.cache.remove(rollback.binary);
                    if let Err(error) = restored {
                        fault = Some(join(fault, Some(error)));
                    }
                }
                return Err(fault.expect("apply failed"));
            }
        }
        Ok(())
    }
}

async fn filter<H: Host>(host: &H, binary: &str) -> io::Result<Filter> {
    host.run(binary, &["-w", "5", "-S"], "")
        .await
        .map(|raw| Filter::read(&raw))
}

async fn test<H: Host>(host: &H, plans: &[Plan]) -> io::Result<()> {
    for plan in plans {
        host.run(
            plan.restore,
            &["-w", "5", "--noflush", "--test"],
            &plan.batch,
        )
        .await
        .map_err(|error| io::Error::other(format!("验证 Docker 防火墙内核批次失败：{error}")))?;
    }
    Ok(())
}

pub(super) fn join(left: Option<io::Error>, right: Option<io::Error>) -> io::Error {
    match (left, right) {
        (Some(left), Some(right)) => io::Error::other(format!("{left}；{right}")),
        (Some(error), None) | (None, Some(error)) => error,
        (None, None) => unreachable!("one firewall error is required"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{collections::BTreeMap, sync::Mutex};

    const ADMIN: &str = "-i eth0 -j ACCEPT";
    const EXISTING: &str = "-s 192.0.2.5/32 -j DROP";

    struct System {
        state: Mutex<State>,
        malformed: bool,
    }

    struct State {
        filter: BTreeMap<&'static str, Filter>,
        commands: Vec<(&'static str, &'static str)>,
        fail_next_v6: bool,
    }

    impl System {
        fn new(malformed: bool, fail_next_v6: bool) -> Self {
            let mut filter = BTreeMap::new();
            for family in ["iptables", "ip6tables"] {
                filter.insert(
                    family,
                    Filter {
                        forward: vec![USER_JUMP.into(), ADMIN.into()],
                        docker: vec![EXISTING.into()],
                        ..Filter::default()
                    },
                );
            }
            Self {
                state: Mutex::new(State {
                    filter,
                    commands: Vec::new(),
                    fail_next_v6,
                }),
                malformed,
            }
        }
    }

    impl Host for System {
        async fn read(&self, path: &str) -> io::Result<String> {
            let content = match path {
                host::CONF => "ENABLED=yes".into(),
                host::DEFAULT => "IPV6=yes".into(),
                host::USER | "/etc/ufw/user6.rules" => {
                    let family = if path == host::USER { "ufw" } else { "ufw6" };
                    let condition = if self.malformed {
                        "-m unsupported"
                    } else {
                        "-p tcp --dport 18080"
                    };
                    format!(
                        ":{family}-user-input - [0:0]\n-A {family}-user-input {condition} -j ACCEPT\nCOMMIT"
                    )
                }
                host::BEFORE | "/etc/ufw/before6.rules" => String::new(),
                _ => unreachable!(),
            };
            Ok(content)
        }

        async fn run(&self, binary: &str, args: &[&str], input: &str) -> io::Result<String> {
            let mut data = self.state.lock().unwrap();
            let family = if binary.starts_with("ip6") {
                "ip6tables"
            } else {
                "iptables"
            };
            let phase = if binary == family {
                "read"
            } else if args.contains(&"--test") {
                "test"
            } else {
                "apply"
            };
            data.commands.push((family, phase));
            match phase {
                "test" => {
                    assert!(input.ends_with("COMMIT\n"));
                    Ok(String::new())
                }
                "read" => {
                    let current = &data.filter[family];
                    let mut rules = if current.has_input {
                        vec![format!("-N {INPUT}")]
                    } else {
                        Vec::new()
                    };
                    for (chain, rows) in [
                        ("FORWARD", &current.forward),
                        (USER_CHAIN, &current.docker),
                        (INPUT, &current.input),
                    ] {
                        rules.extend(rows.iter().map(|rule| format!("-A {chain} {rule}")));
                    }
                    Ok(rules.join("\n"))
                }
                _ => {
                    let installed = data.filter.get_mut(family).unwrap();
                    for line in input.lines().skip(1).take_while(|line| *line != "COMMIT") {
                        let (operation, rest) = line.split_once(' ').unwrap();
                        let (chain, args) = rest.split_once(' ').unwrap_or((rest, ""));
                        let rules = match chain {
                            "FORWARD" => &mut installed.forward,
                            USER_CHAIN => &mut installed.docker,
                            INPUT => &mut installed.input,
                            _ => unreachable!(),
                        };
                        match operation {
                            "-N" => installed.has_input = true,
                            "-F" => rules.clear(),
                            "-X" => installed.has_input = false,
                            "-A" => rules.push(args.into()),
                            "-D" => {
                                rules.remove(rules.iter().position(|rule| rule == args).unwrap());
                            }
                            "-I" => {
                                let (index, rule) = args.split_once(' ').unwrap();
                                rules.insert(index.parse::<usize>().unwrap() - 1, rule.into());
                            }
                            _ => unreachable!(),
                        }
                    }
                    if family == "ip6tables" && data.fail_next_v6 {
                        data.fail_next_v6 = false;
                        return Err(io::Error::other("IPv6 commit response lost"));
                    }
                    Ok(String::new())
                }
            }
        }
    }

    #[tokio::test]
    async fn failed_second_family_rolls_back_both_and_applies_restrictive_policy() {
        let host = System::new(false, true);
        let mut kernel = Kernel::new(true);
        assert!(
            kernel
                .reconcile(&host, Action::Sync)
                .await
                .unwrap_err()
                .to_string()
                .contains("IPv6 commit response lost")
        );
        {
            let data = host.state.lock().unwrap();
            assert_eq!(
                &data.commands[..4],
                &[
                    ("iptables", "read"),
                    ("ip6tables", "read"),
                    ("iptables", "test"),
                    ("ip6tables", "test")
                ]
            );
            for filter in data.filter.values() {
                assert_eq!(filter.forward, [USER_JUMP, ADMIN]);
                assert_eq!(filter.docker, [ENTRY, EXISTING]);
                assert_eq!(
                    filter.input,
                    stamp(vec![ESTABLISHED.into(), "-j DROP".into()])
                );
            }
        }
        kernel.reconcile(&host, Action::Sync).await.unwrap();
        for filter in host.state.lock().unwrap().filter.values() {
            assert!(
                filter
                    .input
                    .iter()
                    .any(|rule| rule.contains("--ctorigdstport 18080"))
            );
        }
        kernel.reconcile(&host, Action::Remove).await.unwrap();
        for filter in host.state.lock().unwrap().filter.values() {
            assert!(!filter.has_input);
            assert_eq!(filter.forward, [USER_JUMP, ADMIN]);
            assert_eq!(filter.docker, [EXISTING]);
        }
    }

    #[tokio::test]
    async fn read_only_preflight_rejects_unprojectable_rule_and_sync_fails_closed() {
        let host = System::new(true, false);
        let mut kernel = Kernel::new(true);
        assert!(kernel.reconcile(&host, Action::TestInitial).await.is_err());
        assert!(
            host.state
                .lock()
                .unwrap()
                .commands
                .iter()
                .all(|(_, phase)| *phase == "read")
        );
        assert!(kernel.reconcile(&host, Action::Sync).await.is_err());
        for filter in host.state.lock().unwrap().filter.values() {
            assert_eq!(filter.input.len(), 2);
            assert!(filter.input[1].ends_with("-j DROP"));
        }
    }
}
