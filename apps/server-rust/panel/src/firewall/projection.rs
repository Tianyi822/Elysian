#[cfg(test)]
use super::scan::MARKER as SCAN;
use super::{
    forward::{NAT as FORWARD, NAT_RULE},
    scan::{Config, Family},
};
use regex::Regex;
use std::{io, net::IpAddr, sync::LazyLock};

pub(super) const ESTABLISHED: &str = "-m conntrack --ctstate ESTABLISHED,RELATED -j RETURN";

static WORD: LazyLock<Regex> = LazyLock::new(|| regexp(r#""(?:[^"\\]|\\.)*"|[^\s"]+"#));
static INTERFACE: LazyLock<Regex> = LazyLock::new(|| regexp(r"^[a-zA-Z0-9_.:@-]+\+?$"));
static PORTS: LazyLock<Regex> =
    LazyLock::new(|| regexp(r"^[0-9]{1,5}(?::[0-9]{1,5})?(?:,[0-9]{1,5}(?::[0-9]{1,5})?)*$"));
static NAME: LazyLock<Regex> = LazyLock::new(|| regexp(r"^[a-zA-Z0-9_]+$"));
fn regexp(pattern: &str) -> Regex {
    Regex::new(pattern).expect("constant firewall pattern")
}

pub(super) fn project(user: &str, before: &str, ipv6: bool) -> io::Result<Vec<String>> {
    let prefix = if ipv6 { "ufw6" } else { "ufw" };
    let chain = format!("{prefix}-user-input");
    let declaration = format!(":{chain} ");
    let mut rules = vec![ESTABLISHED.into()];
    if !ipv6 && let Some(section) = section(before, FORWARD) {
        rules.extend(section.lines().filter_map(|line| {
            let fields = NAT_RULE.captures(line)?;
            let target = fields[5].parse::<u16>().ok()?;
            Some(format!(
                "-p {} -d {} --dport {target} -m conntrack --ctorigdstport {} -j RETURN",
                &fields[1], &fields[4], &fields[2]
            ))
        }));
    }
    if let Some(config) = Config::read(before) {
        let family = if ipv6 { Family::V6 } else { Family::V4 };
        for args in config.args(family) {
            rules.extend(project_rule(&words(&args), prefix)?);
        }
    }
    let (mut declared, mut committed) = (false, false);
    for (index, line) in user.lines().enumerate() {
        let line = line.trim();
        declared |= line.starts_with(&declaration);
        committed |= line == "COMMIT" && declared;
        if line.is_empty() || line.starts_with(['#', ':']) {
            continue;
        }
        let args = words(line);
        if args.get(1) != Some(&chain.as_str()) {
            continue;
        }
        if args[0] != "-A" {
            return Err(io::Error::other(format!(
                "{prefix} 入站规则第 {} 行包含无法同步的链操作 {}",
                index + 1,
                args[0]
            )));
        }
        rules.extend(project_rule(&args[2..], prefix).map_err(|error| {
            io::Error::other(format!(
                "{prefix} 入站规则第 {} 行无法同步到 Docker：{error}",
                index + 1
            ))
        })?);
    }
    if !declared || !committed {
        return Err(io::Error::other(format!(
            "UFW 规则文件缺少完整的 {chain} 规则段"
        )));
    }
    rules.push("-j DROP".into());
    Ok(rules)
}

pub(super) fn section<'a>(text: &'a str, marker: &str) -> Option<&'a str> {
    let mut offset = 0;
    let mut start = None;
    for line in text.split_inclusive('\n') {
        if line.trim() == marker {
            if let Some(start) = start {
                return Some(&text[start..offset]);
            }
            start = Some(offset + line.len());
        }
        offset += line.len();
    }
    None
}

pub(super) fn words(line: &str) -> Vec<&str> {
    WORD.find_iter(line)
        .map(|matched| matched.as_str())
        .collect()
}

fn address(value: &str) -> bool {
    let Some((host, bits)) = value.split_once('/') else {
        return value.parse::<IpAddr>().is_ok();
    };
    host.parse::<IpAddr>().is_ok_and(|ip| {
        bits.parse::<u8>()
            .is_ok_and(|bits| bits <= if ip.is_ipv4() { 32 } else { 128 })
    })
}

fn project_rule(args: &[&str], prefix: &str) -> io::Result<Vec<String>> {
    if args.windows(2).enumerate().any(|(index, pair)| {
        pair[0] == "-p"
            && !matches!(pair[1], "all" | "tcp" | "udp" | "sctp" | "6" | "17" | "132")
            && (index == 0 || args[index - 1] != "!")
    }) {
        return Ok(Vec::new());
    }
    let mut matches = Vec::new();
    let mut recent = Vec::new();
    let (mut destination, mut ports, mut state, mut action, mut reject, mut source_ports) =
        ("", "", "", "", "", "");
    let mut args = args.iter().copied();
    while let Some(first) = args.next() {
        let (negate, flag) = if first == "!" {
            (true, args.next().unwrap_or(""))
        } else {
            (false, first)
        };
        if !negate && matches!(flag, "--set" | "--update" | "--rcheck" | "--rsource") {
            recent.push(flag);
            continue;
        }
        let value = args
            .next()
            .ok_or_else(|| io::Error::other(format!("缺少 {flag:?} 的值")))?;
        if negate && !matches!(flag, "-s" | "-i") {
            return Err(io::Error::other(format!("无法转换取反条件 {flag:?}")));
        }
        match flag {
            "-p" => matches.extend([flag, value]),
            "-s" | "-d" if address(value) => {
                if flag == "-d" {
                    destination = value;
                } else {
                    if negate {
                        matches.push("!");
                    }
                    matches.extend([flag, value]);
                }
            }
            "-i" if INTERFACE.is_match(value) => {
                if negate {
                    matches.push("!");
                }
                matches.extend([flag, value]);
            }
            "--dport" | "--dports" | "--sport" | "--sports" if PORTS.is_match(value) => {
                match flag {
                    "--dport" | "--dports" => ports = value,
                    "--sports" => source_ports = value,
                    _ => matches.extend([flag, value]),
                }
            }
            "-m" if matches!(
                value,
                "conntrack" | "recent" | "multiport" | "tcp" | "udp" | "sctp" | "comment"
            ) => {}
            "--ctstate" if value == "NEW" => state = value,
            "--seconds" | "--hitcount" if value.parse::<u32>().is_ok_and(|number| number != 0) => {
                recent.extend([flag, value])
            }
            "--name" if NAME.is_match(value) => {
                if !recent.is_empty() {
                    recent.extend(["-m", "recent"]);
                }
                recent.extend([flag, value]);
            }
            "--comment" => {}
            "-j" => match value {
                "ACCEPT" => action = "RETURN",
                "DROP" | "REJECT" => action = value,
                target if target == format!("{prefix}-user-limit-accept") => action = "RETURN",
                target if target == format!("{prefix}-user-limit") => action = "REJECT",
                target if target == format!("{prefix}-user-logging-input") => return Ok(Vec::new()),
                _ => return Err(io::Error::other(format!("不支持规则目标 {value:?}"))),
            },
            "--reject-with" => reject = value,
            _ => {
                return Err(io::Error::other(format!(
                    "无法转换规则条件 {flag:?} {value:?}"
                )));
            }
        }
    }
    if action.is_empty() && recent.is_empty() {
        return Err(io::Error::other("规则缺少可识别的动作"));
    }
    if !reject.is_empty() && (action != "REJECT" || !INTERFACE.is_match(reject)) {
        return Err(io::Error::other(format!("无效的拒绝模式 {reject:?}")));
    }
    if !source_ports.is_empty() {
        matches.extend(["-m", "multiport", "--sports", source_ports]);
    }
    Ok(ports
        .split(',')
        .map(|port| {
            let mut line = matches.clone();
            if !state.is_empty() || !destination.is_empty() || !port.is_empty() {
                line.extend(["-m", "conntrack"]);
            }
            for (flag, value) in [
                ("--ctstate", state),
                ("--ctorigdst", destination),
                ("--ctorigdstport", port),
            ] {
                if !value.is_empty() {
                    line.extend([flag, value]);
                }
            }
            if !recent.is_empty() {
                line.extend(["-m", "recent"]);
                line.extend(&recent);
            }
            if !action.is_empty() {
                line.extend(["-j", action]);
            }
            if !reject.is_empty() {
                line.extend(["--reject-with", reject]);
            }
            line.join(" ")
        })
        .collect())
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum Existing {
    None,
    Grant,
    Conditional,
}

pub(super) fn existing_policy(rules: &[String], port: u16, protocol: &str) -> Existing {
    for line in &rules[1..rules.len() - 1] {
        let (mut matches, mut conditional, mut action) = (true, false, "");
        let mut args = line.split_ascii_whitespace();
        while let Some(flag) = args.next() {
            if matches!(flag, "!" | "--rsource" | "--set" | "--update" | "--rcheck") {
                conditional = true;
                continue;
            }
            let Some(value) = args.next() else {
                break;
            };
            match flag {
                "-p" => {
                    matches &= value == protocol
                        || value == "all"
                        || (protocol == "tcp" && value == "6")
                        || (protocol == "udp" && value == "17")
                }
                "--ctorigdstport" => {
                    let (low, high) = value.split_once(':').unwrap_or((value, value));
                    matches &= low
                        .parse::<u16>()
                        .ok()
                        .zip(high.parse::<u16>().ok())
                        .is_some_and(|(low, high)| (low..=high).contains(&port));
                }
                "--ctstate" => conditional |= value != "NEW",
                "-s" | "--ctorigdst" => conditional |= value != "0.0.0.0/0",
                "-m" => conditional |= value != "conntrack",
                "-j" => action = value,
                _ => conditional = true,
            }
        }
        if matches {
            return if action == "RETURN" && !conditional {
                Existing::Grant
            } else {
                Existing::Conditional
            };
        }
    }
    Existing::None
}

#[cfg(test)]
mod tests {
    use super::*;

    const USER: &str = ":ufw-user-input - [0:0]\n";

    #[test]
    fn ordered_ufw_policy_respects_restricted_sources_and_destination_tuple() {
        for (rules, expected) in [
            ("-p udp --dport 18080 -j DROP", Existing::None),
            (
                "-p tcp -m multiport --dports 18000:18100,18200 -j ACCEPT",
                Existing::Grant,
            ),
            (
                "-s 192.0.2.0/24 -p tcp --dport 18080 -j ACCEPT",
                Existing::Conditional,
            ),
            (
                "-s 192.0.2.0/24 -j DROP\n-A ufw-user-input -p tcp --dport 18080 -j ACCEPT",
                Existing::Conditional,
            ),
            (
                "-p tcp --dport 18080 -j ACCEPT\n-A ufw-user-input -s 192.0.2.0/24 -j DROP",
                Existing::Grant,
            ),
            (
                "-p tcp --dport 18080 -j ufw-user-limit",
                Existing::Conditional,
            ),
            (
                "-d 192.0.2.5/32 -p tcp --dport 18080 -j ACCEPT",
                Existing::Conditional,
            ),
        ] {
            let raw = format!("{USER}-A ufw-user-input {rules}\nCOMMIT");
            let rules = project(&raw, "", false).unwrap();
            assert_eq!(existing_policy(&rules, 18080, "tcp"), expected);
        }
        assert!(
            project(
                &format!("{USER}-A ufw-user-input -m owner --uid-owner 0 -j ACCEPT\nCOMMIT"),
                "",
                false
            )
            .is_err()
        );
        assert!(project(USER, "", false).is_err());
    }

    #[test]
    fn forwarding_and_scan_rules_precede_generic_grants() {
        let before = format!(
            "{FORWARD}\n-A PREROUTING -p tcp --dport 3000 -m comment --comment \"ELYSIAN-FWD lab\" -j DNAT --to-destination 192.0.2.5:3030\n{FORWARD}\n{SCAN}\n-A ufw-before-input -p tcp -m multiport --dports 18080,18081 -m conntrack --ctstate NEW -m recent --name ELYSIAN_SCAN --rcheck --seconds 30 --hitcount 5 -j DROP\n{SCAN}"
        );
        let rules = project(
            &format!("{USER}-A ufw-user-input -p tcp --dport 18080 -j ACCEPT\nCOMMIT"),
            &before,
            false,
        )
        .unwrap();
        assert_eq!(rules.len(), 10);
        assert_eq!(
            rules[1],
            "-p tcp -d 192.0.2.5 --dport 3030 -m conntrack --ctorigdstport 3000 -j RETURN"
        );
        assert_eq!(existing_policy(&rules, 18080, "tcp"), Existing::Conditional);
        assert!(rules.iter().any(|rule| rule == "-p tcp -m conntrack --ctstate NEW --ctorigdstport 18081 -m recent --name ELYSIAN_SCAN --rcheck --seconds 30 --hitcount 5 -m recent --name ELYSIAN_SCAN_BANNED --set -j DROP"));
        assert!(
            rules
                .iter()
                .any(|rule| rule.ends_with("--seconds 3600 -j DROP"))
        );
    }
}
