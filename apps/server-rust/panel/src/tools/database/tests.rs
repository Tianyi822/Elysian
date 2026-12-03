use super::*;
use crate::{
    docker::{Mode, Policy},
    harness::dispatch::{frozen_builtin, snapshot_digest},
    platform::{DiskUsage, HostSource, Platform},
    tools::{Authority, Binding, Catalogs, Registry, docker::ReadTools},
};
use axum::{body::Body, http::Response};
use hyper::{server::conn::http1, service::service_fn};
use hyper_util::rt::TokioIo;
use serde_json::{json, value::to_raw_value};
use std::{
    convert::Infallible,
    fs,
    os::unix::fs::{DirBuilderExt, PermissionsExt},
    path::{Path, PathBuf},
    sync::atomic::{AtomicU32, Ordering},
};
use tokio::net::UnixListener;

mod provision;

const CATALOG: &str = "09bbcdebfe8d3a1076c430f24d52eb91d6bec05cd9b1eba37a8acf199ff66e95";
const OLDER: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const NEWER: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
const EXACT: &str = "cccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc";
const UNMANAGED: &str = "dddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddd";
const ATTENTION: &str = "eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee";
const IMAGE: &str = "ffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff";

struct Host(AtomicU32);
impl HostSource for Host {
    fn now(&self) -> String {
        "2026-12-01T00:00:00Z".into()
    }
    fn read(&self, path: &str) -> Option<String> {
        (path == "/proc/meminfo").then(|| {
            format!(
                "MemTotal: 1310720 kB\nMemAvailable: {} kB\n",
                self.0.load(Ordering::Relaxed)
            )
        })
    }
    fn disk(&self, _: &Path) -> Option<DiskUsage> {
        None
    }
}

fn frozen_inventory() -> Value {
    serde_json::from_str(include_str!("../../../../compat/go-inventory.json")).unwrap()
}

fn check_frozen_descriptor(inventory: &Value, name: &str, catalog: &str, raw: &RawValue) {
    let row = inventory["tools"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["name"] == name)
        .unwrap();
    assert_eq!(row["registryDigest"], digest(raw.get().as_bytes()));
    assert_eq!(row["agentDigest"], catalog);
    let mut tool: Value = serde_json::from_str(raw.get()).unwrap();
    tool["catalogDigest"] = json!(catalog);
    tool["source"] = json!("builtin");
    let read_only = tool["metadata"]["readOnly"].as_bool().unwrap();
    tool["readOnly"] = json!(read_only);
    tool["ref"] = json!({"id":""});
    let mut snapshot = json!({"digest":"","environment":{"sessionId":"session"},"tools":[tool]});
    snapshot["digest"] = json!(snapshot_digest(&to_raw_value(&snapshot).unwrap()).unwrap());
    let frozen = frozen_builtin(&to_raw_value(&snapshot).unwrap(), "session", name).unwrap();
    assert_eq!(frozen.direct_read(), read_only);
    assert_eq!(
        frozen.write_decision(),
        (!read_only).then_some("human-approval")
    );
}

#[tokio::test]
async fn retired_database_tools_return_frozen_error_without_engine_access() {
    let authority = Authority::new(|_| Ok(()));
    let catalogs = Catalogs::new(
        Registry::new(authority.clone(), Vec::new()),
        Platform::new(Arc::new(Host(AtomicU32::new(0))), "/tmp".into()),
    );
    let inventory = frozen_inventory();
    let cancel = CancellationToken::new();
    let cases = [
        ("database_list", json!({})),
        ("database_metadata", json!({"id":"fixture"})),
        ("database_metrics", json!({"id":"fixture"})),
        (
            "database_discover",
            json!({"engine":"Redis", "versionTag":"7"}),
        ),
        (
            "database_task_logs",
            json!({"id":"fixture", "taskId":"task", "limit":20}),
        ),
        (
            "database_task_status",
            json!({"id":"fixture", "taskId":"task"}),
        ),
        (
            "database_create",
            json!({"id":"new:db", "engine":"Redis", "versionTag":"7",
            "name":"orders", "expected":"missing", "requestId": OLDER}),
        ),
        (
            "database_reconcile",
            json!({"id":"fixture", "expected":"v1", "requestId": OLDER}),
        ),
        ("database_remove", json!({"id":"fixture", "expected":"v1"})),
        (
            "database_container_remove",
            json!({"id":"fixture", "expected":"v1"}),
        ),
        ("database_start", json!({"id":"fixture", "expected":"v1"})),
        ("database_stop", json!({"id":"fixture", "expected":"v1"})),
        (
            "database_task_cancel",
            json!({"id":"fixture", "taskId":"task"}),
        ),
    ];
    assert_eq!(RETIRED_CATALOG.len(), cases.len() + 2);
    let current =
        current_descriptors().map(|raw| serde_json::from_str::<Value>(raw.get()).unwrap());
    for (name, args) in cases {
        let row = inventory["tools"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["name"] == name)
            .unwrap();
        let id = row["agentDigest"].as_str().unwrap();
        let frozen = retired_for_digest(id).unwrap();
        check_frozen_descriptor(&inventory, name, id, frozen.descriptor);
        assert!(retired_name(name));
        assert!(!current.iter().any(|row| row["name"] == name));
        for (id, _) in RETIRED_CATALOG.iter().filter(|(_, tool)| tool.name == name) {
            let lease = catalogs.acquire(id, cancel.clone()).await.unwrap();
            let handler = lease.lookup(name).unwrap();
            let issue = |args: &Value| {
                authority
                    .issue(Binding {
                        run: "run".into(),
                        operation: "operation".into(),
                        dispatch: "dispatch".into(),
                        tool: name.into(),
                        arguments_digest: crate::tools::arguments_digest(args).unwrap(),
                        snapshot_digest: "snapshot".into(),
                        catalog: id.into(),
                    })
                    .unwrap()
            };
            let invalid = json!({"unexpected":true});
            assert!(
                handler
                    .dispatch(issue(&invalid), invalid, cancel.clone())
                    .await
                    .is_err()
            );
            let report = handler
                .dispatch(issue(&args), args.clone(), cancel.clone())
                .await
                .unwrap();
            assert!(
                matches!(report.outcome, Err(ToolError::Business { code:"database-retired", not_dispatched: true, ref message })
            if message == "数据库独立工具已退役，数据库容器请使用 Docker 工具管理")
            );
            lease.release().await.unwrap();
        }
    }
    assert!(!retired_name("database_instances"));
    assert!(!retired_name("database_provision"));
    catalogs.close().await.unwrap();
}

struct Fixture(PathBuf);
impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[tokio::test]
async fn database_instances_replays_frozen_identity_and_reads_without_credentials() {
    check_frozen_descriptor(
        &frozen_inventory(),
        NAME,
        CATALOG,
        &descriptor(CATALOG).unwrap(),
    );
    assert!(descriptor("different-catalog").is_none());
    let path = std::env::temp_dir().join(format!("d-{}", crate::random_id::uuid_v4().unwrap()));
    fs::DirBuilder::new().mode(0o700).create(&path).unwrap();
    let root = Fixture(path);
    let socket = root.0.join("db.sock");
    let listener = UnixListener::bind(&socket).unwrap();
    let engine = tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            tokio::spawn(async move {
                let service = service_fn(
                    |request: hyper::Request<hyper::body::Incoming>| async move {
                        assert_eq!(request.method(), "GET");
                        let path = request.uri().path().strip_prefix("/v1.41").unwrap();
                        let body = match path {
                            "/version" => json!({"ApiVersion":"1.52"}),
                            "/containers/json" => json!([
                                {"Id": OLDER, "Image":"mysql:8.0.9"},
                                {"Id": NEWER, "Image":"mysql:8.0.36"},
                                {"Id": EXACT, "Image":"mysql:8.0"},
                                {"Id": UNMANAGED, "Image":format!("sha256:{IMAGE}"), "ImageID":format!("sha256:{IMAGE}")},
                                {"Id": ATTENTION, "Image":"mariadb:10.11.6"}
                            ]),
                            "/images/json" => json!([{"Id": format!("sha256:{IMAGE}")}]),
                            path if path.starts_with("/images/") => json!({
                                "Id":format!("sha256:{IMAGE}"), "Size":256,
                                "RepoTags":["redis:7.2", "library/redis:7.10", "docker.io/library/redis:7.2", "redis:latest", "mysql:9.1", "mysql:invalid", "third-party/redis:7.20", "mariadb:11.8"]
                            }),
                            path if path.ends_with("/stats") => {
                                json!({"memory_stats":{"usage":1,"limit":2}})
                            }
                            path => {
                                let id = path
                                    .strip_prefix("/containers/")
                                    .unwrap()
                                    .strip_suffix("/json")
                                    .unwrap();
                                let image = match id {
                                    OLDER => "mysql:8.0.9".into(),
                                    NEWER => "mysql:8.0.36".into(),
                                    EXACT => "mysql:8.0".into(),
                                    UNMANAGED => format!("sha256:{IMAGE}"),
                                    ATTENTION => "mariadb:10.11.6".into(),
                                    other => panic!("unexpected target {other}"),
                                };
                                json!({"Id":id, "Name":format!("/db-{}", &id[..8]), "Image":format!("sha256:{IMAGE}"),
                                    "Created":"2026-12-01T00:00:00Z", "HostConfig":{}, "Mounts":[],
                                    "Config":{"Image":image}, "State":{"Running":true,"Status":"running"},
                                    "NetworkSettings":{"Ports":{"3306/tcp":[{"HostIp":"127.0.0.1", "HostPort":"3307"}]}}})
                            }
                        };
                        Ok::<_, Infallible>(Response::new(Body::from(body.to_string())))
                    },
                );
                let _ = http1::Builder::new()
                    .serve_connection(TokioIo::new(stream), service)
                    .await;
            });
        }
    });
    fs::create_dir(root.0.join("config")).unwrap();
    let registry = root.0.join("config/databases.json");
    let mut rows = Vec::new();
    for (id, engine, version, state, source) in [
        (OLDER, "MySQL", "8.0.9", "active", "managed"),
        (NEWER, "MySQL", "8.0.36", "active", "adopted"),
        (EXACT, "MySQL", "8.0", "active", "managed"),
        (
            ATTENTION,
            "MariaDB",
            "10.11.6",
            "needs-attention",
            "managed",
        ),
    ] {
        rows.push(json!({"id":id,"containerId":id,"source":source,"state":state,"engine":engine,"versionTag":version,
            "admin":{"username":"root","password":"admin-fixture-secret"},"resourceTier":"small",
            "logical":[{"id":"registered","kind":"sql","name":"orders","state":"active","users":[{"username":"orders_user","password":"logical-fixture-secret"}],"createdAt":"2026-12-01T00:00:00Z"}]}));
    }
    fs::write(&registry, json!(rows).to_string()).unwrap();
    fs::set_permissions(&registry, fs::Permissions::from_mode(0o600)).unwrap();

    let docker = crate::startup::discover_docker(
        Mode::Host,
        socket,
        Policy {
            mount_root: "/srv".into(),
            reserved_ports: [22, 48100, 48101],
        },
        &root.0,
    )
    .await;
    let service = Arc::new(Service::new(&root.0, docker.clone(), None).unwrap());
    let host = Arc::new(Host(AtomicU32::new(1_024_000)));
    let capacity = HostCapacity::new(host.clone());
    let authority = Authority::new(|_| Ok(()));
    let catalogs = Catalogs::new_with_host_services(
        Registry::new(authority.clone(), Vec::new()),
        Platform::new(host.clone(), root.0.clone()),
        None,
        ReadTools::new(docker),
        None,
        Some(DatabaseTools::new(service, capacity)),
        crate::tools::ContentTools::default(),
    );
    let cancel = CancellationToken::new();
    let lease = catalogs.acquire(CATALOG, cancel.clone()).await.unwrap();
    let handler = lease.lookup(NAME).unwrap();
    let issue = |arguments: &Value| {
        authority
            .issue(Binding {
                run: "run".into(),
                operation: "operation".into(),
                dispatch: "dispatch".into(),
                tool: NAME.into(),
                arguments_digest: crate::tools::arguments_digest(arguments).unwrap(),
                snapshot_digest: "snapshot".into(),
                catalog: CATALOG.into(),
            })
            .unwrap()
    };
    for (arguments, action, selected) in [
        (json!({}), None, None),
        (
            json!({"engine":"MySQL","version":"8.0"}),
            Some("reuse"),
            Some(EXACT),
        ),
        (
            json!({"engine":"MySQL","version":"8"}),
            Some("reuse"),
            Some(NEWER),
        ),
        (
            json!({"engine":"Redis","version":"7.2"}),
            Some("adopt-first"),
            Some(UNMANAGED),
        ),
        (
            json!({"engine":"MariaDB","version":"10.11"}),
            Some("instance-stopped"),
            Some(ATTENTION),
        ),
        (
            json!({"engine":"Redis","version":"7.3"}),
            Some("pull-image-first"),
            None,
        ),
        (json!({"engine":"Redis"}), Some("choose-version"), None),
        (
            json!({"engine":"Redis","version":"7.10"}),
            Some("create"),
            None,
        ),
    ] {
        let value = handler
            .execute(issue(&arguments), arguments.clone(), cancel.clone())
            .await
            .unwrap();
        let instances = value["instances"].as_array().unwrap();
        assert_eq!(value["plan"]["action"].as_str(), action);
        assert_eq!(value["plan"]["instance"]["id"].as_str(), selected);
        if action.is_none() {
            assert_eq!(instances.len(), 5);
            let exact = instances.iter().find(|row| row["id"] == EXACT).unwrap();
            assert_eq!(exact["databases"][0]["users"], json!(["orders_user"]));
            assert_eq!(exact["address"], json!({"host":"127.0.0.1", "port":3307}));
            let unmanaged = instances.iter().find(|row| row["id"] == UNMANAGED).unwrap();
            assert_eq!(unmanaged["databases"], json!([]));
            assert_eq!(unmanaged["official"], true);
        }
        if matches!(
            action,
            Some("choose-version" | "create" | "pull-image-first")
        ) {
            assert_eq!(value["plan"]["localImageTags"], json!(["7.10", "7.2"]));
        }
        if action == Some("create") {
            let capacity = &value["plan"]["capacity"];
            assert_eq!(capacity["usableMiB"], 744);
            assert_eq!(capacity["memoryTotalMiB"], 1280);
            assert_eq!(capacity["memoryAvailableMiB"], 1000);
            assert_eq!(capacity["reserveMiB"], 256);
            assert_eq!(
                capacity["tiers"][0],
                json!({"tier":"small","memoryMiB":512,"cpuMillis":500,"fits":true})
            );
        }
        let receipt = value.to_string();
        assert!(!receipt.contains("fixture-secret"));
        assert!(!receipt.contains("credentialUsername"));
    }
    host.0.store(300_000, Ordering::Relaxed);
    let small_host = json!({"engine":"Redis","version":"7.10"});
    let decision = handler
        .execute(issue(&small_host), small_host, cancel.clone())
        .await
        .unwrap();
    assert_eq!(decision["plan"]["action"], "insufficient");
    assert_eq!(decision["plan"]["capacity"]["tiers"][0]["fits"], false);
    let bad_version = json!({"engine":"Redis","version":"latest"});
    let report = handler
        .dispatch(issue(&bad_version), bad_version, cancel.clone())
        .await
        .unwrap();
    assert!(matches!(
        report.outcome,
        Err(ToolError::Business {
            code: "database-request-rejected",
            ..
        })
    ));
    let wrong_arguments = json!({"engine":"Redis"});
    assert!(
        handler
            .execute(issue(&json!({})), wrong_arguments, cancel.clone())
            .await
            .is_err()
    );
    lease.release().await.unwrap();
    assert!(
        handler
            .execute(issue(&json!({})), json!({}), cancel)
            .await
            .is_err()
    );
    catalogs.close().await.unwrap();
    engine.abort();
}
