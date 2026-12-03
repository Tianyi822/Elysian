use super::{
    Ticket, digest,
    events::{Outcome, ToolError},
};
use crate::{
    firewall,
    harness::schema,
    http::Ports,
    logs::{self, Logs},
    maintenance::Maintenance,
    platform::dependencies::Dependencies,
    startup::{BUILD_TIME, RELEASE_TAG},
};
use serde::Deserialize;
use serde_json::{Value, value::RawValue};
use std::{io, sync::LazyLock};
use tokio_util::sync::CancellationToken;

#[derive(Clone, Default)]
pub(crate) struct HostTools {
    pub(crate) dependencies: Option<Dependencies>,
    pub(crate) logs: Option<Logs>,
    pub(crate) firewall: Option<firewall::Service>,
    pub(crate) panel: Option<PanelReads>,
    pub(crate) web: bool,
}

#[derive(Clone)]
pub(crate) struct PanelReads {
    pub(crate) maintenance: Maintenance,
    pub(crate) ports: Ports,
    pub(crate) commit: &'static str,
}

#[derive(Clone, Copy, Deserialize)]
enum Kind {
    #[serde(rename = "platform_dependencies")]
    Dependencies,
    #[serde(rename = "logs_read")]
    Logs,
    #[serde(rename = "firewall_snapshot")]
    FirewallSnapshot,
    #[serde(rename = "firewall_rule_ensure")]
    FirewallEnsure,
    #[serde(rename = "firewall_ip_unblock")]
    FirewallUnblock,
    #[serde(rename = "web_fetch")]
    WebFetch,
    #[serde(rename = "panel_info")]
    PanelInfo,
    #[serde(rename = "panel_update_check")]
    PanelCheck,
    #[serde(rename = "panel_update_history")]
    PanelHistory,
}

pub(super) struct Tool {
    pub(super) name: &'static str,
    pub(super) descriptor: &'static RawValue,
    parameters: &'static RawValue,
    digest: String,
    kind: Kind,
}

static CATALOG: LazyLock<Vec<Tool>> = LazyLock::new(|| {
    #[derive(Deserialize)]
    struct Descriptor<'a> {
        name: &'a str,
        parameters: &'a RawValue,
    }
    serde_json::from_str::<Vec<&RawValue>>(include_str!("host-tool-catalog.json"))
        .expect("valid frozen host tool catalog")
        .into_iter()
        .map(|descriptor| {
            let parsed: Descriptor<'_> =
                serde_json::from_str(descriptor.get()).expect("valid host tool descriptor");
            let kind = Kind::deserialize(serde::de::value::StrDeserializer::<
                serde::de::value::Error,
            >::new(parsed.name))
            .expect("registered host tool");
            Tool {
                name: parsed.name,
                descriptor,
                parameters: parsed.parameters,
                digest: digest(descriptor.get().as_bytes()),
                kind,
            }
        })
        .collect()
});

pub(super) fn by_digest(expected: &str) -> Option<&'static Tool> {
    CATALOG.iter().find(|tool| tool.digest == expected)
}

pub(crate) fn firewall_write(name: &str) -> bool {
    matches!(name, "firewall_rule_ensure" | "firewall_ip_unblock")
}

#[derive(Clone)]
pub(super) struct Bound {
    tool: &'static Tool,
    backend: Backend,
}

#[derive(Clone)]
enum Backend {
    Dependencies(Dependencies),
    Logs(Logs),
    Firewall(firewall::Service),
    FirewallWrite(firewall::Service, Maintenance),
    WebFetch,
    Panel(PanelReads),
}

pub(super) enum Arguments {
    Empty,
    FirewallWrite(firewall::AgentMutation, String),
    Url(String),
    Logs(logs::Kind, i64),
    Check(String),
    History(String, u16),
}

impl HostTools {
    pub(super) fn current_descriptors(&self) -> impl Iterator<Item = Box<RawValue>> + '_ {
        CATALOG
            .iter()
            .filter(|tool| match tool.kind {
                Kind::Dependencies => self.dependencies.is_some(),
                Kind::Logs => self.logs.is_some(),
                Kind::FirewallSnapshot => self.firewall.is_some(),
                Kind::FirewallEnsure | Kind::FirewallUnblock => {
                    self.firewall.is_some() && self.panel.is_some()
                }
                Kind::WebFetch => self.web,
                Kind::PanelInfo | Kind::PanelCheck | Kind::PanelHistory => self.panel.is_some(),
            })
            .map(|tool| tool.descriptor.to_owned())
    }

    pub(super) fn bind(&self, tool: &'static Tool) -> Option<Bound> {
        let backend = match tool.kind {
            Kind::Dependencies => Backend::Dependencies(self.dependencies.clone()?),
            Kind::Logs => Backend::Logs(self.logs.clone()?),
            Kind::FirewallSnapshot => Backend::Firewall(self.firewall.clone()?),
            Kind::FirewallEnsure | Kind::FirewallUnblock => Backend::FirewallWrite(
                self.firewall.clone()?,
                self.panel.as_ref()?.maintenance.clone(),
            ),
            Kind::WebFetch if self.web => Backend::WebFetch,
            Kind::WebFetch => return None,
            Kind::PanelInfo | Kind::PanelCheck | Kind::PanelHistory => {
                Backend::Panel(self.panel.clone()?)
            }
        };
        Some(Bound { tool, backend })
    }
}

impl Bound {
    pub(super) fn name(&self) -> &'static str {
        self.tool.name
    }

    pub(super) fn arguments(&self, value: &Value, raw: &RawValue) -> kardia::Result<Arguments> {
        schema::check(self.tool.parameters, raw)
            .map_err(|error| format!("tool-arguments-rejected: {error}"))?;
        let channel = || {
            value["channel"]
                .as_str()
                .map(str::to_owned)
                .ok_or_else(|| "tool-arguments-rejected: 更新策略无效".to_owned())
        };
        match self.tool.kind {
            Kind::Dependencies | Kind::FirewallSnapshot | Kind::PanelInfo => Ok(Arguments::Empty),
            Kind::WebFetch => Ok(Arguments::Url(
                value["url"]
                    .as_str()
                    .ok_or("tool-arguments-rejected: 网页地址无效")?
                    .into(),
            )),
            Kind::FirewallEnsure | Kind::FirewallUnblock => {
                let target = value["id"]
                    .as_str()
                    .ok_or("tool-arguments-rejected: 防火墙目标无效")?;
                let mutation = if matches!(self.tool.kind, Kind::FirewallEnsure) {
                    firewall::AgentMutation::EnsureRule
                } else {
                    firewall::AgentMutation::UnblockIp
                };
                Ok(Arguments::FirewallWrite(mutation, target.into()))
            }
            Kind::Logs => {
                let kind = match value["category"].as_str() {
                    Some("runtime") => logs::Kind::Runtime,
                    Some("operation") => logs::Kind::Operation,
                    Some("login") => logs::Kind::Login,
                    _ => return Err("tool-arguments-rejected: 日志类别未开放".into()),
                };
                let limit = value["limit"].as_f64().unwrap_or_default();
                if !(1.0..=100.0).contains(&limit) {
                    return Err("tool-arguments-rejected: 日志条数须为 1–100".into());
                }
                Ok(Arguments::Logs(kind, limit as i64))
            }
            Kind::PanelCheck => Ok(Arguments::Check(channel()?)),
            Kind::PanelHistory => {
                let limit = value["limit"].as_f64().unwrap_or_default();
                if limit > 100.0 {
                    return Err("tool-arguments-rejected: 更新历史最多读取 100 条".into());
                }
                let limit = if limit <= 0.0 { 20 } else { limit as u16 };
                Ok(Arguments::History(channel()?, limit))
            }
        }
    }

    pub(super) async fn invoke(
        self,
        args: Arguments,
        ticket: Ticket,
        cancel: CancellationToken,
    ) -> Outcome {
        let check = cancel.clone();
        let admission = ticket.clone();
        tokio::task::spawn_blocking(move || admission.consume_backend(&check))
            .await
            .map_err(|_| "宿主工具授权检查异常退出")??;
        let args = match (&self.backend, args) {
            (
                Backend::FirewallWrite(service, maintenance),
                Arguments::FirewallWrite(mutation, id),
            ) => {
                let permit = maintenance
                    .try_admit()
                    .await
                    .map_err(|_| firewall_rejected("维护期间暂停防火墙操作".into()))?;
                let recheck = cancel.clone();
                return service
                    .agent_mutate(mutation, id, Some(permit), cancel, move || async move {
                        tokio::task::spawn_blocking(move || ticket.recheck_backend(&recheck))
                            .await
                            .map_err(|_| io::Error::other("防火墙工具授权检查异常退出"))?
                            .map_err(io::Error::other)
                    })
                    .await
                    .map_err(|error| {
                        if error.status == axum::http::StatusCode::BAD_REQUEST {
                            firewall_rejected(error.message)
                        } else {
                            error.message.into()
                        }
                    });
            }
            (_, args) => args,
        };
        tokio::select! {
            biased;
            _ = cancel.cancelled() => Err("调用已取消".into()),
            result = self.read(args) => result,
        }
    }

    async fn read(self, args: Arguments) -> Outcome {
        match (self.backend, args) {
            (Backend::Dependencies(probe), Arguments::Empty) => Ok(probe.agent_states().await),
            (Backend::Firewall(service), Arguments::Empty) => service
                .agent_snapshot()
                .await
                .map_err(|_| "读取防火墙状态与规则失败".into()),
            (Backend::WebFetch, Arguments::Url(url)) => {
                let page =
                    crate::web_fetch::fetch(&url)
                        .await
                        .map_err(|error| ToolError::Business {
                            code: error.code,
                            message: error.message,
                            not_dispatched: false,
                        })?;
                serde_json::to_value(&page).map_err(|_| "网页读取回执无法序列化".into())
            }
            (Backend::Logs(logs), Arguments::Logs(kind, limit)) => {
                tokio::task::spawn_blocking(move || logs.agent_page(kind, limit))
                    .await
                    .map_err(|_| "读取日志服务异常退出")?
                    .map_err(|error| match error {
                        logs::Error::Invalid(message) => message.into(),
                        logs::Error::Unavailable => "日志读取能力未就绪".into(),
                    })
            }
            (Backend::Panel(panel), Arguments::Empty) => tokio::task::spawn_blocking(move || {
                panel
                    .maintenance
                    .agent_info(panel.ports, panel.commit, BUILD_TIME, RELEASE_TAG)
            })
            .await
            .map_err(|_| "读取面板信息服务异常退出")?
            .map_err(|_| "读取面板信息失败".into()),
            (Backend::Panel(panel), Arguments::Check(channel)) => panel
                .maintenance
                .agent_check_update(&channel, panel.commit)
                .await
                .map_err(|_| "检查面板更新失败".into()),
            (Backend::Panel(panel), Arguments::History(channel, limit)) => panel
                .maintenance
                .agent_update_history(&channel, panel.commit, limit)
                .await
                .map_err(|_| "读取面板更新日志失败".into()),
            _ => unreachable!("arguments validated against host read descriptor"),
        }
    }
}

fn firewall_rejected(message: String) -> ToolError {
    ToolError::Business {
        code: "firewall-request-rejected",
        message,
        not_dispatched: true,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        docker::{Docker, Mode, Policy},
        harness::dispatch::{frozen_builtin, snapshot_digest},
        platform::{Platform, SystemSource},
        tools::{
            Authority, Binding, Catalogs, ContentTools, ReadTools, Registry, arguments_digest,
        },
    };
    use serde_json::{json, value::to_raw_value};
    use std::{
        fs,
        path::PathBuf,
        sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        },
    };

    #[test]
    fn host_tools_match_frozen_go_catalog_and_approval_policy() {
        let inventory: Value =
            serde_json::from_str(include_str!("../../../compat/go-inventory.json")).unwrap();
        let rows = inventory["tools"].as_array().unwrap();
        assert_eq!(CATALOG.len(), 9);
        for tool in CATALOG.iter() {
            let row = rows.iter().find(|row| row["name"] == tool.name).unwrap();
            assert_eq!(row["registryDigest"], tool.digest);
            assert_eq!(row["agentDigest"], tool.digest);
            assert_eq!(by_digest(&tool.digest).unwrap().name, tool.name);
            let mut entry: Value = serde_json::from_str(tool.descriptor.get()).unwrap();
            entry["catalogDigest"] = json!(tool.digest);
            entry["source"] = json!("builtin");
            let read = !firewall_write(tool.name);
            entry["readOnly"] = json!(read);
            entry["ref"] = json!({"id":""});
            let mut snapshot =
                json!({"digest":"", "environment":{"sessionId":"fixture"}, "tools":[entry]});
            snapshot["digest"] = json!(snapshot_digest(&to_raw_value(&snapshot).unwrap()).unwrap());
            let frozen =
                frozen_builtin(&to_raw_value(&snapshot).unwrap(), "fixture", tool.name).unwrap();
            assert_eq!(frozen.direct_read(), read);
            assert_eq!(frozen.write_decision(), (!read).then_some("human-approval"));
        }
    }

    struct Fixture(PathBuf);

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[tokio::test]
    async fn kardia_runs_host_tools_only_with_single_use_authority() {
        let dir = std::env::temp_dir().join(crate::random_id::uuid_v4().unwrap());
        fs::create_dir(&dir).unwrap();
        let root = Fixture(dir);
        let logs = Logs::open(&root.0);
        logs.runtime("info", "fixture-password", "fixture-password");
        let checks = Arc::new(AtomicUsize::new(0));
        let authority = Authority::new({
            let checks = checks.clone();
            move |_| {
                checks.fetch_add(1, Ordering::Relaxed);
                Ok(())
            }
        });
        let docker_socket = root.0.join("docker.sock");
        let docker = Docker::discover(
            Mode::Demo,
            docker_socket.clone(),
            Policy {
                mount_root: "/srv".into(),
                reserved_ports: [22, 48100, 48101],
            },
        )
        .await;
        let catalogs = Catalogs::new_with_host_services(
            Registry::new(authority.clone(), Vec::new()),
            Platform::new(Arc::new(SystemSource), root.0.clone()),
            None,
            ReadTools::new(docker),
            None,
            None,
            ContentTools {
                host_tools: HostTools {
                    dependencies: Some(Dependencies::new(docker_socket, root.0.join("caddy.sock"))),
                    logs: Some(logs),
                    firewall: None,
                    web: true,
                    panel: Some(PanelReads {
                        maintenance: Maintenance::new(&root.0),
                        ports: Ports {
                            frontend_port: 48100,
                            backend_port: 48101,
                        },
                        commit: "fixture-commit",
                    }),
                },
                ..Default::default()
            },
        );
        let cancel = CancellationToken::new();
        for (name, arguments) in [
            ("platform_dependencies", json!({})),
            ("logs_read", json!({"category":"runtime", "limit":1})),
            ("panel_info", json!({})),
            ("web_fetch", json!({"url":"http://127.0.0.1/private"})),
        ] {
            let before = checks.load(Ordering::Relaxed);
            let descriptor = CATALOG.iter().find(|tool| tool.name == name).unwrap();
            let lease = catalogs
                .acquire(&descriptor.digest, cancel.clone())
                .await
                .unwrap();
            let handler = lease.lookup(name).unwrap();
            let ticket = authority
                .issue(Binding {
                    run: "fixture".into(),
                    operation: "operation".into(),
                    dispatch: "dispatch".into(),
                    tool: name.into(),
                    catalog: descriptor.digest.clone(),
                    snapshot_digest: "snapshot".into(),
                    arguments_digest: arguments_digest(&arguments).unwrap(),
                })
                .unwrap();
            let response = handler
                .execute(ticket.clone(), arguments.clone(), cancel.clone())
                .await;
            if name == "web_fetch" {
                assert!(response.unwrap_err().contains("只允许公网网址"));
                assert_eq!(checks.load(Ordering::Relaxed), before + 3);
                continue;
            }
            let response = response.unwrap();
            match name {
                "platform_dependencies" => {
                    assert_eq!(response, json!({"docker":"missing", "caddy":"missing"}))
                }
                "logs_read" => {
                    assert_eq!(response["textOmitted"], true);
                    assert_eq!(response["entries"][0]["source"], "other");
                    assert!(!response.to_string().contains("fixture-password"));
                }
                "panel_info" => {
                    assert_eq!(response["commit"], "fixture-commit");
                    assert_eq!(
                        response["ports"],
                        json!({"frontendPort":48100,"backendPort":48101})
                    );
                    assert_eq!(response["activeTask"], Value::Null);
                    assert_eq!(response["lastTask"], Value::Null);
                }
                _ => unreachable!(),
            }
            assert_eq!(checks.load(Ordering::Relaxed), before + 3);
            assert!(
                handler
                    .execute(ticket, arguments, cancel.clone())
                    .await
                    .unwrap_err()
                    .contains("已使用")
            );
        }
        catalogs.close().await.unwrap();
    }
}
