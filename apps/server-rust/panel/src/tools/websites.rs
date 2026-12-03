use super::{Ticket, digest, events::Outcome};
use crate::websites::{AgentRead, AgentWrite, ReadInput, Websites, WriteInput};
use serde::Deserialize;
use serde_json::value::RawValue;
use std::sync::LazyLock;
use tokio_util::sync::CancellationToken;

#[derive(Deserialize)]
struct Descriptor<'a> {
    name: &'a str,
    parameters: &'a RawValue,
}

struct CatalogEntry {
    digest: String,
    raw: &'static RawValue,
    descriptor: Descriptor<'static>,
}

static CATALOG: LazyLock<Vec<CatalogEntry>> = LazyLock::new(|| {
    serde_json::from_str::<Vec<&RawValue>>(include_str!("website-catalog.json"))
        .expect("valid frozen website catalog")
        .into_iter()
        .map(|raw| CatalogEntry {
            digest: digest(raw.get().as_bytes()),
            descriptor: serde_json::from_str(raw.get()).expect("valid frozen website descriptor"),
            raw,
        })
        .collect()
});

#[derive(Clone, Copy)]
pub(super) struct Tool {
    pub(super) name: &'static str,
    pub(super) descriptor: &'static RawValue,
    parameters: &'static RawValue,
    action: Action,
}

#[derive(Clone, Copy)]
enum Action {
    Read(AgentRead),
    Write(AgentWrite),
}

pub(super) enum Arguments {
    Read(ReadInput),
    Write(Box<WriteInput>),
}

impl Tool {
    fn from_entry(entry: &'static CatalogEntry) -> Option<Self> {
        let name = entry.descriptor.name;
        let action = match name {
            "website_list" => AgentRead::List,
            "caddy_config_current" => AgentRead::Caddy,
            "website_runtimes" => AgentRead::Runtimes,
            "website_source_get" | "website_source_analysis" => AgentRead::Source,
            "website_deployments_list" => AgentRead::Tasks,
            "website_deployment_get" => AgentRead::Task,
            "website_deployment_logs" => AgentRead::TaskLogs,
            "website_logs" => AgentRead::Logs,
            _ => {
                return Some(Self {
                    name,
                    descriptor: entry.raw,
                    parameters: entry.descriptor.parameters,
                    action: Action::Write(AgentWrite::named(name)?),
                });
            }
        };
        Some(Self {
            name,
            descriptor: entry.raw,
            parameters: entry.descriptor.parameters,
            action: Action::Read(action),
        })
    }

    pub(super) fn for_digest(expected: &str) -> Option<Self> {
        CATALOG
            .iter()
            .find(|entry| entry.digest == expected)
            .and_then(Self::from_entry)
    }

    pub(super) fn current_descriptors() -> impl Iterator<Item = Box<RawValue>> {
        CATALOG
            .iter()
            .filter_map(Self::from_entry)
            .filter(|tool| retired_replacement(tool.name).is_none())
            .map(|tool| tool.descriptor.to_owned())
    }

    pub(super) fn arguments(self, raw: &RawValue, canonical: &str) -> kardia::Result<Arguments> {
        crate::harness::schema::check(self.parameters, raw)
            .map_err(|error| format!("tool-arguments-rejected: {error}"))?;
        Ok(match self.action {
            Action::Read(_) => Arguments::Read(
                serde_json::from_str(canonical)
                    .map_err(|_| "tool-arguments-rejected: 网站工具参数无效")?,
            ),
            Action::Write(write) => Arguments::Write(Box::new(
                WriteInput::parse(write, canonical)
                    .map_err(|error| format!("tool-arguments-rejected: {error}"))?,
            )),
        })
    }

    pub(super) async fn invoke(
        self,
        service: &Websites,
        args: Arguments,
        ticket: Ticket,
        cancel: CancellationToken,
    ) -> Outcome {
        let check = cancel.clone();
        let admission = ticket.clone();
        tokio::task::spawn_blocking(move || admission.consume_backend(&check))
            .await
            .map_err(|_| "网站工具授权检查异常退出")??;
        match (self.action, args) {
            (Action::Read(read), Arguments::Read(args)) => tokio::select! {
                biased;
                _ = cancel.cancelled() => Err("调用已取消".into()),
                result = service.agent_read(read, args) => result.map_err(|error| error.to_string().into()),
            },
            (Action::Write(write), Arguments::Write(args)) => {
                service.agent_write(write, *args, ticket, cancel).await
            }
            _ => unreachable!("arguments were decoded for the registered website tool"),
        }
    }
}

pub(crate) fn retired_replacement(name: &str) -> Option<&'static str> {
    match name {
        "website_source_analysis" => Some("website_source_get"),
        "website_deployment_logs" => Some("website_deployment_get"),
        "website_start" | "website_stop" => Some("docker_container_power"),
        _ => None,
    }
}

pub(crate) fn search_names(name: &str) -> &'static [&'static str] {
    match name {
        "website_source_get" => &["来源分析", "构建建议"],
        "website_deployment_get" => &["部署日志", "部署阶段"],
        _ => &[],
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        docker::{Docker, Mode, Policy},
        platform::{Platform, SystemSource},
        tools::{Authority, Binding, Catalogs, Registry, arguments_digest, docker::ReadTools},
    };
    use axum::{body::Body, http::Response};
    use hyper::{server::conn::http1, service::service_fn};
    use hyper_util::rt::TokioIo;
    use serde_json::{Value, json};
    use std::{convert::Infallible, fs, os::unix::fs::PermissionsExt, path::PathBuf, sync::Arc};
    use tokio::net::UnixListener;

    #[test]
    fn website_catalog_matches_frozen_go_and_retires_only_search_aliases() {
        let inventory: Value =
            serde_json::from_str(include_str!("../../../compat/go-inventory.json")).unwrap();
        let expected: Vec<_> = inventory["tools"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|row| {
                row["name"].as_str().is_some_and(|name| {
                    name.starts_with("website_") || name == "caddy_config_current"
                })
            })
            .collect();
        assert_eq!(CATALOG.len(), 16);
        assert_eq!(CATALOG.len(), expected.len());
        for (row, entry) in expected.iter().zip(&*CATALOG) {
            assert_eq!(row["name"], entry.descriptor.name);
            assert_eq!(row["agentDigest"], entry.digest);
        }
        assert_eq!(CATALOG.iter().filter_map(Tool::from_entry).count(), 16);
        assert_eq!(Tool::current_descriptors().count(), 12);
        assert_eq!(
            search_names("website_deployment_get"),
            ["部署日志", "部署阶段"]
        );
    }

    struct Fixture(PathBuf);
    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[tokio::test]
    async fn website_tools_replay_old_catalog_and_read_only_owned_facts() {
        const TASK: &str = "1edc3ae6-82e0-4d20-8c55-69f57d7c964a";
        const SOURCE: &str = "09ca66da-86b6-4339-911c-5ac844708935";
        const REQUEST: &str = "request-legacy";
        const SECRET: &str = "fixture-private-marker";
        let container = "a".repeat(64);
        let root = Fixture(
            std::env::temp_dir().join(format!("w-{}", crate::random_id::uuid_v4().unwrap())),
        );
        for (file, body) in [
            (
                "config/websites.json".into(),
                json!([{
                    "id":"site-1", "name":"Project", "kind":"html", "port":8080, "containerId":container,
                    "accessMode":"direct", "gitUrl":SECRET, "deployCommand":SECRET,
                    "certificate":{"ref":SECRET},
                }]),
            ),
            (
                format!("state/website-deployments/{TASK}.json"),
                json!({
                    "id": TASK, "sourceId": SOURCE, "projectId":"site-1", "name":"Project",
                    "input":{"requestId":REQUEST, "projectId":"site-1", "data":SECRET},
                    "createdAt":"2026-12-01T07:00:00Z", "updatedAt":"2026-12-01T07:01:00Z",
                    "state":"failed", "stage":"构建失败", "testResult":"failed", "error":SECRET
                }),
            ),
            (
                format!("tmp/website-sources/{SOURCE}/source.json"),
                json!({
                    "id": SOURCE, "type":"git", "mode":"source", "state":"failed", "name":"repository",
                    "createdAt":"2026-12-01T07:00:00Z", "expiresAt":"2026-12-01T09:00:00Z",
                    "gitUrl":SECRET, "fetchContainer":SECRET, "fetchImage":SECRET,
                    "error":SECRET, "ref":"main", "commit":"abcdef"
                }),
            ),
        ] {
            let path = root.0.join(file);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(&path, body.to_string()).unwrap();
            fs::set_permissions(path, fs::Permissions::from_mode(0o600)).unwrap();
        }
        let socket = root.0.join("engine.sock");
        let listener = UnixListener::bind(&socket).unwrap();
        let server = tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                tokio::spawn(async move {
                    let service = service_fn(
                        |request: hyper::Request<hyper::body::Incoming>| async move {
                            let body = match request.uri().path() {
                                "/v1.41/version" => json!({"ApiVersion":"1.44"}).to_string(),
                                "/config/" => {
                                    json!({"apps":{"tls":{"privateKey":SECRET},"http":{"servers":{
                                        "z":{"listen":[":8080"],"routes":[{"secret":SECRET}]}, "a":{}
                                    }}}}).to_string()
                                }
                                path if path.ends_with("/logs") => format!("ERROR {SECRET}\nwarning: retry\nready\n"),
                                _ => "[]".into(),
                            };
                            Ok::<_, Infallible>(Response::new(Body::from(body)))
                        },
                    );
                    let _ = http1::Builder::new()
                        .serve_connection(TokioIo::new(stream), service)
                        .await;
                });
            }
        });
        let engine = Docker::discover(
            Mode::Host,
            socket.clone(),
            Policy {
                mount_root: "/srv".into(),
                reserved_ports: [22, 48100, 48101],
            },
        )
        .await;
        let service = Arc::new(Websites::new(&root.0, socket, engine.clone(), None));
        assert!(service.available());
        let auth = Authority::new(|_| Ok(()));
        let catalogs = Catalogs::new_with_host_services(
            Registry::new(auth.clone(), vec![]),
            Platform::new(Arc::new(SystemSource), root.0.clone()),
            None,
            ReadTools::new(engine.clone()),
            None,
            None,
            crate::tools::ContentTools {
                websites: Some(service.clone()),
                apps: None,
                ..Default::default()
            },
        );
        let call = |name: &'static str, args: Value| {
            let auth = auth.clone();
            let catalogs = catalogs.clone();
            async move {
                let entry = CATALOG
                    .iter()
                    .find(|entry| entry.descriptor.name == name)
                    .unwrap();
                let cancel = CancellationToken::new();
                let lease = catalogs
                    .acquire(&entry.digest, cancel.clone())
                    .await
                    .unwrap();
                let handler = lease.lookup(name).unwrap();
                let ticket = auth
                    .issue(Binding {
                        run: "run".into(),
                        operation: "operation".into(),
                        dispatch: "dispatch".into(),
                        tool: name.into(),
                        arguments_digest: arguments_digest(&args).unwrap(),
                        snapshot_digest: "snapshot".into(),
                        catalog: entry.digest.clone(),
                    })
                    .unwrap();
                let result = handler.execute(ticket, args, cancel).await;
                lease.release().await.unwrap();
                result
            }
        };
        let list = call("website_list", json!({})).await.unwrap();
        assert_eq!(list[0]["id"], "site-1");
        assert!(!list.to_string().contains(SECRET));
        let caddy = call("caddy_config_current", json!({})).await.unwrap();
        assert_eq!(
            caddy,
            json!({"servers":[
            {"name":"a","listen":[],"routeCount":0}, {"name":"z","listen":[":8080"],"routeCount":1}
        ], "tlsConfigured":true})
        );
        let source = call("website_source_analysis", json!({"sourceId":SOURCE}))
            .await
            .unwrap();
        assert_eq!(source["error"], "来源准备未成功，请在网站页查看详情");
        assert!(!source.to_string().contains(SECRET));
        assert_eq!(
            source,
            call("website_source_get", json!({"sourceId":SOURCE}))
                .await
                .unwrap()
        );
        let tasks = call("website_deployments_list", json!({"id":"site-1"}))
            .await
            .unwrap();
        assert_eq!(tasks[0]["requestId"], REQUEST);
        assert!(!tasks.to_string().contains(SECRET));
        assert_eq!(
            call("website_deployments_list", json!({"id":"site-2"}))
                .await
                .unwrap(),
            json!([])
        );
        let task = call(
            "website_deployment_get",
            json!({"id":"site-1","taskId":TASK}),
        )
        .await
        .unwrap();
        assert_eq!(task, tasks[0]);
        let denied = call(
            "website_deployment_get",
            json!({"id":"site-2","taskId":TASK}),
        )
        .await;
        assert_eq!(denied.unwrap_err(), "任务不属于该网站项目");
        let logs = call(
            "website_deployment_logs",
            json!({"id":"site-1","taskId":TASK,"limit":1.0}),
        )
        .await
        .unwrap();
        assert_eq!(logs["next"], "1");
        let logs = call(
            "website_deployment_logs",
            json!({"id":"site-1","taskId":TASK,"cursor":"1"}),
        )
        .await
        .unwrap();
        assert_eq!(logs["entries"][0]["testResult"], "failed");
        assert_eq!(logs["rawWithheld"], true);
        assert!(!logs.to_string().contains(SECRET));
        assert!(
            call(
                "website_deployment_logs",
                json!({"id":"site-1","taskId":TASK,"cursor":"01"})
            )
            .await
            .is_err()
        );
        let app_logs = call("website_logs", json!({"id":"site-1"})).await.unwrap();
        assert_eq!(
            app_logs["entries"][0]["severityCounts"],
            json!({"error":1,"warning":1,"other":1})
        );
        assert_eq!(app_logs["rawWithheld"], true);
        assert!(!app_logs.to_string().contains(SECRET));
        catalogs.close().await.unwrap();
        service.close().await;
        engine.close().await;
        server.abort();
    }
}
