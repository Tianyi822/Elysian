use super::*;
use crate::{
    docker::container_operations::{OperationKind, bind_task as bind_operation},
    platform::{DiskUsage, HostSource, Platform, capacity::HostCapacity},
    tools::{
        Authority, Binding, Catalogs, ContentTools, Registry, arguments_digest,
        docker::{
            ReadTools,
            lifecycle::{self, CREATE_SERVICE, Lifecycle},
        },
        events::ToolError,
    },
};
use axum::{Router, body::Body, extract::Request, response::Response};
use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};

const V1: &str = "e167fb4c84d978e8cd94f04309abd46a4c113313df2f44c25bd2b7fa2cddd49c";
const V2: &str = "30f09024e4f2d78ddaf5cf7299c374729a9485d6d83b02c075a9b7e714999788";
const V3: &str = "6aa66c573413ce94d4864fc1f12114b2f1c037997d119d2c4458beea3c011cc0";
const V4: &str = "f4f024ebe7c5beec4fae8bf0d9a28e32a599d1ed3d3584e360b825715dbdc7d2";
const LABEL: &str = "elysian.agent.create-digest";

struct Capacity(AtomicUsize);

impl HostSource for Capacity {
    fn now(&self) -> String {
        "2026-12-03T00:00:00Z".into()
    }
    fn read(&self, path: &str) -> Option<String> {
        (path == "/proc/meminfo").then(|| {
            let remaining = self.0.try_update(SeqCst, SeqCst, |n| n.checked_sub(1));
            let available = if remaining.is_ok() {
                1_000_000
            } else {
                256_000
            };
            format!("MemTotal: 1310720 kB\nMemAvailable: {available} kB\n")
        })
    }
    fn disk(&self, _: &Path) -> Option<DiskUsage> {
        None
    }
}

#[derive(Clone, Copy, Default, PartialEq)]
enum Scenario {
    #[default]
    Success,
    OccupiedPort,
    OfficialImage,
    StartFails,
    CreateResponseLost,
    ForeignVolume,
}

#[derive(Default)]
struct Engine {
    scenario: Scenario,
    container: Value,
    volume: Value,
    writes: Vec<&'static str>,
}

impl Engine {
    fn call(&mut self, method: &str, path: &str, query: &str, body: Value) -> (u16, Value) {
        let not_found = || (404, json!({}));
        let present = |value: &Value| {
            if value.is_null() {
                not_found()
            } else {
                (200, value.clone())
            }
        };
        match (method, path) {
            ("GET", "/version") => (200, json!({"ApiVersion":"1.52"})),
            ("GET", "/containers/json") => {
                let bindings = json!([{"Id":ID,"Names":["/occupied"],
                    "Ports":[{"IP":"0.0.0.0","PrivatePort":80,"PublicPort":18080,"Type":"tcp"}]}]);
                (
                    200,
                    if self.scenario == Scenario::OccupiedPort {
                        bindings
                    } else {
                        json!([])
                    },
                )
            }
            ("GET", "/images/json") => (200, json!([{"Id":format!("sha256:{OTHER}")}])),
            ("GET", path) if path == format!("/images/sha256%3A{OTHER}/json") => {
                let mut tags = vec!["local/service:1"];
                if self.scenario == Scenario::OfficialImage {
                    tags.push("docker.io/library/mysql:8.4");
                }
                (
                    200,
                    json!({"Id":format!("sha256:{OTHER}"),"Size":12,"RepoTags":tags,
                    "RepoDigests":[format!("mirror.invalid/service@sha256:{ID}")]}),
                )
            }
            ("GET", path) if path.starts_with("/containers/") && path.ends_with("/json") => {
                let name = path
                    .trim_start_matches("/containers/")
                    .trim_end_matches("/json");
                if self.container["Name"]
                    .as_str()
                    .is_some_and(|found| found.trim_start_matches('/') == name)
                    || name == ID
                {
                    present(&self.container)
                } else {
                    not_found()
                }
            }
            ("GET", path) if path.starts_with("/volumes/") => {
                if self.volume["Name"].as_str() == Some(path.trim_start_matches("/volumes/")) {
                    present(&self.volume)
                } else {
                    not_found()
                }
            }
            ("POST", "/volumes/create") => {
                self.writes.push("volume-create");
                self.volume = body;
                if self.scenario == Scenario::ForeignVolume {
                    self.volume["Labels"][LABEL] = json!("another-owner");
                }
                (201, self.volume.clone())
            }
            ("POST", "/containers/create") => {
                self.writes.push("container-create");
                assert_eq!(body["Image"], format!("sha256:{OTHER}"));
                assert_eq!(body["HostConfig"]["Memory"], 512 << 20);
                assert_eq!(body["HostConfig"]["PidsLimit"], 256);
                assert_eq!(
                    body["HostConfig"]["PortBindings"]["80/tcp"][0]["HostIp"],
                    "0.0.0.0"
                );
                assert_eq!(
                    body["HostConfig"]["Mounts"][0]["Source"],
                    self.volume["Name"]
                );
                assert!(
                    body["Env"]
                        .as_array()
                        .is_some_and(|env| env.iter().any(|entry| {
                            entry.as_str().is_some_and(|value| {
                                value.starts_with("TOKEN=") && value.len() == 54
                            })
                        }))
                );
                if self.scenario == Scenario::CreateResponseLost {
                    return (201, Value::Null);
                }
                let mut container = inspect();
                container["Name"] = json!(format!("/{}", query.strip_prefix("name=").unwrap()));
                container["State"] = json!({"Status":"created"});
                container["Config"] =
                    json!({"Image":body["Image"],"Labels":body["Labels"],"Env":body["Env"]});
                container["HostConfig"] = body["HostConfig"].clone();
                container["Mounts"] =
                    json!([{"Name":self.volume["Name"],"Type":"volume","Destination":"/data"}]);
                self.container = container;
                (201, json!({"Id":ID}))
            }
            ("POST", path) if path == format!("/containers/{ID}/start") => {
                self.writes.push("container-start");
                if self.scenario == Scenario::StartFails {
                    (500, json!({}))
                } else {
                    self.container["State"] =
                        json!({"Status":"running","StartedAt":"2026-12-03T01:00:00Z"});
                    (200, json!({}))
                }
            }
            ("DELETE", path) if path == format!("/containers/{ID}") => {
                assert_eq!(query, "force=1&v=1");
                self.writes.push("container-delete");
                self.container = Value::Null;
                (204, Value::Null)
            }
            ("DELETE", path) if path.starts_with("/volumes/") => {
                assert_eq!(self.volume["Name"], path.trim_start_matches("/volumes/"));
                self.writes.push("volume-delete");
                self.volume = Value::Null;
                (204, Value::Null)
            }
            _ => not_found(),
        }
    }
}

fn args(name: &str, digit: &str) -> Value {
    json!({"name":name, "image":format!("local/service:1@sha256:{ID}"), "requestId":digit.repeat(64),
        "resourceTier":"small", "networkScope":"any-host", "port":80, "hostPort":18080,
        "credentials":["TOKEN"], "volumes":["/data"], "env":["NOTE=<测试>&"]})
}

#[tokio::test]
async fn frozen_agent_service_create_preserves_receipts_preflight_and_unknown_barriers() {
    let fixture = Fixture::new();
    let go_records = std::env::var_os("ELYSIAN_GO_SERVICE_RECORDS").map(PathBuf::from);
    let socket = fixture.0.join("engine.sock");
    let listener = UnixListener::bind(&socket).unwrap();
    let state = Arc::new(Mutex::new(Engine::default()));
    let router = Router::new().fallback({
        let state = state.clone();
        move |request: Request| {
            let state = state.clone();
            async move {
                let (parts, body) = request.into_parts();
                let bytes = axum::body::to_bytes(body, 64 << 10).await.unwrap();
                let value = if bytes.is_empty() {
                    Value::Null
                } else {
                    serde_json::from_slice(&bytes).unwrap()
                };
                let (status, value) = state.lock().unwrap().call(
                    parts.method.as_str(),
                    parts.uri.path().trim_start_matches("/v1.41"),
                    parts.uri.query().unwrap_or_default(),
                    value,
                );
                let body = if value.is_null() && status == 201 {
                    Body::from("{")
                } else if status == 204 {
                    Body::empty()
                } else {
                    Body::from(value.to_string())
                };
                Response::builder().status(status).body(body).unwrap()
            }
        }
    });
    let engine = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    let mut docker = discover_docker(
        Mode::Host,
        socket,
        Policy {
            mount_root: "/srv".into(),
            reserved_ports: [22, 48100, 48101],
        },
        &fixture.0,
    )
    .await;
    let super::super::super::State::Ready(service) = Arc::get_mut(&mut docker.0).unwrap() else {
        panic!("expected fixture Docker Engine");
    };
    service.runtime = "host";
    if let Some(root) = &go_records {
        let bytes = fs::read(root.join("go-task.json")).unwrap();
        let task: crate::docker::container_operations::Task =
            serde_json::from_slice(&bytes).unwrap();
        let reference = task.reference();
        let raw = fs::read_to_string(root.join("go-input.json")).unwrap();
        let expected = lifecycle::operation_reference(CREATE_SERVICE, "3", &raw).unwrap();
        assert!(bind_operation(expected, &reference).as_ref() == Some(&reference));
        crate::atomic_file::atomic_write(
            &fixture
                .ledger(OPERATION)
                .join(format!("{}.json", reference.id)),
            &bytes,
        )
        .unwrap();
        let interrupted = await_update(&docker, &reference).await;
        assert_eq!(interrupted["state"], "unknown");
        assert_eq!(interrupted["result"], json!({"persisted":"Go"}));
        assert_eq!(interrupted["attemptedVolumes"].as_array().unwrap().len(), 1);
    }
    assert!(!lifecycle::frozen_async(CREATE_SERVICE, "1", V1));
    assert!(lifecycle::frozen_async(CREATE_SERVICE, "2", V2));
    assert!(lifecycle::frozen_async(CREATE_SERVICE, "3", V3));
    assert!(lifecycle::frozen_async(CREATE_SERVICE, "4", V4));

    let source = Arc::new(Capacity(AtomicUsize::new(usize::MAX)));
    let authority = Authority::new(|_| Ok(()));
    let catalogs = Catalogs::new_with_host_services(
        Registry::new(authority.clone(), vec![]),
        Platform::new(source.clone(), fixture.0.clone()),
        None,
        ReadTools::new(docker.clone()),
        None,
        None,
        ContentTools {
            docker_lifecycle: Some(Lifecycle {
                docker: docker.clone(),
                databases: None,
                websites: None,
                maintenance: None,
                capacity: HostCapacity::new(source.clone()),
                firewall: None,
            }),
            ..Default::default()
        },
    );
    let call = async |catalog: &str, arguments: Value| {
        let cancel = CancellationToken::new();
        let lease = catalogs.acquire(catalog, cancel.clone()).await.unwrap();
        let ticket = authority
            .issue(Binding {
                run: "run".into(),
                operation: "operation".into(),
                dispatch: "dispatch".into(),
                tool: CREATE_SERVICE.into(),
                arguments_digest: arguments_digest(&arguments).unwrap(),
                snapshot_digest: "snapshot".into(),
                catalog: catalog.into(),
            })
            .unwrap();
        let result = lease
            .lookup(CREATE_SERVICE)
            .unwrap()
            .dispatch(ticket, arguments, cancel)
            .await
            .unwrap()
            .outcome;
        lease.release().await.unwrap();
        result
    };
    let await_task = async |accepted: Value| {
        let reference: task_records::Reference =
            serde_json::from_value(accepted["task"].clone()).unwrap();
        (await_update(&docker, &reference).await, reference)
    };

    source.0.store(0, SeqCst);
    let rejected = call(V4, args("capacity", "8")).await.unwrap_err();
    assert!(matches!(
        rejected,
        ToolError::Business {
            not_dispatched: true,
            ..
        }
    ));
    assert!(rejected.to_string().contains("当前可容纳的档位：无"));
    source.0.store(usize::MAX, SeqCst);
    state.lock().unwrap().scenario = Scenario::OccupiedPort;
    let rejected = call(V4, args("occupied", "9")).await.unwrap_err();
    assert!(rejected.to_string().contains("18080/tcp"));
    state.lock().unwrap().scenario = Scenario::OfficialImage;
    let rejected = call(V4, args("database", "9")).await.unwrap_err();
    assert!(rejected.to_string().contains("database_provision"));
    state.lock().unwrap().scenario = Scenario::Success;

    source.0.store(1, SeqCst);
    let (no_capacity, _) = await_task(call(V3, args("capacity", "8")).await.unwrap()).await;
    assert_eq!(no_capacity["state"], "failed");
    assert_eq!(no_capacity["stage"], "preflight-rejected");
    assert_eq!(no_capacity["errorCode"], "docker-resource-insufficient");
    assert!(state.lock().unwrap().writes.is_empty());
    source.0.store(usize::MAX, SeqCst);

    let good = args("service", "1");
    let mut exponent = good.clone();
    exponent["port"] = serde_json::from_str("8e1").unwrap();
    exponent["hostPort"] = serde_json::from_str("18080.0").unwrap();
    let (first, reference) = await_task(call(V4, exponent).await.unwrap()).await;
    assert_eq!(first["state"], "succeeded");
    assert_eq!(first["result"]["container"]["id"], ID);
    assert_eq!(first["result"]["credentials"], json!(["TOKEN"]));
    assert_eq!(first["result"]["firewallPort"]["state"], "skipped");
    let secrets = crate::docker::agent_service::read_credentials(
        &fixture.0.join("config/agent-service-containers.json"),
        ID,
    )
    .unwrap();
    assert!(secrets.len() == 1 && !first.to_string().contains(&secrets[0]));
    let repeated = call(V2, good.clone()).await.unwrap();
    assert_eq!(repeated["value"]["result"], first["result"]);
    assert!(repeated["value"].get("attemptedVolumes").is_none());
    let sync = call(V1, good.clone()).await.unwrap();
    assert_eq!(sync, first["result"]);
    let mut changed = good;
    changed["env"] = json!([]);
    assert!(call(V4, changed).await.is_err());
    assert_eq!(
        state.lock().unwrap().writes,
        ["volume-create", "container-create", "container-start"]
    );

    {
        let mut engine = state.lock().unwrap();
        *engine = Engine {
            scenario: Scenario::StartFails,
            ..Engine::default()
        };
    }
    let (rolled, _) = await_task(call(V4, args("broken", "2")).await.unwrap()).await;
    assert_eq!(rolled["state"], "failed");
    assert_eq!(rolled["errorCode"], "docker-container-create-rolled-back");
    assert_eq!(rolled["stage"], "dispatched");
    assert_eq!(
        state.lock().unwrap().writes,
        [
            "volume-create",
            "container-create",
            "container-start",
            "container-delete",
            "volume-delete"
        ]
    );

    {
        let mut engine = state.lock().unwrap();
        *engine = Engine {
            scenario: Scenario::ForeignVolume,
            ..Engine::default()
        };
    }
    let (foreign, _) = await_task(call(V4, args("foreign", "3")).await.unwrap()).await;
    assert_eq!(foreign["state"], "unknown");
    assert_eq!(state.lock().unwrap().writes, ["volume-create"]);
    assert!(!state.lock().unwrap().volume.is_null());

    {
        let mut engine = state.lock().unwrap();
        *engine = Engine {
            scenario: Scenario::CreateResponseLost,
            ..Engine::default()
        };
    }
    let (unknown, unknown_ref) = await_task(call(V4, args("ambiguous", "4")).await.unwrap()).await;
    assert_eq!(unknown["state"], "unknown");
    assert_eq!(
        state.lock().unwrap().writes,
        ["volume-create", "container-create", "volume-delete"]
    );
    assert!(call(V4, args("ambiguous", "5")).await.is_err());
    let missing =
        lifecycle::operation_reference(CREATE_SERVICE, "4", &args("ambiguous", "5").to_string())
            .unwrap();
    assert!(
        docker
            .seal_container_operation(&missing, &CancellationToken::new())
            .is_err()
    );
    docker
        .resolve_container_operation(
            task_records::Resolution {
                id: "review".into(),
                task_id: unknown_ref.id,
                request_id: unknown_ref.request_id,
                target: unknown_ref.target,
                digest: unknown_ref.digest,
                decision: "confirmed-stopped".into(),
                evidence: "Docker fixture verified the target and volume are absent".into(),
                effect: String::new(),
            },
            OperationKind::CreateService,
        )
        .unwrap();
    let sealed = docker
        .seal_container_operation(&missing, &CancellationToken::new())
        .unwrap();
    assert_eq!(
        await_update(&docker, &sealed).await["stage"],
        "not-accepted"
    );
    assert_eq!(await_update(&docker, &reference).await, first);

    if let Some(root) = go_records {
        let output = root.join("rust");
        fs::DirBuilder::new().mode(0o700).create(&output).unwrap();
        fs::copy(
            fixture.0.join("config/agent-service-containers.json"),
            root.join("rust-credentials.json"),
        )
        .unwrap();
        for entry in fs::read_dir(fixture.ledger(OPERATION)).unwrap() {
            let entry = entry.unwrap();
            fs::copy(entry.path(), output.join(entry.file_name())).unwrap();
        }
    }
    catalogs.close().await.unwrap();
    docker.close().await;
    engine.abort();
}
