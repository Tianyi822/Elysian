use super::service::Error;
pub(super) use crate::json_number::coerce as number;
use percent_encoding::{AsciiSet, NON_ALPHANUMERIC, percent_decode_str, utf8_percent_encode};
use regex::Regex;
use serde::Serialize;
use serde_json::Value;
use std::{collections::HashSet, net::IpAddr, sync::LazyLock};

pub(super) const ALL: &str = "所有IP";
const URI: &AsciiSet = &NON_ALPHANUMERIC
    .remove(b'-')
    .remove(b'_')
    .remove(b'.')
    .remove(b'!')
    .remove(b'~')
    .remove(b'*')
    .remove(b'\'')
    .remove(b'(')
    .remove(b')');
static V4: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^([0-9.]+)(?:/([0-9]{1,2}))?$").unwrap());
static V6: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[0-9a-fA-F:]+(?:/[0-9]{1,3})?$").unwrap());
static STATUS_DEFAULT: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?m)^Default:\s*(\S+)\s+\(incoming\),\s*(\S+)\s+\(outgoing\)").unwrap()
});
static ECHO: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^(-A\s+ufw6?-before-input\s+.*--icmp(?:v6)?-type\s+echo-request\s+.*)-j\s+(ACCEPT|DROP)\s*$").unwrap()
});
static LIVE_ECHO: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^-A ufw6?-before-input .*--icmp(?:v6)?-type (?:echo-request|8|128)(?:/0)?\s+.*-j (ACCEPT|DROP)\s*$").unwrap()
});
static PANEL_STATUS_ROW: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^([0-9]+/tcp)(?:\s+\(v6\))?\s+ALLOW\s+(?:IN\s+)?Anywhere(?:\s|$)").unwrap()
});
static SSH_STATUS_ROW: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^([0-9]+/tcp)(?:\s+\(v6\))?\s+(?:ALLOW|LIMIT)\s+(?:IN\s+)?Anywhere(?:\s|$)")
        .unwrap()
});

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Kind {
    Port,
    Ip,
    Forward,
}

impl Kind {
    pub(super) fn name(self) -> &'static str {
        match self {
            Self::Port => "端口规则",
            Self::Ip => "IP 规则",
            Self::Forward => "端口转发",
        }
    }
}

#[derive(Clone, PartialEq, Eq)]
pub(super) struct Range {
    pub(super) start: u16,
    pub(super) end: Option<u16>,
}

impl Range {
    pub(super) fn parse(raw: &str) -> Option<Self> {
        let port = |value: &str| {
            (value.len() <= 5 && value.bytes().all(|b| b.is_ascii_digit()))
                .then(|| value.parse::<u16>().ok())
                .flatten()
                .filter(|port| *port != 0)
        };
        if let Some((start, end)) = raw.split_once(':') {
            let (start, end) = (port(start)?, port(end)?);
            return (start <= end).then_some(Self {
                start,
                end: Some(end),
            });
        }
        Some(Self {
            start: port(raw)?,
            end: None,
        })
    }

    pub(super) fn input(body: &Value, prefix: &str) -> Result<Self, Error> {
        let start = port_value(&body["port"], &format!("{prefix}端口"))?;
        let end = (!body["portTo"].is_null())
            .then(|| port_value(&body["portTo"], &format!("{prefix}端口段结束")))
            .transpose()?;
        if let Some(end) = end
            && end < start
        {
            return Err(Error::invalid(format!(
                "端口段无效：结束端口 {end} 小于起始端口 {start}"
            )));
        }
        Ok(Self { start, end })
    }

    pub(super) fn contains(&self, port: u16) -> bool {
        self.start <= port && port <= self.end.unwrap_or(self.start)
    }

    pub(super) fn text(&self) -> String {
        self.end.map_or_else(
            || self.start.to_string(),
            |end| format!("{}:{end}", self.start),
        )
    }
}

#[derive(Clone, PartialEq, Eq)]
pub(super) struct Rule {
    pub(super) action: String,
    pub(super) outbound: bool,
    pub(super) source: String,
    pub(super) port: Option<(Range, String)>,
    pub(super) note: Option<String>,
}

impl Rule {
    pub(super) fn input(
        kind: Kind,
        body: &Value,
        frontend: u16,
        backend: u16,
        entry: u16,
    ) -> Result<Self, Error> {
        object(
            body,
            if kind == Kind::Port {
                "规则请求体无效"
            } else {
                "IP 规则请求体无效"
            },
        )?;
        let action = match body["policy"].as_str() {
            Some("deny") => "deny",
            Some("limit") => "limit",
            _ => "allow",
        };
        let outbound = kind == Kind::Port && body["direction"] == "outbound";
        let proto = protocol(body);
        if kind == Kind::Port && !outbound && proto == "tcp" {
            let first = number(&body["port"]);
            let last = if body["portTo"].is_null() {
                first
            } else {
                number(&body["portTo"])
            };
            let covers = |port: u16| {
                let port = f64::from(port);
                first == port || first <= port && port <= last
            };
            if action != "deny" && covers(backend) {
                return Err(Error::invalid(
                    "面板后端端口只供本机访问，不能添加入站放行规则",
                ));
            }
            if action == "deny" && (covers(frontend) || covers(entry)) {
                return Err(Error::invalid(
                    "面板端口规则不允许变更：不能封禁面板前端端口",
                ));
            }
        }
        let port = (kind == Kind::Port)
            .then(|| Range::input(body, "").map(|range| (range, proto.into())))
            .transpose()?;
        let source = body["source"].as_str().unwrap_or_default().trim();
        if !(valid_address(source) || kind == Kind::Port && source == ALL) {
            return Err(Error::invalid(if kind == Kind::Port {
                format!("来源无效：{source}（应为「{ALL}」或合法 IP/网段）")
            } else {
                format!("来源无效：{source}（应为合法 IP 或网段）")
            }));
        }
        Ok(Self {
            action: action.into(),
            outbound,
            source: if source == ALL { "any" } else { source }.into(),
            port,
            note: note(body, '\'')?,
        })
    }

    pub(super) fn parse(line: &str) -> Option<Self> {
        let body = line.trim().strip_prefix("ufw ")?;
        let (body, note) = match body.rsplit_once(" comment '") {
            Some((command, comment)) if comment.ends_with('\'') => {
                (command, Some(comment[..comment.len() - 1].to_owned()))
            }
            _ => (body, None),
        };
        let mut tokens = body.split_whitespace().peekable();
        let action = tokens.next()?;
        if !matches!(action, "allow" | "deny" | "limit" | "reject") {
            return None;
        }
        let outbound = tokens.next_if(|token| matches!(*token, "in" | "out")) == Some("out");
        let first = tokens.next()?;
        let (source, port, note) = if let Some((port, proto)) = first.split_once('/') {
            if !matches!(proto, "tcp" | "udp") || tokens.next().is_some() {
                return None;
            }
            let docker = action == "allow"
                && !outbound
                && note
                    .as_deref()
                    .is_some_and(super::container_ports::owned_comment);
            (
                if docker { "0.0.0.0/0" } else { "any" },
                Some((Range::parse(port)?, proto.into())),
                note,
            )
        } else {
            if first != "from" {
                return None;
            }
            let source = tokens.next()?;
            let (mut port, mut proto) = (None, None);
            while let Some(key) = tokens.next() {
                let value = tokens.next()?;
                match key {
                    "to" if value == "any" => (),
                    "port" => port = Some(Range::parse(value)?),
                    "proto" => proto = Some(value),
                    _ => return None,
                }
            }
            let port = match (port, proto) {
                (Some(port), Some(proto @ ("tcp" | "udp"))) => Some((port, proto.to_owned())),
                (None, None) if !outbound => None,
                _ => return None,
            };
            (source, port, note)
        };
        Some(Self {
            action: action.into(),
            outbound,
            source: source.into(),
            port,
            note,
        })
    }

    pub(super) fn key(&self) -> String {
        let source = encode(&self.source);
        match &self.port {
            Some((range, proto)) => format!(
                "ufw-{}-{}-{proto}-{}-{source}",
                self.action,
                if self.outbound { "out" } else { "in" },
                range.text()
            ),
            None => format!("ufwip-{}-from-{source}", self.action),
        }
    }

    pub(super) fn kind(&self) -> Kind {
        if self.port.is_some() {
            Kind::Port
        } else {
            Kind::Ip
        }
    }

    pub(super) fn is_entry(&self, entry: u16) -> bool {
        self.action == "allow"
            && !self.outbound
            && self.source == "any"
            && self.port.as_ref().is_some_and(|(range, proto)| {
                range.start == entry && range.end.is_none() && proto == "tcp"
            })
    }

    pub(super) fn visible_note(&self) -> Option<&str> {
        self.note
            .as_deref()
            .filter(|note| !note.is_empty())
            .map(|note| {
                if self.source == "0.0.0.0/0" && super::container_ports::owned_comment(note) {
                    "Docker 自动放行"
                } else {
                    note
                }
            })
    }

    pub(super) fn args(&self) -> Vec<String> {
        let mut args = vec![self.action.clone()];
        if self.outbound {
            args.push("out".into());
        }
        if let Some((range, proto)) = &self.port {
            if self.source == "any" {
                args.push(format!("{}/{proto}", range.text()));
            } else {
                args.extend([
                    "from".into(),
                    self.source.clone(),
                    "to".into(),
                    "any".into(),
                    "port".into(),
                    range.text(),
                    "proto".into(),
                    proto.clone(),
                ]);
            }
        } else {
            args.extend(["from".into(), self.source.clone()]);
        }
        args
    }

    pub(super) fn same_rule(&self, other: &Self) -> bool {
        self.action == other.action
            && self.outbound == other.outbound
            && self.port == other.port
            && (self.source == other.source
                || normalized_address(&self.source)
                    .is_some_and(|a| Some(a) == normalized_address(&other.source)))
    }

    pub(super) fn conflicts(&self, other: &Self) -> bool {
        match (&self.port, &other.port) {
            (Some((a, proto)), Some((b, other_proto))) => {
                a.start == b.start && proto == other_proto && self.outbound == other.outbound
            }
            (None, None) => self.same_rule(other),
            _ => false,
        }
    }

    pub(super) fn rows(
        &self,
        ipv6: bool,
        listeners: &HashSet<(String, u16)>,
        updated_at: Option<&str>,
    ) -> Vec<Value> {
        let policy = policy(&self.action);
        let key = self.key();
        let family = if self.source.contains(':') {
            "ipv6"
        } else {
            "ipv4"
        };
        let Some((range, proto)) = &self.port else {
            return vec![
                serde_json::json!({"id":format!("{key}.{family}"),"source":self.source,"family":family,
                "policy":policy,"note":self.note,"updatedAt":updated_at}),
            ];
        };
        let families: &[&str] = if self.source == "any" && ipv6 {
            &["ipv4", "ipv6"]
        } else {
            std::slice::from_ref(&family)
        };
        let note = if range.end.is_some() {
            let mut label = format!("端口段 {}", range.text());
            if let Some(comment) = self.visible_note() {
                label.push('；');
                label.push_str(comment);
            }
            Some(label)
        } else {
            self.visible_note().map(str::to_owned)
        };
        let status = if listeners.contains(&(proto.clone(), range.start)) {
            "normal"
        } else {
            "unused"
        };
        let direction = if self.outbound { "outbound" } else { "inbound" };
        let source = if self.source == "any" {
            ALL
        } else {
            self.source.as_str()
        };
        families
            .iter()
            .map(|family| {
                serde_json::json!({"id":format!("{key}.{family}"),"protocol":proto,
            "port":range.start,"portTo":range.end,"family":family,"status":status,"policy":policy,
            "direction":direction,"source":source,"note":note,"updatedAt":updated_at})
            })
            .collect()
    }

    pub(super) fn parse_id(kind: Kind, id: &str) -> Option<String> {
        let (key, family) = id.rsplit_once('.')?;
        if !matches!(family, "ipv4" | "ipv6") {
            return None;
        }
        let mut pieces = key.splitn(if kind == Kind::Port { 6 } else { 4 }, '-');
        let prefix = pieces.next()?;
        let action = pieces.next()?;
        if !matches!(action, "allow" | "deny" | "limit" | "reject") {
            return None;
        }
        match kind {
            Kind::Port if prefix == "ufw" => {
                let direction = pieces.next()?;
                let proto = pieces.next()?;
                let range = Range::parse(pieces.next()?)?;
                let source = decode(pieces.next()?)?;
                if !matches!(direction, "in" | "out")
                    || !matches!(proto, "tcp" | "udp")
                    || source.is_empty()
                {
                    return None;
                }
                Some(format!(
                    "ufw-{action}-{direction}-{proto}-{}-{}",
                    range.text(),
                    encode(&source)
                ))
            }
            Kind::Ip if prefix == "ufwip" && pieces.next() == Some("from") => {
                let source = decode(pieces.next()?)?;
                (!source.is_empty()).then(|| format!("ufwip-{action}-from-{}", encode(&source)))
            }
            _ => None,
        }
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct Toggles {
    pub(super) firewall_enabled: bool,
    pub(super) ping_blocked: bool,
    default_incoming: Option<&'static str>,
    default_outgoing: Option<&'static str>,
}

impl Toggles {
    pub(super) fn read(status: &str, before: &str) -> Result<Self, Error> {
        let defaults = STATUS_DEFAULT.captures(status);
        Ok(Self {
            firewall_enabled: active(status)?,
            ping_blocked: before
                .lines()
                .any(|line| ECHO.captures(line).is_some_and(|cap| &cap[2] == "DROP")),
            default_incoming: defaults.as_ref().map(|cap| policy(&cap[1])),
            default_outgoing: defaults.as_ref().map(|cap| policy(&cap[2])),
        })
    }
}

pub(super) fn active(status: &str) -> Result<bool, Error> {
    status
        .lines()
        .find_map(|line| line.strip_prefix("Status:")?.split_whitespace().next())
        .map(|state| state == "active")
        .ok_or_else(|| Error::system("ufw status 输出无效：缺少 Status 行"))
}

pub(super) fn entry_allowed(status: &str, port: u16, ipv6: bool) -> bool {
    tcp_allowed(status, port, ipv6, &PANEL_STATUS_ROW)
}

pub(super) fn ssh_allowed(status: &str, port: u16, ipv6: bool) -> bool {
    tcp_allowed(status, port, ipv6, &SSH_STATUS_ROW)
}

fn tcp_allowed(status: &str, port: u16, ipv6: bool, row: &Regex) -> bool {
    let expected = format!("{port}/tcp");
    let (mut v4, mut v6) = (false, false);
    for line in status.lines() {
        if row.captures(line).is_none_or(|cap| cap[1] != expected) {
            continue;
        }
        if line.contains("(v6)") {
            v6 = true;
        } else {
            v4 = true;
        }
    }
    v4 && (v6 || !ipv6)
}

pub(super) fn set_ping(before: &str, blocked: bool) -> String {
    let action = if blocked { "DROP" } else { "ACCEPT" };
    before
        .split('\n')
        .map(|line| {
            ECHO.captures(line)
                .map_or_else(|| line.to_owned(), |cap| format!("{}-j {action}", &cap[1]))
        })
        .collect::<Vec<_>>()
        .join("\n")
}

pub(super) fn ping_matches(raw: &str, blocked: bool) -> bool {
    let mut actions = raw.lines().filter_map(|line| LIVE_ECHO.captures(line));
    let action = if blocked { "DROP" } else { "ACCEPT" };
    actions.next().is_some_and(|cap| &cap[1] == action) && actions.all(|cap| &cap[1] == action)
}

pub(super) fn listeners(ss: &str) -> HashSet<(String, u16)> {
    ss.lines()
        .filter_map(|line| {
            let mut fields = line.split_ascii_whitespace();
            let proto = fields.next()?;
            let state = fields.next()?;
            if !matches!(proto, "tcp" | "udp") || (proto == "tcp" && state != "LISTEN") {
                return None;
            }
            let (_, port) = fields.nth(2)?.rsplit_once(':')?;
            fields.next()?;
            Some((proto.to_owned(), port.parse().ok()?))
        })
        .collect()
}

pub(super) fn protocol(body: &Value) -> &'static str {
    if body["protocol"] == "udp" {
        "udp"
    } else {
        "tcp"
    }
}

pub(super) fn object(body: &Value, message: &str) -> Result<(), Error> {
    if body.is_object() || body.is_array() {
        Ok(())
    } else {
        Err(Error::invalid(message))
    }
}

pub(super) fn note(body: &Value, quote: char) -> Result<Option<String>, Error> {
    let Some(note) = body["note"].as_str() else {
        return Ok(None);
    };
    if note
        .chars()
        .any(|ch| matches!(ch, '\0'..='\u{1f}' | '\u{7f}' | '\u{2028}' | '\u{2029}'))
    {
        return Err(Error::invalid("备注不能包含换行或控制字符"));
    }
    if note.contains(quote) {
        return Err(Error::invalid(if quote == '\'' {
            "备注不能包含单引号"
        } else {
            "备注不能包含双引号"
        }));
    }
    Ok(Some(note.to_owned()))
}

pub(super) fn valid_address(address: &str) -> bool {
    if address.contains(':') {
        return V6.is_match(address);
    }
    let Some(cap) = V4.captures(address) else {
        return false;
    };
    let parts: Vec<_> = cap[1].split('.').collect();
    parts.len() == 4
        && parts
            .iter()
            .all(|part| part.len() <= 3 && part.parse::<u8>().is_ok())
        && cap
            .get(2)
            .is_none_or(|bits| bits.as_str().parse::<u8>().is_ok_and(|n| n <= 32))
}

fn normalized_address(address: &str) -> Option<(u128, u16)> {
    let (address, bits) = address
        .split_once('/')
        .map_or((address, None), |(address, bits)| (address, Some(bits)));
    let (raw, max) = match address.parse::<IpAddr>().ok()? {
        IpAddr::V4(ip) => (u128::from(u32::from(ip)), 32),
        IpAddr::V6(ip) => (u128::from(ip), 128),
    };
    let length = bits.map_or(Some(max), |bits| bits.parse::<u16>().ok())?;
    if length > max {
        return None;
    }
    let masked = if length == 0 {
        0
    } else {
        (raw >> (max - length)) << (max - length)
    };
    Some((masked, if max == 32 { 128 + length } else { length }))
}

fn policy(action: &str) -> &'static str {
    match action {
        "deny" | "reject" => "deny",
        "limit" => "limit",
        _ => "allow",
    }
}

pub(super) fn encode(source: &str) -> String {
    utf8_percent_encode(source, URI).to_string()
}

pub(super) fn decode(value: &str) -> Option<String> {
    let bytes = value.as_bytes();
    for (index, byte) in bytes.iter().enumerate() {
        if *byte == b'%'
            && bytes
                .get(index + 1..index + 3)
                .is_none_or(|pair| !pair.iter().all(u8::is_ascii_hexdigit))
        {
            return None;
        }
    }
    percent_decode_str(value)
        .decode_utf8()
        .ok()
        .map(|text| text.into_owned())
}

pub(super) fn port_value(value: &Value, label: &str) -> Result<u16, Error> {
    let number = number(value);
    if elysian_go_compat::is_integer(number) && (1.0..=65535.0).contains(&number) {
        return Ok(number as u16);
    }
    Err(Error::invalid(format!(
        "{label}无效：{}（应为 1–65535 的整数）",
        number_text(number)
    )))
}

pub(super) fn number_text(n: f64) -> String {
    match n {
        f64::INFINITY => "Infinity".into(),
        f64::NEG_INFINITY => "-Infinity".into(),
        _ if n.abs() >= 1e21 => format!("{n:e}").replace('e', "e+"),
        _ if n != 0.0 && n.abs() < 1e-6 => format!("{n:e}"),
        _ => n.to_string(),
    }
}

pub(super) fn without_section<'a>(text: &'a str, marker: &str) -> Result<Vec<&'a str>, Error> {
    let mut inside = false;
    let mut output = Vec::new();
    for line in text.split('\n') {
        if line.trim() == marker {
            inside = !inside;
        } else if !inside {
            output.push(line);
        }
    }
    if inside {
        return Err(Error::system(format!(
            "before.rules 格式无效：标记未成对 {marker}"
        )));
    }
    Ok(output)
}

pub(super) fn filter_commit(lines: &[&str]) -> Result<usize, Error> {
    let table = lines
        .iter()
        .position(|line| line.trim() == "*filter")
        .ok_or_else(|| Error::system("before.rules 格式无效：找不到 filter 表"))?;
    lines
        .iter()
        .enumerate()
        .skip(table + 1)
        .find(|(_, line)| line.trim() == "COMMIT")
        .map(|(index, _)| index)
        .ok_or_else(|| Error::system("before.rules 格式无效：找不到 filter 表的 COMMIT 行"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn rule_rows_use_existing_keys_and_socket_facts() {
        let sockets = listeners("tcp LISTEN 0 32 *:443 *:*\nudp UNCONN 0 0 *:53 *:*\n");
        let rule = Rule::parse("ufw allow 443:450/tcp comment '入口'").unwrap();
        let rows = rule.rows(true, &sockets, None);
        assert_eq!(
            rows[0],
            json!({"id":"ufw-allow-in-tcp-443:450-any.ipv4", "protocol":"tcp",
            "port":443, "portTo":450, "source":"所有IP", "family":"ipv4", "status":"normal",
            "policy":"allow", "direction":"inbound", "note":"端口段 443:450；入口", "updatedAt":null})
        );
        assert_eq!(rows[1]["id"], "ufw-allow-in-tcp-443:450-any.ipv6");
        let cidr = Rule::parse("ufw deny from 2001:db8::/64").unwrap();
        let id = "ufwip-deny-from-2001%3Adb8%3A%3A%2F64.ipv6";
        assert_eq!(cidr.rows(true, &sockets, None)[0]["id"], id);
        assert_eq!(
            Rule::parse_id(Kind::Ip, id).as_deref(),
            Some(cidr.key().as_str())
        );
    }

    #[test]
    fn panel_entry_and_private_port_are_protected_before_command_dispatch() {
        let entry = Rule::parse("ufw allow 48101/tcp comment 'Elysian 面板'").unwrap();
        assert!(entry.is_entry(48101));
        let make = |body: Value| Rule::input(Kind::Port, &body, 5173, 48101, 48101);
        for (policy, port, end) in [
            ("allow", 48100, 48101),
            ("deny", 5172, 5173),
            ("deny", 48100, 48101),
        ] {
            assert_eq!(
                make(json!({"port":port,"portTo":end,"source":ALL,"policy":policy}))
                    .err()
                    .unwrap()
                    .status,
                axum::http::StatusCode::BAD_REQUEST
            );
        }
        assert!(make(json!({"port":"0x1538","source":ALL})).is_ok());
    }

    #[test]
    fn only_input_echo_request_changes_and_running_rules_are_checked() {
        let text = "-A ufw-before-input -p icmp --icmp-type echo-request -j ACCEPT\n-A ufw-before-forward -p icmp --icmp-type echo-request -j ACCEPT\n";
        let blocked = set_ping(text, true);
        assert_eq!(blocked, text.replacen("-j ACCEPT", "-j DROP", 1));
        assert_eq!(set_ping(&blocked, false), text);
        assert!(ping_matches(
            "-A ufw6-before-input -p ipv6-icmp -m icmp6 --icmpv6-type 128 -j DROP\n",
            true
        ));
        assert!(!ping_matches(text, true));
    }
}
