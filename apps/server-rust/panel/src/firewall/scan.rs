use super::{
    host::{self, Host},
    kernel,
    projection::section,
    rules::{self, Range},
    service::Error,
};
use regex::Regex;
use serde::Serialize;
use serde_json::{Value, json};
use std::{
    collections::{BTreeSet, HashMap},
    io,
    net::IpAddr,
    path::Path,
    sync::LazyLock,
};

pub(super) const MARKER: &str = "### ELYSIAN 端口防扫描（自动管理，勿手工编辑）###";
const MAX_PORTS: usize = 15;
static CONFIG: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"--dports ([0-9,]+).*?--rcheck --seconds ([0-9]+) --hitcount ([0-9]+)").unwrap()
});
static BAN: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"--name ELYSIAN_SCAN_BANNED6? --rcheck --seconds ([0-9]+)").unwrap()
});

pub(crate) enum ScanChange {
    Toggle(Value),
    Configure(Value),
    Rule(String, Value),
    Unblock(Value),
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct Config {
    ports: Vec<u16>,
    window_seconds: u32,
    hit_count: u32,
    ban_seconds: u32,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            ports: vec![22, 23, 3306, 3389, 5900, 6379],
            window_seconds: 60,
            hit_count: 8,
            ban_seconds: 3600,
        }
    }
}

impl Config {
    pub(super) fn read(text: &str) -> Option<Self> {
        let section = section(text, MARKER)?;
        let mut config = Self::default();
        if let Some(capture) = CONFIG.captures(section) {
            let ports: Vec<_> = capture[1]
                .split(',')
                .filter_map(|port| port.parse().ok())
                .collect();
            if !ports.is_empty() {
                config.ports = ports;
            }
            config.window_seconds = positive(&capture[2], config.window_seconds);
            config.hit_count = positive(&capture[3], config.hit_count);
        }
        if let Some(capture) = BAN.captures(section) {
            config.ban_seconds = positive(&capture[1], config.ban_seconds);
        }
        Some(config)
    }

    pub(super) fn input(body: &Value, reserved: &[u16]) -> Result<Self, Error> {
        rules::object(body, "防扫描配置请求体无效")?;
        let ports: Vec<_> = body["ports"]
            .as_array()
            .iter()
            .flat_map(|ports| ports.iter())
            .map(rules::number)
            .collect();
        if ports.is_empty() || ports.iter().any(|&port| !valid_number(port, 1, 65535)) {
            return Err(Error::invalid("监控端口无效：应为 1–65535 的端口列表"));
        }
        let ports: Vec<_> = ports.into_iter().map(|port| port as u16).collect();
        validate_ports(&ports, reserved)?;
        let mut config = Self {
            ports,
            window_seconds: setting(body, "windowSeconds", "判定窗口", 10, 3600, "秒")?,
            hit_count: setting(body, "hitCount", "阈值", 3, 1000, "次")?,
            ban_seconds: setting(body, "banSeconds", "封禁时长", 60, 86400, "秒")?,
        };
        config.ports.sort_unstable();
        Ok(config)
    }

    pub(super) fn check_ports(&self, reserved: &[u16]) -> Result<(), Error> {
        validate_ports(&self.ports, reserved)
    }

    pub(super) fn changed_range(
        current: Option<&Self>,
        range: &Range,
        enabled: bool,
        reserved: &[u16],
    ) -> Result<Option<Self>, Error> {
        let mut ports: BTreeSet<_> = current
            .into_iter()
            .flat_map(|config| config.ports.iter().copied())
            .collect();
        if enabled {
            let end = range.end.unwrap_or(range.start);
            if usize::from(end - range.start) + 1 > MAX_PORTS {
                return Err(Error::invalid("防扫描最多监控 15 个端口"));
            }
            ports.extend(range.start..=end);
        } else {
            ports.retain(|port| !range.contains(*port));
        }
        if ports.is_empty() {
            return Ok(None);
        }
        let mut config = current.cloned().unwrap_or_default();
        config.ports = ports.into_iter().collect();
        config.check_ports(reserved)?;
        Ok(Some(config))
    }

    pub(super) fn args(&self, family: Family) -> [String; 3] {
        let ports = self
            .ports
            .iter()
            .map(u16::to_string)
            .collect::<Vec<_>>()
            .join(",");
        let (track, banned) = (family.track, family.banned);
        let (ban, window, hits) = (self.ban_seconds, self.window_seconds, self.hit_count);
        let prefix = format!("-p tcp -m multiport --dports {ports} -m conntrack --ctstate NEW");
        [
            format!("{prefix} -m recent --name {banned} --rcheck --seconds {ban} -j DROP"),
            format!(
                "{prefix} -m recent --name {track} --rcheck --seconds {window} --hitcount {hits} -m recent --name {banned} --set -j DROP"
            ),
            format!("{prefix} -m recent --name {track} --set"),
        ]
    }
}

fn positive(raw: &str, fallback: u32) -> u32 {
    raw.parse::<u32>()
        .ok()
        .filter(|number| *number != 0)
        .unwrap_or(fallback)
}

fn valid_number(number: f64, min: u32, max: u32) -> bool {
    elysian_go_compat::is_integer(number) && (f64::from(min)..=f64::from(max)).contains(&number)
}

fn setting(
    body: &Value,
    key: &str,
    name: &str,
    min: u32,
    max: u32,
    unit: &str,
) -> Result<u32, Error> {
    let number = rules::number(&body[key]);
    if !valid_number(number, min, max) {
        return Err(Error::invalid(format!(
            "{name}无效：{}（应为 {min}–{max} {unit}）",
            rules::number_text(number)
        )));
    }
    Ok(number as u32)
}

fn validate_ports(ports: &[u16], reserved: &[u16]) -> Result<(), Error> {
    if let Some(port) = ports.iter().find(|port| reserved.contains(port)) {
        return Err(Error::invalid(format!(
            "面板端口不允许加入防扫描监控：{port} 是工作台自身的访问通道"
        )));
    }
    if ports.len() > MAX_PORTS {
        return Err(Error::invalid(format!(
            "监控端口过多：{} 个（最多 15 个端口，内核 multiport 匹配上限）",
            ports.len()
        )));
    }
    Ok(())
}

#[derive(Clone, Copy)]
pub(super) struct Family {
    pub(super) file: &'static str,
    binary: &'static str,
    chain: &'static str,
    track: &'static str,
    banned: &'static str,
    recent: &'static str,
}

impl Family {
    pub(super) const V4: Self = Self {
        file: host::BEFORE,
        binary: "iptables",
        chain: "ufw-before-input",
        track: "ELYSIAN_SCAN",
        banned: "ELYSIAN_SCAN_BANNED",
        recent: "/proc/net/xt_recent/ELYSIAN_SCAN_BANNED",
    };
    pub(super) const V6: Self = Self {
        file: host::BEFORE_V6,
        binary: "ip6tables",
        chain: "ufw6-before-input",
        track: "ELYSIAN_SCAN6",
        banned: "ELYSIAN_SCAN_BANNED6",
        recent: "/proc/net/xt_recent/ELYSIAN_SCAN_BANNED6",
    };

    pub(super) async fn verify(
        self,
        host: &impl Host,
        config: Option<&Config>,
    ) -> Result<(), Error> {
        let active = host.run(self.binary, &["-w", "-S", self.chain], "").await?;
        let count = active
            .lines()
            .filter(|line| {
                line.split_whitespace()
                    .zip(line.split_whitespace().skip(1))
                    .any(|(arg, next)| {
                        arg == "--name"
                            && matches!(next, name if name == self.banned || name == self.track)
                    })
            })
            .count();
        let expected = config.map(|config| config.args(self));
        if count != expected.iter().flatten().count() {
            return Err(Error::system("防扫描内核规则未达到请求状态"));
        }
        for rule in expected.iter().flatten() {
            let mut args = vec!["-w", "-C", self.chain];
            args.extend(rule.split_ascii_whitespace());
            host.run(self.binary, &args, "").await?;
        }
        Ok(())
    }

    async fn ips(self, host: &impl Host) -> Result<Vec<String>, Error> {
        match host.read(self.recent).await {
            Ok(text) => Ok(text
                .lines()
                .filter_map(|line| {
                    let raw = line.split_whitespace().next()?.strip_prefix("src=")?;
                    raw.parse::<IpAddr>().ok().map(|_| raw.to_owned())
                })
                .collect()),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(Vec::new()),
            Err(error) => Err(error.into()),
        }
    }

    async fn counters(self, host: &impl Host, docker: bool) -> Result<u64, Error> {
        let raw = host
            .run(self.binary, &["-w", "-L", self.chain, "-nvx"], "")
            .await?;
        let mut drops = drop_counter(&raw);
        if docker
            && let Ok(raw) = host
                .run(self.binary, &["-w", "-L", kernel::INPUT, "-nvx"], "")
                .await
        {
            drops = drops.saturating_add(drop_counter(&raw));
        }
        Ok(drops)
    }

    pub(super) async fn unblock(host: &impl Host, target: &str) -> Result<(), Error> {
        let address: IpAddr = target
            .parse()
            .map_err(|_| Error::system(format!("IP 无效：{target}（应为合法 IP，不含网段）")))?;
        let family = if address.is_ipv6() {
            Family::V6
        } else {
            Family::V4
        };
        let matches = |raw: &String| raw.parse::<IpAddr>().is_ok_and(|saved| saved == address);
        let current = family.ips(host).await?;
        let Some(raw) = current.iter().find(|raw| matches(raw)) else {
            return Err(Error::system(format!("IP {target} 不在封锁名单中")));
        };
        host.write(Path::new(family.recent), &format!("-{raw}\n"))
            .await?;
        if family.ips(host).await?.iter().any(matches) {
            return Err(Error::system(format!("IP {target} 解封结果未确认")));
        }
        Ok(())
    }
}

pub(super) fn rewrite(
    text: &str,
    config: Option<&Config>,
    family: Family,
) -> Result<String, Error> {
    let lines = rules::without_section(text, MARKER)?;
    let Some(config) = config else {
        return Ok(lines.join("\n"));
    };
    let commit = rules::filter_commit(&lines)?;
    let mut output = lines[..commit].join("\n");
    output.push('\n');
    output.push_str(MARKER);
    for args in config.args(family) {
        output.push_str(&format!("\n-A {} {args}", family.chain));
    }
    output.push('\n');
    output.push_str(MARKER);
    output.push('\n');
    output.push_str(&lines[commit..].join("\n"));
    Ok(output)
}

pub(super) fn enabled_body(body: &Value) -> Result<bool, Error> {
    body["enabled"]
        .as_bool()
        .ok_or_else(|| Error::invalid("开关值无效"))
}

pub(super) async fn counters(
    host: &impl Host,
    ipv6: bool,
    docker: bool,
) -> Result<(Vec<String>, u64), Error> {
    let mut ips = Vec::new();
    let mut drops = 0u64;
    let families = if ipv6 {
        &[Family::V4, Family::V6][..]
    } else {
        &[Family::V4][..]
    };
    for family in families {
        let (listed, counter) = tokio::try_join!(family.ips(host), family.counters(host, docker))
            .map_err(|error| {
            Error::system(format!("防扫描内核数据不可读：{}", error.message))
        })?;
        ips.extend(listed);
        drops = drops.saturating_add(counter);
    }
    Ok((ips, drops))
}

fn drop_counter(raw: &str) -> u64 {
    raw.lines()
        .filter(|line| line.contains("ELYSIAN_SCAN") && line.contains("DROP"))
        .filter_map(|line| line.split_whitespace().next()?.parse::<u64>().ok())
        .fold(0, u64::saturating_add)
}

pub(super) fn report(
    config: Option<Config>,
    seen: &mut HashMap<String, String>,
    ips: Vec<String>,
    drops: u64,
    now: &str,
) -> Value {
    let blocked: Vec<_> = ips
        .iter()
        .map(|ip| {
            let at = seen.entry(ip.clone()).or_insert_with(|| now.into());
            json!({"ip":ip,"blockedAt":at})
        })
        .collect();
    json!({"enabled":config.is_some(), "config":config.unwrap_or_default(),
        "stats":{"totalBlockedIps":seen.len(),"totalFailedConnections":drops,
            "currentBlockedIps":ips.len(),"currentFailedConnections":drops},
        "blocked":blocked})
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn range_switches_merge_without_default_ports_and_enforce_panel_protection() {
        let range = Range::parse("9000:9002").unwrap();
        let single = Range::parse("9010").unwrap();
        let reserved = [5173, 48101];
        let first = Config::changed_range(None, &range, true, &reserved)
            .unwrap()
            .unwrap();
        assert_eq!(first.ports, [9000, 9001, 9002]);
        let merged = Config::changed_range(Some(&first), &single, true, &reserved)
            .unwrap()
            .unwrap();
        assert_eq!(merged.ports, [9000, 9001, 9002, 9010]);
        assert_eq!(
            Config::changed_range(Some(&merged), &range, false, &reserved)
                .unwrap()
                .unwrap()
                .ports,
            [9010]
        );
        assert!(
            Config::changed_range(Some(&first), &range, false, &reserved)
                .unwrap()
                .is_none()
        );
        assert!(
            Config::changed_range(None, &Range::parse("48100:48101").unwrap(), true, &reserved)
                .is_err()
        );
        assert!(
            Config::changed_range(None, &Range::parse("9000:9015").unwrap(), true, &reserved)
                .is_err()
        );
    }

    #[test]
    fn writes_existing_v4_and_v6_format_inside_filter_and_keeps_other_tables() {
        let original = "*nat\nCOMMIT\n*filter\n:ufw-before-input - [0:0]\nCOMMIT\n";
        let config = Config::input(
            &json!({"ports":[9002,"9000"],"windowSeconds":30,"hitCount":5,"banSeconds":120}),
            &[5173, 48101],
        )
        .unwrap();
        let v4 = rewrite(original, Some(&config), Family::V4).unwrap();
        assert!(v4.starts_with("*nat\nCOMMIT\n*filter\n"));
        assert!(v4.contains("--dports 9000,9002 -m conntrack --ctstate NEW -m recent --name ELYSIAN_SCAN --rcheck --seconds 30 --hitcount 5 -m recent --name ELYSIAN_SCAN_BANNED --set -j DROP"));
        assert_eq!(Config::read(&v4), Some(config.clone()));
        assert_eq!(rewrite(&v4, None, Family::V4).unwrap(), original);
        let v6 = rewrite(original, Some(&config), Family::V6).unwrap();
        assert!(
            v6.contains("-A ufw6-before-input")
                && v6.contains("--name ELYSIAN_SCAN_BANNED6 --rcheck --seconds 120")
        );
        assert_eq!(Config::read(&v6), Some(config));
        assert_eq!(
            drop_counter(
                "3 8 DROP recent ELYSIAN_SCAN6\n 2 7 DROP other\n 6 8 DROP ELYSIAN_SCAN_BANNED6"
            ),
            9
        );
    }
}
