use super::*;
use crate::{
    database::ProvisionBarrier,
    harness::reconciliation::{DomainTasks, TaskOutcome},
    task_records::{ContainerProvisionGuard, id_for_request},
};
use axum::http::StatusCode;
use http_body_util::BodyExt;
use sha2::{Digest, Sha256};
use std::{
    collections::HashMap,
    sync::{Mutex, atomic::AtomicBool},
    time::Duration,
};
use tokio::sync::Notify;

const PROVISION_CATALOG: &str = "f42f36fde5198a06f50b12216e339eb3b7c411bfd61c4518d5d52006c018d91a";
const REQUEST: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

mod live;

#[derive(Clone, Deserialize)]
struct RecordedExec {
    #[serde(rename = "Cmd")]
    command: Vec<String>,
    #[serde(rename = "Env")]
    env: Vec<String>,
}

struct Engine {
    task_path: PathBuf,
    execs: Mutex<HashMap<String, RecordedExec>>,
    entered: Notify,
    release: Notify,
    commands: Mutex<String>,
    password_hash: Mutex<String>,
    saved: AtomicU32,
    inspected_exec_running: AtomicBool,
}

impl Engine {
    fn reply(status: StatusCode, body: Value) -> Response<Body> {
        Response::builder()
            .status(status)
            .body(Body::from(body.to_string()))
            .unwrap()
    }

    async fn request(&self, request: hyper::Request<hyper::body::Incoming>) -> Response<Body> {
        let path = request.uri().path().strip_prefix("/v1.41").unwrap();
        let ok = |body| Self::reply(StatusCode::OK, body);
        let value = match path {
            "/version" => json!({"ApiVersion":"1.52"}),
            "/containers/json" => {
                json!([{"Id":EXACT,"Image":"redis:7","ImageID":format!("sha256:{IMAGE}")}])
            }
            path if path == format!("/containers/{EXACT}/json") => {
                json!({"Id":EXACT,"Name":"/db-fixture","Image":format!("sha256:{IMAGE}"),"Created":"2026-12-01T00:00:00Z",
                    "Config":{"Image":"redis:7"},"State":{"Status":"running","Running":true},"HostConfig":{},"Mounts":[],"NetworkSettings":{"Ports":{}}})
            }
            path if path == format!("/containers/{EXACT}/stats") => {
                json!({"memory_stats":{"usage":1,"limit":2}})
            }
            path if path == format!("/containers/{EXACT}/exec") => {
                assert_eq!(request.method(), "POST");
                let body: Value = serde_json::from_slice(
                    &request.into_body().collect().await.unwrap().to_bytes(),
                )
                .unwrap();
                assert_eq!(body["AttachStdin"], false);
                assert_eq!(body["Tty"], false);
                let mut execs = self.execs.lock().unwrap();
                let id = format!("{:064x}", execs.len() + 1);
                execs.insert(id.clone(), serde_json::from_value(body).unwrap());
                return Self::reply(StatusCode::CREATED, json!({"Id":id}));
            }
            path if path.starts_with("/exec/") && path.ends_with("/json") => json!({
                "ContainerID":EXACT, "ExitCode":0,
                "Running":self.inspected_exec_running.load(Ordering::SeqCst)
            }),
            path if path.starts_with("/exec/") && path.ends_with("/start") => {
                let id = path.split('/').nth(2).unwrap();
                let RecordedExec { command: cmd, env } = self.execs.lock().unwrap()[id].clone();
                assert!(
                    env.iter()
                        .any(|field| field == "REDISCLI_AUTH=fixture-admin-secret")
                );
                assert!(cmd.iter().all(|arg| !arg.contains("fixture-admin-secret")));
                let command: Vec<_> = cmd.iter().map(String::as_str).collect();
                let output = if command.contains(&"SETUSER") {
                    self.check_start(id, "redis-acl-rules");
                    assert!(command.contains(&"~tenant:*"));
                    assert!(command.contains(&"&tenant:*"));
                    let start = command.iter().position(|value| *value == "-@all").unwrap();
                    *self.commands.lock().unwrap() = command[start..].join(" ");
                    self.entered.notify_one();
                    self.release.notified().await;
                    "OK\n".into()
                } else if command.first() == Some(&"sh") {
                    self.check_start(id, "redis-acl-password");
                    let password = env
                        .iter()
                        .find_map(|value| value.strip_prefix("ACL_PASSWORD="))
                        .unwrap();
                    assert!(command.iter().all(|arg| !arg.contains(password)));
                    assert!(command[2].contains("| redis-cli"));
                    *self.password_hash.lock().unwrap() =
                        format!("{:x}", Sha256::digest(password.as_bytes()));
                    "OK\n".into()
                } else if command.contains(&"SAVE") {
                    self.check_start(id, "redis-acl-save");
                    self.saved.store(1, Ordering::SeqCst);
                    "OK\n".into()
                } else if command.contains(&"GETUSER") {
                    if self.saved.load(Ordering::SeqCst) == 0 {
                        "null\n".into()
                    } else {
                        json!({"flags":["on"],"passwords":[self.password_hash.lock().unwrap().clone()],
                            "commands":self.commands.lock().unwrap().clone(),"keys":"~tenant:*",
                            "channels":"&tenant:*","selectors":[]}).to_string()
                    }
                } else if command.contains(&"CONFIG") {
                    "aclfile\n/data/users.acl\n".into()
                } else {
                    assert_eq!(command.last(), Some(&"PING"));
                    "PONG\n".into()
                };
                let mut bytes = vec![1, 0, 0, 0];
                bytes.extend_from_slice(&(output.len() as u32).to_be_bytes());
                bytes.extend_from_slice(output.as_bytes());
                return Response::new(Body::from(bytes));
            }
            other => {
                return Self::reply(
                    StatusCode::NOT_FOUND,
                    json!({"message":format!("unexpected {other}")}),
                );
            }
        };
        ok(value)
    }

    fn check_start(&self, id: &str, stage: &str) {
        let row = self.task();
        assert_eq!(row["state"], "running");
        let write = row["writes"].as_array().unwrap().last().unwrap();
        assert_eq!(write["instanceId"], EXACT);
        assert_eq!(write["stage"], stage);
        assert_eq!(write["execId"], id);
        assert_eq!(write["finished"], Value::Null);
    }

    fn task(&self) -> Value {
        serde_json::from_slice(&fs::read(&self.task_path).unwrap()).unwrap()
    }
}

#[tokio::test]
async fn provision_kardia_persists_before_mutating_and_retry_returns_original_task() {
    let manifest = provision_descriptor(PROVISION_CATALOG).unwrap();
    let inventory = frozen_inventory();
    let frozen = inventory["tools"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["name"] == PROVISION)
        .unwrap();
    assert_eq!(frozen["agentDigest"], digest(manifest.get().as_bytes()));
    let metadata: Value = serde_json::from_str(manifest.get()).unwrap();
    assert_eq!(metadata["metadata"]["effect"], "write");
    assert_eq!(metadata["metadata"]["async"], true);

    let path = std::env::temp_dir().join(format!("p-{}", crate::random_id::uuid_v4().unwrap()));
    fs::DirBuilder::new().mode(0o700).create(&path).unwrap();
    let root = Fixture(path);
    let socket = root.0.join("db.sock");
    let listener = UnixListener::bind(&socket).unwrap();
    let ledger = root.0.join("state/agent-database-provisions");
    let barrier = Arc::new(ProvisionBarrier::new(ledger.clone()));
    let engine = Arc::new(Engine {
        task_path: ledger.join(format!(
            "{}.json",
            id_for_request("database-provision", REQUEST)
        )),
        execs: Mutex::default(),
        entered: Notify::new(),
        release: Notify::new(),
        commands: Mutex::default(),
        password_hash: Mutex::default(),
        saved: AtomicU32::new(0),
        inspected_exec_running: AtomicBool::new(false),
    });
    let serve = tokio::spawn({
        let engine = engine.clone();
        async move {
            while let Ok((stream, _)) = listener.accept().await {
                let engine = engine.clone();
                tokio::spawn(async move {
                    let service = service_fn(|request| async {
                        Ok::<_, Infallible>(engine.request(request).await)
                    });
                    let _ = http1::Builder::new()
                        .serve_connection(TokioIo::new(stream), service)
                        .await;
                });
            }
        }
    });
    let registry = root.0.join("config/databases.json");
    crate::atomic_file::atomic_write(&registry, json!([{"id":"redis","containerId":EXACT,
        "containerName":"db-fixture","source":"managed","state":"active","engine":"Redis","versionTag":"7",
        "admin":{"username":"default","password":"fixture-admin-secret"}}
    ]).to_string().as_bytes()).unwrap();
    let docker = crate::docker::Docker::discover_with_state(
        Mode::Container,
        socket,
        Policy {
            mount_root: "/srv".into(),
            reserved_ports: [22, 48100, 48101],
        },
        &root.0,
        barrier.clone(),
    )
    .await;
    let service = Arc::new(
        Service::new(&root.0, docker.clone(), None)
            .unwrap()
            .with_provision(barrier.clone()),
    );
    let host = Arc::new(Host(AtomicU32::new(1_024_000)));
    let authority = Authority::new(|_| Ok(()));
    let catalogs = Catalogs::new_with_host_services(
        Registry::new(authority.clone(), Vec::new()),
        Platform::new(host.clone(), root.0.clone()),
        None,
        ReadTools::new(docker.clone()),
        None,
        Some(DatabaseTools::new(service.clone(), HostCapacity::new(host))),
        crate::tools::ContentTools::default(),
    );
    let cancel = CancellationToken::new();
    let lease = catalogs
        .acquire(PROVISION_CATALOG, cancel.clone())
        .await
        .unwrap();
    let handler = lease.lookup(PROVISION).unwrap();
    let issue = |arguments: &Value| {
        authority
            .issue(Binding {
                run: "run".into(),
                operation: "operation".into(),
                dispatch: "dispatch".into(),
                tool: PROVISION.into(),
                arguments_digest: crate::tools::arguments_digest(arguments).unwrap(),
                snapshot_digest: "snapshot".into(),
                catalog: PROVISION_CATALOG.into(),
            })
            .unwrap()
    };
    let args = json!({"engine":"Redis","version":"7","database":"tenant","requestId":REQUEST});
    let receipt = handler
        .execute(issue(&args), args.clone(), cancel.clone())
        .await
        .unwrap();
    let identity = serde_json::from_value(receipt["task"].clone()).unwrap();
    assert_eq!(receipt["value"]["state"], "running");
    assert_eq!(receipt["task"]["target"], "Redis/7/tenant");
    assert_eq!(
        receipt["task"]["digest"],
        "779d35a94c2a271ca5c6af08dd9b686b72cb8b07e1a83d6c93d27afd757228a7"
    );
    tokio::time::timeout(Duration::from_secs(5), engine.entered.notified())
        .await
        .unwrap_or_else(|_| panic!("write did not start: {}", engine.task()));
    assert!(barrier.blocks(EXACT, "db-fixture").unwrap());
    let observed = service.inspect(&identity).unwrap().unwrap();
    assert!(matches!(observed.outcome, TaskOutcome::Running));
    assert!(observed.receipt.is_none());
    assert_eq!(observed.progress.unwrap().message, "正在部署数据库");
    let stored = serde_json::from_slice::<Value>(&fs::read(&registry).unwrap()).unwrap();
    assert_eq!(stored[0]["logical"][0]["state"], "pending");
    let retry = handler
        .execute(issue(&args), args.clone(), cancel.clone())
        .await
        .unwrap();
    assert_eq!(retry["task"], receipt["task"]);
    assert_eq!(retry["value"]["state"], "running");
    assert_eq!(retry["value"]["writes"], Value::Null);
    let changed =
        json!({"engine":"Redis","version":"7","database":"different","requestId":REQUEST});
    let conflict = handler
        .dispatch(issue(&changed), changed, cancel.clone())
        .await
        .unwrap()
        .outcome
        .unwrap_err();
    assert!(matches!(
        conflict,
        ToolError::Business {
            code: "database-provision-conflict",
            not_dispatched: true,
            ..
        }
    ));
    engine.release.notify_one();

    let done = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let value = engine.task();
            if value["state"] != "running" {
                break value;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(done["state"], "succeeded", "{done}");
    assert_eq!(done["writes"].as_array().unwrap().len(), 4);
    assert!(
        done["writes"]
            .as_array()
            .unwrap()
            .iter()
            .all(|entry| entry["finished"] == true)
    );
    assert_eq!(done["result"]["database"]["name"], "tenant");
    assert_eq!(done["result"]["action"], "reuse");
    assert!(!barrier.blocks(EXACT, "db-fixture").unwrap());
    let credentials = service
        .reveal(EXACT, "tenant", "tenant_user")
        .await
        .ok()
        .unwrap();
    let stored = serde_json::to_value(credentials).unwrap();
    let password = stored["password"].as_str().unwrap();
    assert_eq!(password.len(), 48);
    assert!(!done.to_string().contains(password));
    assert!(!done.to_string().contains("fixture-admin-secret"));
    let observed = service.inspect(&identity).unwrap().unwrap();
    assert!(matches!(observed.outcome, TaskOutcome::Succeeded));
    let raw = observed.receipt.unwrap();
    let projected: Value = serde_json::from_str(raw.get()).unwrap();
    assert_eq!(projected["result"], done["result"]);
    assert!(projected.get("writes").is_none());
    assert!(!raw.get().contains(password));
    let repeated = handler
        .execute(issue(&args), args.clone(), cancel)
        .await
        .unwrap();
    assert_eq!(repeated["value"]["result"], done["result"]);
    assert_eq!(engine.saved.load(Ordering::SeqCst), 1);
    drop(lease);
    catalogs.close().await.unwrap();

    let mut interrupted = done.clone();
    interrupted["state"] = json!("unknown");
    let writes = interrupted["writes"].as_array_mut().unwrap();
    let persisted = writes.pop().unwrap();
    assert_eq!(persisted["stage"], "redis-acl-persisted");
    writes.last_mut().unwrap()["finished"] = json!(false);
    let save_interruption = |evidence: &Value| {
        crate::task_records::write(&engine.task_path, evidence.to_string().as_bytes()).unwrap();
    };
    let raw_interruption = interrupted.to_string().replacen(
        r#""action":"reuse""#,
        r#""action":"reuse","decimal":1e-1"#,
        1,
    );
    crate::task_records::write(&engine.task_path, raw_interruption.as_bytes()).unwrap();
    let observed = service.inspect(&identity).unwrap().unwrap();
    assert!(matches!(observed.outcome, TaskOutcome::Unknown(_)));
    assert!(
        observed
            .receipt
            .unwrap()
            .get()
            .contains(r#""decimal":1e-1"#)
    );
    save_interruption(&interrupted);
    let mut pending: Value = serde_json::from_slice(&fs::read(&registry).unwrap()).unwrap();
    pending[0]["logical"][0]["state"] = json!("pending");
    crate::task_records::write(&registry, pending.to_string().as_bytes()).unwrap();
    let arguments = serde_json::value::to_raw_value(&args).unwrap();
    let confirm = |evidence: &str| {
        service.reconcile_provision(
            "admin-review".into(),
            &identity,
            &arguments,
            "confirmed-completed".into(),
            evidence.into(),
        )
    };
    let evidence = "确认对应 Redis 用户及 ACL 文件";
    engine.inspected_exec_running.store(true, Ordering::SeqCst);
    assert!(
        matches!(confirm(evidence).await, Err(error) if error.0 == 409 && error.1.contains("运行状态"))
    );
    assert!(barrier.blocks(EXACT, "db-fixture").unwrap());
    engine.inspected_exec_running.store(false, Ordering::SeqCst);
    assert!(
        matches!(confirm(evidence).await, Err(error) if error.0 == 409 && error.1.contains("决定不一致"))
    );
    assert!(barrier.blocks(EXACT, "db-fixture").unwrap());

    interrupted["writes"]
        .as_array_mut()
        .unwrap()
        .push(persisted);
    save_interruption(&interrupted);
    confirm(evidence).await.ok().unwrap();
    assert!(!barrier.blocks(EXACT, "db-fixture").unwrap());
    assert!(service.reveal(EXACT, "tenant", "tenant_user").await.is_ok());
    let mut reviewed = engine.task();
    let resolution = reviewed
        .as_object_mut()
        .unwrap()
        .remove("resolution")
        .unwrap();
    assert_eq!(resolution["evidence"], evidence);
    assert_eq!(reviewed, interrupted);
    confirm(evidence).await.ok().unwrap();
    assert!(confirm("不同的核实证据").await.is_err());
    docker.close().await;
    serve.abort();
}
