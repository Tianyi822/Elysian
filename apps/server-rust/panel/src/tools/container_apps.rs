use super::{
    Ticket, digest,
    events::{Outcome, ToolError},
};
use crate::{
    container_apps::{self, BuildInput, BuildIntent, Error, Service},
    docker::Docker,
    task_records::Reference,
};
use serde::Deserialize;
use serde_json::{Value, json, value::RawValue};
use std::{
    sync::{Arc, LazyLock},
    time::Duration,
};
use tokio_util::sync::CancellationToken;

#[derive(Deserialize)]
struct Descriptor<'a> {
    name: &'a str,
    parameters: &'a RawValue,
    metadata: Metadata<'a>,
}

#[derive(Deserialize)]
struct Metadata<'a> {
    version: &'a str,
}

struct Entry {
    digest: String,
    raw: &'static RawValue,
    descriptor: Descriptor<'static>,
}

static CATALOG: LazyLock<Vec<Entry>> = LazyLock::new(|| {
    serde_json::from_str::<Vec<&RawValue>>(include_str!("container-app-catalog.json"))
        .expect("valid frozen container application catalog")
        .into_iter()
        .map(|raw| Entry {
            digest: digest(raw.get().as_bytes()),
            descriptor: serde_json::from_str(raw.get()).expect("valid container application tool"),
            raw,
        })
        .collect()
});

#[derive(Clone)]
pub(crate) struct Apps {
    pub(crate) service: Arc<Service>,
    pub(crate) docker: Docker,
}

#[derive(Clone, Copy)]
pub(super) struct Tool {
    pub(super) name: &'static str,
    pub(super) descriptor: &'static RawValue,
    parameters: &'static RawValue,
}

pub(super) enum Arguments {
    Read(Value),
    Preview(String, BuildInput),
    Write(Value),
    Build(String, BuildIntent),
}

impl Tool {
    pub(super) fn for_digest(expected: &str) -> Option<Self> {
        let entry = CATALOG.iter().find(|entry| entry.digest == expected)?;
        Some(Self {
            name: entry.descriptor.name,
            descriptor: entry.raw,
            parameters: entry.descriptor.parameters,
        })
    }

    pub(super) fn current_descriptors() -> impl Iterator<Item = Box<RawValue>> {
        CATALOG
            .iter()
            .filter(|entry| {
                let name = entry.descriptor.name;
                !(name == "app_workspace_write" && entry.descriptor.metadata.version == "1")
                    && retired_replacement(name).is_none()
            })
            .map(|entry| entry.raw.to_owned())
    }

    pub(super) fn arguments(self, raw: &RawValue, mut value: Value) -> kardia::Result<Arguments> {
        crate::harness::schema::check(self.parameters, raw)
            .map_err(|error| format!("tool-arguments-rejected: {error}"))?;
        let invalid = |error: Error| format!("tool-arguments-rejected: {error}");
        if asynchronous(self.name) {
            let (slug, intent) = BuildIntent::parse(self.name, value).map_err(invalid)?;
            return Ok(Arguments::Build(slug, intent));
        }
        if self.name == "app_build_preview" {
            let slug = value
                .as_object_mut()
                .expect("validated object")
                .remove("slug")
                .and_then(|value| value.as_str().map(str::to_owned))
                .expect("validated slug");
            return Ok(Arguments::Preview(
                slug,
                BuildInput::decode(value, false).map_err(invalid)?,
            ));
        }
        if self.name == "app_workspace_write" {
            match (value.get("content"), value.get("remove")) {
                (Some(_), None) | (None, Some(Value::Bool(true))) => (),
                (None, Some(Value::Bool(false))) => {
                    return Err(
                        "tool-arguments-rejected: remove 仅接受 true；写入内容请改提供 content"
                            .into(),
                    );
                }
                _ => {
                    return Err(
                        "tool-arguments-rejected: content 与 remove 必须且只能提供一项".into(),
                    );
                }
            }
        }
        Ok(if write_tool(self.name) {
            Arguments::Write(value)
        } else {
            Arguments::Read(value)
        })
    }

    pub(super) async fn invoke(
        self,
        apps: Apps,
        args: Arguments,
        ticket: Ticket,
        cancel: CancellationToken,
    ) -> Outcome {
        let name = self.name;
        let service = apps.service;
        match args {
            Arguments::Read(args) => {
                let _guard = if name == "app_workspace_snapshot" {
                    let slug = args["slug"].as_str().unwrap_or_default();
                    Some(tokio::select! {
                        biased;
                        _ = cancel.cancelled() => return Err("调用已取消".into()),
                        result = service.lock(slug) => result.map_err(domain_error)?,
                    })
                } else {
                    None
                };
                blocking(move || {
                    let _guard = _guard;
                    ticket.consume_backend(&cancel)?;
                    service
                        .agent_read(name, args, &cancel)
                        .map_err(domain_error)
                })
                .await
            }
            Arguments::Write(args) => {
                let slug = args["slug"].as_str().unwrap_or_default();
                let guard = tokio::select! {
                    biased;
                    _ = cancel.cancelled() => return Err("调用已取消".into()),
                    result = async {
                        if name == "app_workspace_create" { service.lock(slug).await } else { service.lock_editable(slug).await }
                    } => result.map_err(domain_error)?,
                };
                blocking(move || {
                    let _guard = guard;
                    ticket.consume_backend(&cancel)?;
                    service
                        .agent_write(name, args, &cancel)
                        .map_err(domain_error)
                })
                .await
            }
            Arguments::Preview(slug, input) => {
                let docker = apps
                    .docker
                    .service()
                    .ok_or_else(|| not_dispatched("镜像构建服务不可用"))?;
                let preview = async {
                    let _guard = service.lock(&slug).await.map_err(domain_error)?;
                    let workspace = blocking(move || {
                        ticket.consume_backend(&cancel)?;
                        service
                            .directory(&slug)
                            .map(|path| (slug, path))
                            .map_err(domain_error)
                    })
                    .await?;
                    input
                        .inspect(workspace.0, workspace.1, docker)
                        .await
                        .map(container_apps::agent_preview)
                        .map_err(domain_error)
                };
                tokio::time::timeout(Duration::from_secs(60), preview)
                    .await
                    .map_err(|_| "镜像构建预览超时")?
            }
            Arguments::Build(slug, BuildIntent::Submit(input)) => {
                if apps.docker.service().is_none() {
                    return Err(not_dispatched("镜像构建服务不可用"));
                }
                let row = service
                    .submit_build(slug, input, apps.docker, None, Some((ticket, cancel)))
                    .await
                    .map_err(domain_error)?;
                Ok(submission(
                    container_apps::build_summary(&row),
                    container_apps::build_reference(&row),
                ))
            }
            Arguments::Build(slug, BuildIntent::Cancel(id)) => {
                blocking(move || {
                    ticket.consume_backend(&cancel)?;
                    let row = service
                        .find_agent_build(&BuildIntent::Cancel(id.clone()).reference(slug.clone()))
                        .map_err(domain_error)?
                        .ok_or_else(|| not_dispatched("镜像构建任务不存在"))?;
                    service.cancel_build(&slug, &id).map_err(domain_error)?;
                    Ok(submission(
                        json!({"id":id, "cancelRequested":true}),
                        container_apps::build_reference(&row),
                    ))
                })
                .await
            }
        }
    }
}

fn submission(value: Value, task: Reference) -> Value {
    json!({"value":value, "task":task})
}

async fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> std::result::Result<T, ToolError> + Send + 'static,
) -> std::result::Result<T, ToolError> {
    tokio::task::spawn_blocking(work)
        .await
        .map_err(|_| "容器应用工具执行异常退出")?
}

fn not_dispatched(message: impl Into<String>) -> ToolError {
    ToolError::Business {
        code: "container-app-rejected",
        message: message.into(),
        not_dispatched: true,
    }
}

fn domain_error(error: Error) -> ToolError {
    match error {
        Error::Invalid(_) | Error::Missing(_) | Error::Conflict(_) | Error::TooLarge(_) => {
            not_dispatched(error.to_string())
        }
        Error::Storage(_) => error.to_string().into(),
    }
}

pub(crate) fn asynchronous(name: &str) -> bool {
    matches!(name, "app_build_submit" | "build_cancel")
}

pub(crate) fn write_tool(name: &str) -> bool {
    asynchronous(name)
        || matches!(
            name,
            "app_workspace_create"
                | "app_workspace_remove"
                | "app_workspace_write"
                | "app_workspace_remove_file"
        )
}

pub(crate) fn task_intent(
    name: &str,
    arguments: &str,
) -> std::result::Result<Reference, &'static str> {
    let value = serde_json::from_str(arguments).map_err(|_| "构建任务参数无效")?;
    let (slug, intent) = BuildIntent::parse(name, value).map_err(|_| "构建任务缺少固定任务身份")?;
    Ok(intent.reference(slug))
}

pub(crate) fn retired_replacement(name: &str) -> Option<&'static str> {
    match name {
        "app_build_logs" => Some("build_get"),
        "app_directory" => Some("app_lookup"),
        "app_workspace_remove_file" => Some("app_workspace_write"),
        _ => None,
    }
}

pub(crate) fn search_names(name: &str) -> &'static [&'static str] {
    match name {
        "build_get" => &["构建日志", "build logs"],
        "app_lookup" => &["宿主目录", "工作区目录", "compose 挂载"],
        _ => &[],
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        docker::{Mode, Policy},
        platform::{Platform, SystemSource},
        tools::{
            Authority, Binding, Catalogs, ContentTools, Registry, arguments_digest,
            docker::ReadTools,
        },
    };
    use std::{fs, path::PathBuf};

    #[test]
    fn all_container_app_descriptors_match_the_frozen_go_catalog() {
        let inventory: Value =
            serde_json::from_str(include_str!("../../../compat/go-inventory.json")).unwrap();
        let expected: Vec<_> = inventory["tools"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|row| {
                let name = row["name"].as_str().unwrap();
                name.starts_with("app_")
                    || name.starts_with("build_")
                    || name.starts_with("workspace_")
                    || name == "compose_check"
            })
            .collect();
        assert_eq!(expected.len(), 17);
        assert_eq!(CATALOG.len(), 18);
        for row in expected {
            let tool = Tool::for_digest(row["agentDigest"].as_str().unwrap()).unwrap();
            assert_eq!(row["name"], tool.name);
        }
        let legacy =
            Tool::for_digest("1b9e70c486daeafeb75d19719803d8d5502a51dee3500a0369ac1969aefc7245")
                .unwrap();
        assert_eq!(legacy.name, "app_workspace_write");
        let args =
            json!({"slug":"demo", "path":"note.txt", "expectedDigest":"digest", "remove":true});
        let raw = serde_json::value::to_raw_value(&args).unwrap();
        assert!(legacy.arguments(&raw, args).is_err());
        assert_eq!(Tool::current_descriptors().count(), 14);
    }

    struct Fixture(PathBuf);

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[tokio::test]
    async fn plugin_uses_shared_workspace_and_frozen_digest_to_guard_writes() {
        let root = Fixture(std::env::temp_dir().join(crate::random_id::uuid_v4().unwrap()));
        let service = Arc::new(Service::new(&root.0, &root.0));
        let docker = Docker::discover(
            Mode::Container,
            root.0.join("missing.sock"),
            Policy {
                mount_root: root.0.to_string_lossy().into_owned(),
                reserved_ports: [22, 48100, 48101],
            },
        )
        .await;
        let authority = Authority::new(|_| Ok(()));
        let catalogs = Catalogs::new_with_host_services(
            Registry::new(authority.clone(), vec![]),
            Platform::new(Arc::new(SystemSource), root.0.clone()),
            None,
            ReadTools::new(docker.clone()),
            None,
            None,
            ContentTools {
                websites: None,
                apps: Some(Apps {
                    service: service.clone(),
                    docker,
                }),
                ..Default::default()
            },
        );
        let call = |name: &'static str, version: &'static str, args: Value| {
            let auth = authority.clone();
            let catalogs = catalogs.clone();
            async move {
                let entry = CATALOG
                    .iter()
                    .find(|entry| {
                        entry.descriptor.name == name
                            && entry.descriptor.metadata.version == version
                    })
                    .unwrap();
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
                let cancel = CancellationToken::new();
                let lease = catalogs
                    .acquire(&entry.digest, cancel.clone())
                    .await
                    .unwrap();
                let result = lease
                    .lookup(name)
                    .unwrap()
                    .execute(ticket, args, cancel)
                    .await;
                lease.release().await.unwrap();
                result
            }
        };
        let record = call(
            "app_workspace_create",
            "1",
            json!({"slug":"demo","name":"Demo"}),
        )
        .await
        .unwrap();
        assert_eq!(record["slug"], "demo");
        assert!(record.get("files").is_none());
        let snapshot = call("app_workspace_snapshot", "1", json!({"slug":"demo"}))
            .await
            .unwrap();
        assert_eq!(
            snapshot["digest"],
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        let write = |path: &str, content: &str| {
            json!({
                "slug":"demo","path":path,"content":content,"expectedDigest":snapshot["digest"],
            })
        };
        assert!(
            call("app_workspace_write", "2", write(".env.test", "a=b"))
                .await
                .is_err()
        );
        call("app_workspace_write", "1", write("note.txt", "hello"))
            .await
            .unwrap();
        assert!(
            call("app_workspace_write", "2", write("note.txt", "second"))
                .await
                .is_err()
        );
        assert_eq!(
            service.content("demo", "note.txt").unwrap().content,
            "hello"
        );
        let read = call(
            "workspace_read_file",
            "1",
            json!({"slug":"demo","path":"note.txt"}),
        )
        .await
        .unwrap();
        assert_eq!(read["content"], "hello");
        assert_eq!(read["size"], 5);
        service
            .write_content("demo", "config.txt", b"token=private-value")
            .unwrap();
        let error = call(
            "workspace_read_file",
            "1",
            json!({"slug":"demo","path":"config.txt"}),
        )
        .await
        .unwrap_err();
        assert!(!error.contains("private-value"));
        catalogs.close().await.unwrap();
    }
}
