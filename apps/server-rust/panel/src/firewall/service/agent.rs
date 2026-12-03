use super::{Error, Host, Kind, Linux, Permit, ScanChange, Service, host, json, read_rules, rules};
use serde_json::Value;
use std::{io, net::IpAddr};
use tokio_util::sync::CancellationToken;

pub(crate) enum AgentMutation {
    EnsureRule,
    UnblockIp,
}

impl Service {
    pub(crate) async fn agent_mutate<F>(
        &self,
        mutation: AgentMutation,
        id: String,
        permit: Option<Permit>,
        cancel: CancellationToken,
        recheck: impl FnOnce() -> F + Send + 'static,
    ) -> Result<Value, Error>
    where
        F: Future<Output = io::Result<()>> + Send + 'static,
    {
        let service = self.clone();
        self.inner
            .tasks
            .spawn(async move {
                let _permit = permit;
                let _lock = host::lock(host::LOCK, &cancel).await?;
                recheck().await?;
                match mutation {
                    AgentMutation::EnsureRule => service.ensure_agent_rule(&Linux, &id).await,
                    AgentMutation::UnblockIp => service.unblock_agent_ip(&Linux, &id).await,
                }
            })
            .await
            .map_err(|error| Error::system(error.to_string()))?
    }

    async fn ensure_agent_rule(&self, host: &impl Host, id: &str) -> Result<Value, Error> {
        let (protocol, port, source) = business_rule(id, self.inner.ports)?;
        let saved = read_rules(host)
            .await
            .map_err(|_| Error::system("读取防火墙规则失败"))?;
        if rule_exists(&saved, protocol, port, source)? {
            return Ok(json!({"id":id,"changed":false}));
        }
        let source = if source == "any" { rules::ALL } else { source };
        let input = json!({"protocol":protocol,"port":port,"source":source,"policy":"allow","direction":"inbound"});
        let result = self.change_rule(host, Kind::Port, None, Some(input)).await;
        self.finish(result)
            .await
            .map_err(|_| Error::system("添加业务放行规则失败，请回读确认实际状态"))?;
        Ok(json!({"id":id,"changed":true}))
    }

    async fn unblock_agent_ip(&self, host: &impl Host, id: &str) -> Result<Value, Error> {
        if !business_ip(id) {
            return Err(Error::invalid("解封目标必须是单个规范 IP"));
        }
        let result = self
            .change_scan(host, ScanChange::Unblock(json!({"ip": id})))
            .await;
        self.finish(result)
            .await
            .map_err(|_| Error::system("解封 IP 失败，请回读确认实际状态"))?;
        Ok(json!({"id":id,"unblocked":true}))
    }
}

fn business_rule(id: &str, reserved: [u16; 3]) -> Result<(&str, u16, &str), Error> {
    let mut parts = id.splitn(3, ':');
    let (Some(protocol @ ("tcp" | "udp")), Some(raw_port), Some(source)) =
        (parts.next(), parts.next(), parts.next())
    else {
        return Err(Error::invalid("业务规则标识无效"));
    };
    let port = raw_port
        .parse::<u16>()
        .ok()
        .filter(|port| *port >= 1024 && port.to_string() == raw_port)
        .ok_or_else(|| Error::invalid("仅允许明确的非特权业务端口"))?;
    if reserved.contains(&port) {
        return Err(Error::invalid("不能变更系统入口规则"));
    }
    if source != "any" && !business_ip(source) {
        return Err(Error::invalid(
            "规则来源必须是一个规范业务 IP 或 any（所有 IP）",
        ));
    }
    Ok((protocol, port, source))
}

fn business_ip(value: &str) -> bool {
    value.parse::<IpAddr>().is_ok_and(|address| {
        address.to_string() == value
            && match address.to_canonical() {
                IpAddr::V4(ip) => {
                    !ip.is_unspecified()
                        && !ip.is_broadcast()
                        && !ip.is_loopback()
                        && !ip.is_multicast()
                        && !ip.is_link_local()
                }
                IpAddr::V6(ip) => {
                    !ip.is_unspecified()
                        && !ip.is_loopback()
                        && !ip.is_multicast()
                        && !ip.is_unicast_link_local()
                }
            }
    })
}

fn rule_exists(
    rows: &[rules::Rule],
    protocol: &str,
    port: u16,
    source: &str,
) -> Result<bool, Error> {
    let mut matching = rows.iter().filter(|rule| {
        !rule.outbound
            && rule
                .port
                .as_ref()
                .is_some_and(|(range, proto)| range.start == port && proto == protocol)
    });
    if matching.clone().any(|rule| {
        rule.action == "allow"
            && rule.source == source
            && rule
                .port
                .as_ref()
                .is_some_and(|(range, _)| range.end.is_none())
    }) {
        return Ok(true);
    }
    if let Some(rule) = matching.next() {
        let (range, _) = rule.port.as_ref().expect("matching port rule");
        let ports = range
            .end
            .map_or_else(|| port.to_string(), |end| format!("{port}–{end}"));
        let policy = match rule.action.as_str() {
            "deny" | "reject" => "拒绝",
            "limit" => "限连",
            _ => "放行",
        };
        let source = if rule.source == "any" {
            rules::ALL
        } else {
            &rule.source
        };
        return Err(Error::invalid(format!(
            "端口 {ports}/{protocol} 已有规则（入站{policy}，来源 {source}）；同一协议的同一端口只能有一条规则，放行工具不改动已有规则，请到安全页调整"
        )));
    }
    Ok(false)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::firewall::scan::{self, Config, Family};
    use std::{path::Path, sync::Mutex};

    struct Fixture {
        rules: Mutex<Vec<String>>,
        recent: Mutex<String>,
        before: String,
        writes: Mutex<Vec<String>>,
    }

    impl Host for Fixture {
        async fn read(&self, path: &str) -> io::Result<String> {
            match path {
                host::BEFORE => Ok(self.before.clone()),
                host::DEFAULT => Ok("IPV6=yes".into()),
                "/proc/net/xt_recent/ELYSIAN_SCAN_BANNED" => {
                    Ok(self.recent.lock().unwrap().clone())
                }
                _ => Err(io::ErrorKind::NotFound.into()),
            }
        }

        async fn run(&self, binary: &str, args: &[&str], _: &str) -> io::Result<String> {
            match (binary, args) {
                ("ufw", ["show", "added"]) => Ok(self.rules.lock().unwrap().join("\n")),
                ("ufw", ["status", "verbose"]) => Ok("Status: active".into()),
                ("ss", ["-Hultn"]) => Ok(String::new()),
                ("ufw", ["allow", rule]) => {
                    self.writes.lock().unwrap().push(format!("allow {rule}"));
                    self.rules.lock().unwrap().push(format!("ufw allow {rule}"));
                    Ok(String::new())
                }
                _ => Err(io::Error::other(format!(
                    "unexpected command {binary} {args:?}"
                ))),
            }
        }

        async fn write(&self, path: &Path, content: &str) -> io::Result<()> {
            assert_eq!(path, Path::new("/proc/net/xt_recent/ELYSIAN_SCAN_BANNED"));
            assert_eq!(content, "-192.0.2.7\n");
            self.writes.lock().unwrap().push(content.trim().to_owned());
            *self.recent.lock().unwrap() = "src=192.0.2.8 ttl: 42\n".into();
            Ok(())
        }
    }

    #[tokio::test]
    async fn agent_mutations_keep_existing_rules_and_confirm_the_single_target() {
        let dir = nix::unistd::mkdtemp(&std::env::temp_dir().join("ely-fw.XXXXXXXX")).unwrap();
        let service = Service::open(&dir, 48100, 48101, 48100, false);
        let fixture = Fixture {
            rules: Mutex::new(vec!["ufw deny 8081:9000/tcp".into()]),
            recent: Mutex::new("src=192.0.2.7 ttl: 42\nsrc=192.0.2.8 ttl: 42\n".into()),
            before: scan::rewrite("*filter\nCOMMIT\n", Some(&Config::default()), Family::V4)
                .unwrap(),
            writes: Mutex::default(),
        };
        for id in [
            "tcp:22:any",
            "tcp:48100:any",
            "udp:48101:any",
            "tcp:08080:any",
            "tcp:8080:127.0.0.1",
            "tcp:8080:fe80::1",
            "tcp:8080:192.0.2.0/24",
            "tcp:8080:ANY",
        ] {
            assert!(
                service.ensure_agent_rule(&fixture, id).await.is_err(),
                "{id}"
            );
        }
        assert!(business_rule("tcp:8080:2001:db8::10", [48100, 48101, 48100]).is_ok());
        let conflict = service
            .ensure_agent_rule(&fixture, "tcp:8081:any")
            .await
            .unwrap_err();
        assert!(
            conflict
                .message
                .contains("端口 8081–9000/tcp 已有规则（入站拒绝，来源 所有IP）")
        );
        assert!(fixture.writes.lock().unwrap().is_empty());
        let id = "tcp:8080:any";
        assert_eq!(
            service.ensure_agent_rule(&fixture, id).await.unwrap(),
            json!({"id":id,"changed":true})
        );
        assert_eq!(
            service.ensure_agent_rule(&fixture, id).await.unwrap(),
            json!({"id":id,"changed":false})
        );
        assert!(
            service
                .ensure_agent_rule(&fixture, "tcp:8080:192.0.2.7")
                .await
                .is_err()
        );
        assert!(
            service
                .unblock_agent_ip(&fixture, "192.0.2.0/24")
                .await
                .is_err()
        );
        assert_eq!(
            service
                .unblock_agent_ip(&fixture, "192.0.2.7")
                .await
                .unwrap(),
            json!({"id":"192.0.2.7","unblocked":true})
        );
        assert!(
            service
                .unblock_agent_ip(&fixture, "192.0.2.7")
                .await
                .is_err()
        );
        assert!(fixture.recent.lock().unwrap().contains("192.0.2.8"));
        assert_eq!(
            *fixture.writes.lock().unwrap(),
            ["allow 8080/tcp", "-192.0.2.7"]
        );
        drop(service);
        std::fs::remove_dir_all(dir).unwrap();
    }
}
