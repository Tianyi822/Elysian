use super::{
    rules::{self, Range},
    service::Error,
};
use regex::Regex;
use serde_json::{Value, json};
use std::sync::LazyLock;

pub(super) const NAT: &str = "### ELYSIAN 端口转发（自动管理，勿手工编辑）###";
const FILTER: &str = "### ELYSIAN 端口转发放行（自动管理，勿手工编辑）###";
const ESCAPED_COMMENTS: &str = "# ELYSIAN 转发备注按 iptables-restore 转义";
pub(super) const OWNER: &str = "ELYSIAN-FWD";
pub(super) static NAT_RULE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"^-A PREROUTING -p (tcp|udp) --dport ([0-9]{1,5}(?::[0-9]{1,5})?) -m comment --comment "(ELYSIAN-FWD(?: [^"]*)?)" -j DNAT --to-destination ([0-9.]+):([0-9]{1,5})$"#).unwrap()
});
static KERNEL_OWNER: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"\s--comment (?:"ELYSIAN-FWD(?: [^"]*)?"|ELYSIAN-FWD)(?:\s|$)"#).unwrap()
});

#[derive(Clone, PartialEq, Eq)]
pub(super) struct Forward {
    pub(super) proto: String,
    pub(super) range: Range,
    host: String,
    port: u16,
    note: Option<String>,
}

impl Forward {
    pub(super) fn input(body: &Value, ports: &[u16]) -> Result<Self, Error> {
        rules::object(body, "转发请求体无效")?;
        let range = Range::input(body, "外部")?;
        if ports.iter().any(|port| range.contains(*port)) {
            return Err(Error::invalid(format!(
                "面板端口不允许配置转发：外部端口段覆盖 {}（工作台自身的访问通道）",
                ports[0]
            )));
        }
        let host = body["targetHost"].as_str().unwrap_or_default();
        if !rules::valid_address(host) || host.contains([':', '/']) {
            return Err(Error::invalid(format!(
                "目标地址无效：{host}（应为单个 IPv4 地址，不含网段）"
            )));
        }
        let port = rules::port_value(&body["targetPort"], "目标端口")?;
        let note = rules::note(body, '"')?
            .map(|note| note.trim().to_owned())
            .filter(|note| !note.is_empty());
        let mut result = Self {
            proto: rules::protocol(body).into(),
            range,
            host: host.into(),
            port,
            note,
        };
        result.note = result
            .comment()
            .strip_prefix(OWNER)
            .map(str::trim)
            .filter(|rest| !rest.is_empty())
            .map(str::to_owned);
        Ok(result)
    }

    pub(super) fn key(&self) -> String {
        format!(
            "fwd-{}-{}-{}-{}",
            self.proto,
            self.range.text(),
            rules::encode(&self.host),
            self.port
        )
    }

    pub(super) fn parse_id(id: &str) -> Option<String> {
        let mut parts = id.splitn(4, '-');
        if parts.next()? != "fwd" {
            return None;
        }
        let proto = parts.next()?;
        if !matches!(proto, "tcp" | "udp") {
            return None;
        }
        let range = Range::parse(parts.next()?)?;
        let (host, port) = parts.next()?.rsplit_once('-')?;
        let host = rules::decode(host)?;
        let port = port.parse::<u16>().ok().filter(|port| *port != 0)?;
        (!host.is_empty()).then(|| {
            format!(
                "fwd-{proto}-{}-{}-{port}",
                range.text(),
                rules::encode(&host)
            )
        })
    }

    fn parse(line: &str, escaped_comments: bool) -> Option<Self> {
        let captures = NAT_RULE.captures(line)?;
        let tail = captures[3].strip_prefix(OWNER)?;
        if !tail.is_empty() && !tail.starts_with(' ') {
            return None;
        }
        Some(Self {
            proto: captures[1].into(),
            range: Range::parse(&captures[2])?,
            host: captures[4].into(),
            port: captures[5].parse::<u16>().ok().filter(|port| *port != 0)?,
            note: (!tail.trim().is_empty()).then(|| {
                if escaped_comments {
                    tail.trim().replace("\\\\", "\\")
                } else {
                    tail.trim().into()
                }
            }),
        })
    }

    pub(super) fn row(&self, updated: Option<&str>) -> Value {
        json!({"id":self.key(),"protocol":self.proto,"port":self.range.start,"portTo":self.range.end,
            "targetHost":self.host,"targetPort":self.port,"note":self.note,"updatedAt":updated})
    }

    pub(super) fn conflicts(&self, other: &Self) -> bool {
        self.proto == other.proto
            && (self.range.contains(other.range.start) || other.range.contains(self.range.start))
    }

    fn comment(&self) -> String {
        let mut comment = OWNER.to_owned();
        if let Some(note) = &self.note {
            comment.push(' ');
            comment.push_str(note);
        }
        let mut size = 0;
        comment
            .chars()
            .take(200)
            .take_while(|ch| {
                size += ch.len_utf8();
                size <= 255
            })
            .collect()
    }

    fn dnat(&self) -> String {
        format!(
            r#"-A PREROUTING -p {} --dport {} -m comment --comment "{}" -j DNAT --to-destination {}:{}"#,
            self.proto,
            self.range.text(),
            self.quoted_comment(),
            self.host,
            self.port
        )
    }

    fn masquerade(&self) -> String {
        format!(
            r#"-A POSTROUTING -d {} -p {} --dport {} -m comment --comment "{}" -j MASQUERADE"#,
            self.host,
            self.proto,
            self.port,
            self.quoted_comment()
        )
    }

    fn filter(&self) -> String {
        format!(
            r#"-A ufw-before-forward -p {} -d {} --dport {} -m comment --comment "{}" -j ACCEPT"#,
            self.proto,
            self.host,
            self.port,
            self.quoted_comment()
        )
    }

    fn quoted_comment(&self) -> String {
        self.comment().replace('\\', "\\\\")
    }
}

pub(super) fn read(text: &str) -> Vec<Forward> {
    let Some(section) = super::projection::section(text, NAT) else {
        return Vec::new();
    };
    let escaped = section.lines().any(|line| line == ESCAPED_COMMENTS);
    section
        .lines()
        .filter_map(|line| Forward::parse(line, escaped))
        .collect()
}

pub(super) fn rewrite(text: &str, forwards: &[Forward]) -> Result<String, Error> {
    let without_nat = rules::without_section(text, NAT)?.join("\n");
    let filter = rules::without_section(&without_nat, FILTER)?;
    if forwards.is_empty() {
        return Ok(filter.join("\n"));
    }
    let commit = rules::filter_commit(&filter)?;
    let mut output: Vec<String> = [NAT, "*nat", ":PREROUTING - [0:0]", ":POSTROUTING - [0:0]"]
        .into_iter()
        .map(str::to_owned)
        .collect();
    if forwards
        .iter()
        .any(|rule| rule.note.as_ref().is_some_and(|note| note.contains('\\')))
    {
        output.push(ESCAPED_COMMENTS.into());
    }
    output.extend(forwards.iter().map(Forward::dnat));
    output.extend(forwards.iter().map(Forward::masquerade));
    output.extend(["COMMIT".into(), NAT.into()]);
    output.extend(
        filter[..commit]
            .iter()
            .skip_while(|line| line.is_empty())
            .map(|line| (*line).to_owned()),
    );
    output.push(FILTER.into());
    output.extend(forwards.iter().map(Forward::filter));
    output.push(FILTER.into());
    output.extend(filter[commit..].iter().map(|line| (*line).to_owned()));
    Ok(output.join("\n"))
}

pub(super) fn live_rules(text: &str) -> Vec<&str> {
    text.lines()
        .filter(|line| {
            (line.starts_with("-A PREROUTING ") || line.starts_with("-A POSTROUTING "))
                && KERNEL_OWNER.is_match(line)
        })
        .collect()
}

pub(super) fn live_filter(text: &str) -> Vec<&str> {
    text.lines()
        .filter(|line| line.starts_with("-A ufw-before-forward ") && KERNEL_OWNER.is_match(line))
        .collect()
}

pub(super) fn matches_nat(current: &[&str], forwards: &[Forward]) -> bool {
    same_rules(
        current,
        forwards
            .iter()
            .map(Forward::dnat)
            .chain(forwards.iter().map(Forward::masquerade)),
    )
}

pub(super) fn matches_filter(current: &[&str], forwards: &[Forward]) -> bool {
    same_rules(current, forwards.iter().map(Forward::filter))
}

fn same_rules(current: &[&str], desired: impl Iterator<Item = String>) -> bool {
    let desired: Vec<_> = desired.collect();
    current.len() == desired.len()
        && current
            .iter()
            .zip(&desired)
            .all(|(current, desired)| fields(current) == fields(desired))
}

fn fields(line: &str) -> Vec<(&str, &str)> {
    let tokens = super::projection::words(line);
    let mut fields: Vec<_> = tokens
        .as_chunks::<2>()
        .0
        .iter()
        .filter_map(|pair| {
            let (key, value) = (pair[0], pair[1]);
            let value = match (key, value) {
                ("-m", "tcp" | "udp") => return None,
                ("-d", value) => value.strip_suffix("/32").unwrap_or(value),
                ("--comment", value) => value
                    .strip_prefix('"')
                    .and_then(|value| value.strip_suffix('"'))
                    .unwrap_or(value),
                _ => value,
            };
            Some((key, value))
        })
        .collect();
    fields.sort_unstable();
    fields
}

pub(super) fn kernel_batch(current: &[&str], forwards: &[Forward]) -> String {
    let mut batch = vec!["*nat".into()];
    batch.extend(current.iter().map(|line| line.replacen("-A ", "-D ", 1)));
    batch.extend(forwards.iter().map(Forward::dnat));
    batch.extend(forwards.iter().map(Forward::masquerade));
    batch.extend(["COMMIT".into(), String::new()]);
    batch.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paired_sections_and_kernel_normalization_preserve_unowned_rules() {
        let original = "# administrator\n*filter\n:ufw-before-forward - [0:0]\n-A ufw-before-forward -s 192.0.2.4 -j ACCEPT\nCOMMIT\n";
        let rule = Forward::input(&json!({"port":8000,"portTo":8001,"targetHost":"192.0.2.5","targetPort":53,"protocol":"udp","note":"测试"}), &[5173, 48101]).unwrap();
        let list = [rule.clone()];
        let text = rewrite(original, &list).unwrap();
        assert!(read(&text) == list);
        assert_eq!(rewrite(&text, &[]).unwrap(), original);
        assert!(rewrite(&format!("{NAT}\n{original}"), &list).is_err());
        let canonical = "-A PREROUTING -p udp -m udp --dport 8000:8001 -m comment --comment \"ELYSIAN-FWD 测试\" -j DNAT --to-destination 192.0.2.5:53\n-A PREROUTING -p tcp -j DOCKER\n-A POSTROUTING -d 192.0.2.5/32 -p udp -m udp --dport 53 -m comment --comment \"ELYSIAN-FWD 测试\" -j MASQUERADE\n";
        assert!(matches_nat(&live_rules(canonical), &list));
        let batch = kernel_batch(&live_rules(canonical), &[]);
        assert!(batch.contains("-D PREROUTING "));
        assert!(batch.contains("-D POSTROUTING "));
        assert!(!batch.contains("DOCKER"));
        assert_eq!(Forward::parse_id(&rule.key()), Some(rule.key()));
        assert!(Forward::parse_id("fwd-udp-8000-192.0.2.5-53:54").is_none());
    }
    #[test]
    fn escaped_comments_preserve_new_and_preexisting_notes() {
        let original = "*filter\n:ufw-before-forward - [0:0]\nCOMMIT\n";
        let rule = Forward::input(
            &json!({"port":8000,"targetHost":"192.0.2.5","targetPort":53,"note":r"share\path\"}),
            &[5173, 48101],
        )
        .unwrap();
        let text = rewrite(original, std::slice::from_ref(&rule)).unwrap();
        assert!(text.contains(ESCAPED_COMMENTS));
        assert_eq!(read(&text)[0].row(None)["note"], r"share\path\");
        let legacy = text.replace(&format!("{ESCAPED_COMMENTS}\n"), "");
        assert_eq!(read(&legacy)[0].row(None)["note"], r"share\\path\\");
    }
}
