use super::*;

mod service_creation;
use crate::{
    docker::{Mode, Policy},
    maintenance::Maintenance,
    startup::discover_docker,
};
use futures_util::{StreamExt, pin_mut};
use nix::fcntl::{Flock, FlockArg};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{fs, os::unix::fs::DirBuilderExt};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    net::{UnixListener, UnixStream},
    sync::{mpsc, oneshot},
    task::JoinSet,
};

const ID: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const OTHER: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
const OPERATION: &str = "docker-container-operation";
const DEPLOYMENT: &str = "database-provision";
const WAIT: Duration = Duration::from_secs(4);

struct Fixture(PathBuf);

impl Fixture {
    fn new() -> Self {
        let path = Path::new("/tmp").join(format!(
            "ely-power-{}",
            crate::random_id::uuid_v4().unwrap()
        ));
        fs::DirBuilder::new().mode(0o700).create(&path).unwrap();
        Self(path)
    }

    fn ledger(&self, domain: &str) -> PathBuf {
        self.0.join(match domain {
            OPERATION => "state/agent-container-operations",
            DEPLOYMENT => "state/agent-database-provisions",
            _ => unreachable!(),
        })
    }

    fn record(&self, domain: &str, request_id: &str, fields: Value) -> (PathBuf, Value) {
        let id = format!("{:x}", Sha256::digest(format!("{domain}:{request_id}")));
        let mut record = json!({
            "id":id, "requestId":request_id, "target":ID, "digest":OTHER,
            "state":"unknown", "stage":"dispatched", "updatedAt":"2026-10-04T03:02:01Z"
        });
        record
            .as_object_mut()
            .unwrap()
            .extend(fields.as_object().unwrap().clone());
        let path = self.ledger(domain).join(format!("{id}.json"));
        crate::atomic_file::atomic_write(&path, record.to_string().as_bytes()).unwrap();
        (path, record)
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn unfinished_records_keep_new_and_old_container_names_protected_after_restart() {
    let fixture = Fixture::new();
    let (path, record) = fixture.record(OPERATION, ID, json!({
        "state":"running",
        "recreate":{"name":"primary","candidateId":OTHER,"candidateName":"candidate","backupName":"backup"},
        "result":{"raw":42,"message":"原回执"}
    }));
    let ledger = fixture.ledger(OPERATION);
    assert!(
        history::blocks(
            &ledger,
            &HashSet::new(),
            &Mutex::default(),
            OTHER,
            "outside"
        )
        .unwrap()
    );
    assert!(
        history::blocks(
            &ledger,
            &HashSet::new(),
            &Mutex::default(),
            "outside",
            "backup"
        )
        .unwrap()
    );
    assert!(
        history::blocks(
            &ledger,
            &HashSet::new(),
            &Mutex::default(),
            "outside",
            "candidate"
        )
        .unwrap()
    );
    assert!(
        history::blocks(
            &ledger,
            &HashSet::new(),
            &Mutex::default(),
            "outside",
            "primary"
        )
        .unwrap()
    );
    assert!(history::blocks(&ledger, &HashSet::new(), &Mutex::default(), "outside", "").is_err());
    assert!(
        !history::blocks(
            &ledger,
            &HashSet::new(),
            &Mutex::default(),
            "outside",
            "another"
        )
        .unwrap()
    );
    let recovered: Value = serde_json::from_slice(&fs::read(path).unwrap()).unwrap();
    assert_eq!(recovered["state"], "unknown");
    assert_eq!(
        recovered["errorCode"],
        "docker-container-operation-interrupted"
    );
    for field in ["id", "requestId", "digest", "stage", "recreate", "result"] {
        assert_eq!(record[field], recovered[field]);
    }
}

#[test]
fn terminal_evidence_releases_a_barrier_only_with_matching_identity_and_status() {
    let fixture = Fixture::new();
    let ledger = fixture.ledger(OPERATION);
    let (path, mut record) = fixture.record(
        OPERATION,
        ID,
        json!({
            "execId": OTHER, "execObservedRunning":true,
        }),
    );
    let proof = json!({
        "taskId":record["id"], "requestId":ID, "target":ID, "digest":OTHER, "execId":OTHER,
        "exitCode": 126, "observedAt":"2026-10-04T03:02:01Z", "outputRecovered":false
    });
    record["observation"] = proof;
    save(&path, &record);
    assert!(history::blocks(&ledger, &HashSet::new(), &Mutex::default(), ID, "app").unwrap());
    record["observation"]["exitCode"] = json!(0);
    save(&path, &record);
    assert!(!history::blocks(&ledger, &HashSet::new(), &Mutex::default(), ID, "app").unwrap());
    record["observation"]["execId"] = json!(ID);
    save(&path, &record);
    assert!(history::blocks(&ledger, &HashSet::new(), &Mutex::default(), ID, "app").is_err());
    record.as_object_mut().unwrap().remove("observation");
    record["resolution"] = json!({
        "id":"proof", "taskId":record["id"], "requestId":ID,"target":ID,
        "digest":OTHER, "decision":"confirmed-completed","evidence":"已核实"
    });
    save(&path, &record);
    assert!(!history::blocks(&ledger, &HashSet::new(), &Mutex::default(), ID, "app").unwrap());

    record.as_object_mut().unwrap().remove("resolution");
    record["recreate"] = json!({
        "name":"app","candidateId":OTHER,"candidateName":"candidate","backupName":"backup",
        "observation":{"state":"succeeded","observedAt":"2026-10-04T03:02:01Z"}
    });
    save(&path, &record);
    assert!(
        history::blocks(
            &ledger,
            &HashSet::new(),
            &Mutex::default(),
            OTHER,
            "candidate"
        )
        .unwrap()
    );
    record["stage"] = json!("recreate-committing");
    save(&path, &record);
    assert!(
        !history::blocks(
            &ledger,
            &HashSet::new(),
            &Mutex::default(),
            OTHER,
            "candidate"
        )
        .unwrap()
    );
}

fn save(path: &Path, record: &Value) {
    crate::atomic_file::atomic_write(path, record.to_string().as_bytes()).unwrap();
}

#[tokio::test]
async fn restart_event_precedes_engine_write_and_disconnected_client_keeps_both_leases() {
    let fixture = Fixture::new();
    let socket = fixture.0.join("engine.sock");
    let listener = UnixListener::bind(&socket).unwrap();
    let (notify, mut received) = mpsc::channel(1);
    let engine = tokio::spawn(async move {
        let mut tasks = JoinSet::new();
        loop {
            tokio::select! {
                result = tasks.join_next(), if !tasks.is_empty() => result.unwrap().unwrap(),
                result = listener.accept() => { tasks.spawn(handle(result.unwrap().0, notify.clone())); }
            }
        }
    });
    let docker = discover_docker(
        Mode::Host,
        socket,
        Policy {
            mount_root: "/srv".into(),
            reserved_ports: [22, 48100, 48101],
        },
        &fixture.0,
    )
    .await;
    let maintenance = Maintenance::new(&fixture.0);
    let permit = maintenance.try_admit().await.ok().unwrap();
    let service = docker.service().unwrap();
    let stream = service.event_stream("").unwrap();
    pin_mut!(stream);
    let request = tokio::spawn({
        let docker = docker.clone();
        async move {
            docker
                .mutate_container("primary".into(), ContainerMutation::Restart, Some(permit))
                .await
        }
    });
    let finish = timeout(WAIT, received.recv()).await.unwrap().unwrap();
    timeout(WAIT, async {
        while let Some(Ok(frame)) = stream.next().await {
            if frame.starts_with(b"event: container/updated") {
                let raw = std::str::from_utf8(&frame).unwrap();
                assert!(
                    raw.contains(r#""status":"restarting","startedAt":"2026-10-04T03:02:01Z""#)
                );
                return;
            }
        }
        panic!("missing restarting event");
    })
    .await
    .unwrap();
    request.abort();
    assert!(request.await.err().unwrap().is_cancelled());
    let failure = docker
        .mutate_container("other-alias".into(), ContainerMutation::Stop, None)
        .await
        .err()
        .unwrap();
    assert_eq!(failure.status(), StatusCode::CONFLICT);
    let provision = &service.mutations.as_ref().unwrap().provision;
    assert!(provision.try_reserve(ID, "different-name").is_none());
    let lock = fixture.0.join("state/panel-maintenance/operations.lock");
    let lock_result = Flock::lock(
        fs::File::open(&lock).unwrap(),
        FlockArg::LockExclusiveNonblock,
    );
    assert!(matches!(lock_result, Err((_, nix::errno::Errno::EAGAIN))));

    finish.send(()).unwrap();
    timeout(WAIT, docker.close()).await.unwrap();
    assert!(provision.try_reserve(ID, "app").is_some());
    assert!(
        Flock::lock(
            fs::File::open(lock).unwrap(),
            FlockArg::LockExclusiveNonblock
        )
        .is_ok()
    );
    engine.abort();
}

async fn handle(socket: UnixStream, notify: mpsc::Sender<oneshot::Sender<()>>) {
    let mut socket = BufReader::new(socket);
    let mut line = String::new();
    if socket.read_line(&mut line).await.unwrap() == 0 {
        return;
    }
    let request = line.trim_end().to_owned();
    loop {
        line.clear();
        if socket.read_line(&mut line).await.unwrap() == 0 || line == "\r\n" {
            break;
        }
    }
    let (status, body) = match request.as_str() {
        "GET /v1.41/version HTTP/1.1" => (200, json!({"ApiVersion":"1.52"})),
        "GET /v1.41/containers/json?all=1 HTTP/1.1" => (200, json!([])),
        "GET /v1.41/containers/primary/json HTTP/1.1"
        | "GET /v1.41/containers/other-alias/json HTTP/1.1" => (200, inspect()),
        request if request == format!("GET /v1.41/containers/{ID}/json HTTP/1.1") => {
            (200, inspect())
        }
        request if request == format!("POST /v1.41/containers/{ID}/restart HTTP/1.1") => {
            let (finish, wait) = oneshot::channel();
            notify.send(finish).await.unwrap();
            wait.await.unwrap();
            (200, Value::Null)
        }
        request if request.starts_with("GET /v1.41/events?") => {
            std::future::pending::<()>().await;
            unreachable!()
        }
        _ => panic!("unexpected Engine request: {request}"),
    };
    let body = body.to_string();
    let _ = socket.write_all(format!("HTTP/1.1 {status} Fixture\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).as_bytes()).await;
}

fn inspect() -> Value {
    json!({
        "Id":ID,"Name":"/app","Created":"2026-10-04T03:02:01Z",
        "State":{"Status":"running","StartedAt":"2026-10-04T03:02:01Z"}, "Config":{},"HostConfig":{},
        "Mounts":[], "Image":format!("sha256:{OTHER}")
    })
}

#[tokio::test]
async fn agent_lifecycle_uses_frozen_approval_target_and_docker_readback() {
    use crate::{
        platform::{Platform, SystemSource},
        tools::{
            Authority, Binding, Catalogs, ContentTools, Registry, arguments_digest,
            docker::{ReadTools, lifecycle::Lifecycle},
            events::ToolError,
        },
    };
    use std::sync::atomic::{AtomicI64, AtomicU8, AtomicUsize, Ordering};
    let fixture = Fixture::new();
    let socket = fixture.0.join("engine.sock");
    let listener = UnixListener::bind(&socket).unwrap();
    let state = Arc::new(AtomicU8::new(0));
    let kind = Arc::new(AtomicU8::new(0));
    let writes = Arc::new(AtomicUsize::new(0));
    let pids = Arc::new(AtomicI64::new(10));
    let engine = tokio::spawn({
        let (state, kind, writes, pids) =
            (state.clone(), kind.clone(), writes.clone(), pids.clone());
        async move {
            let mut tasks = JoinSet::new();
            loop {
                tokio::select! {
                    result = tasks.join_next(), if !tasks.is_empty() => result.unwrap().unwrap(),
                    result = listener.accept() => {
                        tasks.spawn(lifecycle_fixture(result.unwrap().0, state.clone(), kind.clone(), writes.clone(), pids.clone()));
                    }
                }
            }
        }
    });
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
    let super::super::State::Ready(service) = Arc::get_mut(&mut docker.0).unwrap() else {
        panic!("expected fixture Docker engine")
    };
    service.firewall = None;
    service.runtime = "host";

    let go_records = std::env::var_os("ELYSIAN_GO_UPDATE_RECORDS").map(PathBuf::from);
    if let Some(root) = &go_records {
        let args = json!({"id":OTHER,"requestId":"1".repeat(64),"pidsLimit":6});
        let request = crate::docker::container_update::Input::parse(&args.to_string())
            .unwrap()
            .reference();
        let bytes = fs::read(root.join("go-running.json")).unwrap();
        crate::atomic_file::atomic_write(
            &fixture
                .ledger(OPERATION)
                .join(format!("{}.json", request.id)),
            &bytes,
        )
        .unwrap();
        let task = await_update(&docker, &request).await;
        assert_eq!(task["state"], "unknown");
        assert_eq!(task["stage"], "dispatched");
        assert_eq!(task["result"], json!({"persisted":"Go"}));
    }

    let auth = Authority::new(|_| Ok(()));
    let catalogs = Catalogs::new_with_host_services(
        Registry::new(auth.clone(), vec![]),
        Platform::new(Arc::new(SystemSource), fixture.0.clone()),
        None,
        ReadTools::new(docker.clone()),
        None,
        None,
        ContentTools {
            docker_lifecycle: Some(Lifecycle {
                docker: docker.clone(),
                databases: crate::database::containers::Service::new(
                    &fixture.0,
                    docker.clone(),
                    None,
                )
                .map(Arc::new),
                websites: Some(Arc::new(crate::websites::Websites::new(
                    &fixture.0,
                    fixture.0.join("caddy.sock"),
                    docker.clone(),
                    None,
                ))),
                maintenance: Some(Maintenance::new(&fixture.0)),
                capacity: crate::platform::capacity::HostCapacity::new(Arc::new(SystemSource)),
                firewall: None,
            }),
            ..Default::default()
        },
    );
    let inventory: Value =
        serde_json::from_str(include_str!("../../../../compat/go-inventory.json")).unwrap();
    let call = |name: &'static str, arguments: Value, approved: Value| {
        let (auth, catalogs, inventory) = (auth.clone(), catalogs.clone(), &inventory);
        async move {
            let row = inventory["tools"]
                .as_array()
                .unwrap()
                .iter()
                .find(|row| row["name"] == name)
                .unwrap();
            let catalog = row["agentDigest"].as_str().unwrap();
            let cancel = tokio_util::sync::CancellationToken::new();
            let lease = catalogs.acquire(catalog, cancel.clone()).await.unwrap();
            let handler = lease.lookup(name).unwrap();
            let ticket = auth
                .issue(Binding {
                    run: "run".into(),
                    operation: "operation".into(),
                    dispatch: "dispatch".into(),
                    tool: name.into(),
                    arguments_digest: arguments_digest(&approved).unwrap(),
                    snapshot_digest: "snapshot".into(),
                    catalog: catalog.to_owned(),
                })
                .unwrap();
            let outcome = handler
                .dispatch(ticket.clone(), arguments.clone(), cancel.clone())
                .await
                .unwrap()
                .outcome;
            if outcome.is_ok() {
                assert!(
                    handler
                        .execute(ticket, arguments, cancel)
                        .await
                        .unwrap_err()
                        .contains("已使用")
                );
            }
            lease.release().await.unwrap();
            outcome
        }
    };
    let power = "docker_container_power";
    let remove = "docker_container_remove";
    let start = json!({"id":ID,"action":"start"});
    let stop = json!({"id":ID,"action":"stop"});
    let target = json!({"id":ID});
    let obsolete = call("docker_container_start", target.clone(), target.clone()).await;
    assert!(matches!(
        obsolete,
        Err(ToolError::Business {
            not_dispatched: true,
            ..
        })
    ));
    let forged = call(power, start.clone(), stop.clone()).await;
    assert!(forged.is_err());
    assert_eq!(writes.load(Ordering::SeqCst), 0);
    let started = call(power, start.clone(), start.clone()).await.unwrap();
    assert_eq!(started["status"], "running");
    assert_eq!(started["ownership"], "user");
    assert_eq!(started["exposure"], json!(["root-user"]));
    let rejected = call(remove, target.clone(), target.clone()).await;
    assert!(matches!(
        rejected,
        Err(ToolError::Business {
            not_dispatched: true,
            ..
        })
    ));
    assert_eq!(writes.load(Ordering::SeqCst), 1);

    state.store(3, Ordering::SeqCst);
    let unknown = call(power, stop.clone(), stop.clone()).await;
    assert!(matches!(unknown, Err(ToolError::Internal(_))));
    assert_eq!(writes.load(Ordering::SeqCst), 2);

    state.store(1, Ordering::SeqCst);
    assert_eq!(
        call(power, stop.clone(), stop).await.unwrap()["status"],
        "stopped"
    );
    assert_eq!(
        call(remove, target.clone(), target).await.unwrap(),
        json!({"removed":true})
    );
    assert_eq!(writes.load(Ordering::SeqCst), 4);
    assert_eq!(state.load(Ordering::SeqCst), 2);

    state.store(1, Ordering::SeqCst);
    let databases = fixture.0.join("config/databases.json");
    let adopted = json!({"id":"fixture-db", "engine":"MySQL", "versionTag":"8.0", "source":"adopted",
        "containerId":ID, "containerName":"app", "state":"active"});
    save(&databases, &json!([adopted.clone()]));
    let restart = json!({"id":ID,"action":"restart"});
    assert_eq!(
        call(power, restart.clone(), restart.clone()).await.unwrap()["status"],
        "running"
    );
    let target = json!({"id":ID});
    assert!(matches!(
        call(remove, target.clone(), target.clone()).await,
        Err(ToolError::Business {
            code: "database-container-operation-failed",
            not_dispatched: true,
            ..
        })
    ));
    let mut sibling = adopted.clone();
    sibling["id"] = json!("sibling");
    save(&databases, &json!([adopted, sibling]));
    assert!(matches!(
        call(power, restart.clone(), restart.clone()).await,
        Err(ToolError::Business {
            code: "database-container-operation-failed",
            not_dispatched: true,
            ..
        })
    ));
    assert_eq!(writes.load(Ordering::SeqCst), 6);

    save(&databases, &json!([]));
    kind.store(1, Ordering::SeqCst);
    let websites = fixture.0.join("config/websites.json");
    let site = json!({"id":"fixture-site", "kind":"html", "name":"app", "rootDir":"/srv/site", "port":8080,
        "containerName":"app", "containerId":ID, "imageRef":"fixture:web", "accessMode":"direct"});
    save(&websites, &json!([site.clone()]));
    let result = call(power, restart.clone(), restart.clone()).await.unwrap();
    assert_eq!(result["ownership"], "website");
    assert_eq!(result["status"], "running");
    assert!(matches!(
        call(remove, target.clone(), target).await,
        Err(ToolError::Business {
            code: "website-container-operation-failed",
            not_dispatched: true,
            ..
        })
    ));
    let mut mismatched = site;
    mismatched["containerName"] = json!("wrong");
    save(&websites, &json!([mismatched]));
    assert!(matches!(
        call(power, restart.clone(), restart).await,
        Err(ToolError::Business {
            code: "website-container-operation-failed",
            not_dispatched: true,
            ..
        })
    ));
    assert_eq!(writes.load(Ordering::SeqCst), 8);
    kind.store(2, Ordering::SeqCst);
    assert!(matches!(
        call(power, start.clone(), start).await,
        Err(ToolError::Business {
            code: "docker-operation-rejected",
            not_dispatched: true,
            ..
        })
    ));
    assert_eq!(writes.load(Ordering::SeqCst), 8);
    kind.store(0, Ordering::SeqCst);
    save(&websites, &json!([]));
    let update = crate::tools::docker::lifecycle::UPDATE;
    let clear = json!({"id":ID,"requestId":"d".repeat(64),"pidsLimit":0});
    let args = crate::docker::container_update::Input::parse(&clear.to_string()).unwrap();
    let reference = args.reference();
    assert_eq!(
        reference.digest,
        "e44de4cbcb4fc57c0d86c7f88bc6fbef936ff192bebcad5cfed04a5db17d9ef5"
    );
    let accepted = call(update, clear.clone(), clear.clone()).await.unwrap();
    assert_eq!(accepted["task"], serde_json::to_value(&reference).unwrap());
    assert_eq!(accepted["value"]["stage"], "accepted");
    let finished = await_update(&docker, &reference).await;
    assert_eq!(finished["state"], "succeeded");
    assert_eq!(
        finished["result"]["changes"]["pidsLimit"],
        json!({"from":10,"to":0})
    );
    assert_eq!(finished["result"]["warningCount"], 1);
    assert_eq!(pids.load(Ordering::SeqCst), -1);
    assert_eq!(
        call(update, clear.clone(), clear.clone()).await.unwrap()["value"],
        finished
    );

    let mut conflict = clear;
    conflict["pidsLimit"] = json!(20);
    assert!(matches!(
        call(update, conflict.clone(), conflict).await,
        Err(ToolError::Business {
            not_dispatched: true,
            ..
        })
    ));

    let stale = json!({"id":ID,"requestId":"e".repeat(64),"pidsLimit":20});
    let reference = crate::docker::container_update::Input::parse(&stale.to_string())
        .unwrap()
        .reference();
    call(update, stale.clone(), stale.clone()).await.unwrap();
    let finished = await_update(&docker, &reference).await;
    assert_eq!(finished["state"], "unknown");
    assert_eq!(finished["errorCode"], "docker-container-update-unknown");
    let newer = json!({"id":ID,"requestId":"f".repeat(64),"pidsLimit":5});
    assert!(matches!(
        call(update, newer.clone(), newer.clone()).await,
        Err(ToolError::Business {
            not_dispatched: true,
            ..
        })
    ));
    assert!(
        docker
            .mutate_container(ID.into(), ContainerMutation::Stop, None)
            .await
            .is_err()
    );
    assert_eq!(writes.load(Ordering::SeqCst), 10);
    let record = fixture
        .ledger(OPERATION)
        .join(format!("{}.json", reference.id));
    let stored = fs::read(&record).unwrap();
    fs::remove_file(&record).unwrap();
    let missing = crate::docker::container_update::Input::parse(&newer.to_string())
        .unwrap()
        .reference();
    assert!(
        docker
            .seal_container_operation(&missing, &CancellationToken::new())
            .is_err()
    );
    crate::atomic_file::atomic_write(&record, &stored).unwrap();
    let resolution = task_records::Resolution {
        id: "review-update-1".into(),
        task_id: reference.id.clone(),
        request_id: reference.request_id.clone(),
        target: reference.target.clone(),
        digest: reference.digest.clone(),
        decision: "confirmed-stopped".into(),
        evidence: "已回读并核实容器配置".into(),
        effect: String::new(),
    };
    docker
        .resolve_container_operation(
            resolution.clone(),
            crate::docker::container_operations::OperationKind::Update,
        )
        .unwrap();
    docker
        .resolve_container_operation(
            resolution,
            crate::docker::container_operations::OperationKind::Update,
        )
        .unwrap();
    assert_eq!(await_update(&docker, &reference).await, finished);
    let sealed = docker
        .seal_container_operation(&missing, &CancellationToken::new())
        .unwrap();
    assert_eq!(
        await_update(&docker, &sealed).await["stage"],
        "not-accepted"
    );
    assert_eq!(
        call(update, newer.clone(), newer).await.unwrap()["value"]["state"],
        "failed"
    );
    assert_eq!(writes.load(Ordering::SeqCst), 10);
    if let Some(root) = go_records {
        for entry in fs::read_dir(fixture.ledger(OPERATION)).unwrap() {
            let entry = entry.unwrap();
            let bytes = fs::read(entry.path()).unwrap();
            let task: Value = serde_json::from_slice(&bytes).unwrap();
            if task["target"] == ID {
                crate::atomic_file::atomic_write(
                    &root.join("rust").join(entry.file_name()),
                    &bytes,
                )
                .unwrap();
            }
        }
    }
    catalogs.close().await.unwrap();
    docker.close().await;
    engine.abort();
}

async fn await_update(docker: &Docker, reference: &task_records::Reference) -> Value {
    timeout(WAIT, async {
        loop {
            let task = docker
                .observe_container_operation(reference)
                .unwrap()
                .unwrap();
            let store = docker.service().unwrap().mutations.as_ref().unwrap();
            if task.state != task_records::State::Running
                && !store.history.lock().unwrap().contains(&reference.id)
            {
                return serde_json::to_value(task).unwrap();
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap()
}

#[tokio::test]
async fn exec_checks_frozen_scope_redacts_output_and_recovers_an_uncertain_stream() {
    use crate::docker::container_operations::OperationKind;
    use crate::tools::{
        Authority, Binding, Catalogs, ContentTools, Registry, arguments_digest,
        docker::{
            ReadTools,
            lifecycle::{EXEC, Lifecycle, bind_task, frozen_async, operation_reference},
        },
        events::ToolError,
    };
    use http_body_util::{BodyExt, Full};
    use hyper::{
        Request,
        body::{Bytes, Incoming},
        service::service_fn,
    };
    use hyper_util::rt::TokioIo;
    use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};
    let fixture = Fixture::new();
    let go_records = std::env::var_os("ELYSIAN_GO_EXEC_RECORDS").map(PathBuf::from);
    let socket = fixture.0.join("engine.sock");
    let listener = UnixListener::bind(&socket).unwrap();
    let status = Arc::new(AtomicUsize::new(0));
    let writes = Arc::new(AtomicUsize::new(0));
    let engine = tokio::spawn({
        let (status, writes) = (status.clone(), writes.clone());
        async move {
            let mut requests = JoinSet::new();
            loop {
                tokio::select! {
                    task = requests.join_next(), if !requests.is_empty() => { task.unwrap().unwrap(); }
                    socket = listener.accept() => {
                        let (status, writes) = (status.clone(), writes.clone());
                        requests.spawn(async move {
                            let conn = service_fn(move |request: Request<Incoming>| {
                                let (status, writes) = (status.clone(), writes.clone());
                                async move {
                                    let status = status.load(SeqCst);
                                    let route = request.uri().path().trim_start_matches("/v1.41");
                                    let raw = match (request.method().as_str(), route) {
                                        ("GET", "/version") => (200, br#"{"ApiVersion":"1.52"}"#.to_vec()),
                                        ("GET", "/containers/json") => (200, b"[]".to_vec()),
                                        ("GET", route) if route == format!("/containers/{ID}/json") =>
                                            (200, inspect().to_string().into_bytes()),
                                        ("POST", route) if route == format!("/containers/{ID}/exec") => {
                                            let body: Value = serde_json::from_slice(
                                                &request.into_body().collect().await.unwrap().to_bytes()
                                            ).unwrap();
                                            assert_eq!(body["Cmd"], json!(["printf", "<fixture>&"]));
                                            assert_eq!(body["WorkingDir"], "/srv");
                                            assert_eq!(body["Privileged"], false);
                                            writes.fetch_add(1, SeqCst);
                                            (201, json!({"Id":OTHER}).to_string().into_bytes())
                                        }
                                        ("POST", route) if route == format!("/exec/{OTHER}/start") => {
                                            writes.fetch_add(1, SeqCst);
                                            let mut stream = Vec::new();
                                            for (id, data) in [(1, &b"private-credential"[..]), (2, &b"notice"[..])] {
                                                stream.extend([id, 0, 0, 0]);
                                                stream.extend((data.len() as u32).to_be_bytes());
                                                stream.extend(data);
                                            }
                                            if status != 0 { stream.pop(); }
                                            (200, stream)
                                        }
                                        ("GET", route) if route == format!("/exec/{OTHER}/json") =>
                                            (200, json!({"Running":status == 2,"ExitCode":if status == 3 { 17 } else { 0 },
                                                "ContainerID":if status == 4 { OTHER } else { ID }}).to_string().into_bytes()),
                                        _ => (404, b"{}".to_vec()),
                                    };
                                    Ok::<_, std::io::Error>(hyper::Response::builder().status(raw.0)
                                        .body(Full::new(Bytes::from(raw.1))).unwrap())
                                }
                            });
                            let _ = hyper::server::conn::http1::Builder::new()
                                .serve_connection(TokioIo::new(socket.unwrap().0), conn).await;
                        });
                    }
                }
            }
        }
    });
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
    let super::super::State::Ready(service) = Arc::get_mut(&mut docker.0).unwrap() else {
        panic!("expected fixture Docker engine");
    };
    service.runtime = "host";
    let credentials = service
        .mutations
        .as_ref()
        .unwrap()
        .agent_credentials
        .clone();
    if let Some(root) = &go_records {
        const V2: &str = "1277d3010f7c8d86ebe3d2bb116d525df26db0d823781e4c802f371d95877225";
        assert!(frozen_async(EXEC, "2", V2));
        let raw = fs::read_to_string(root.join("go-input.json")).unwrap();
        let bytes = fs::read(root.join("go-task.json")).unwrap();
        let task: crate::docker::container_operations::Task =
            serde_json::from_slice(&bytes).unwrap();
        let reference = task.reference();
        assert!(bind_task(EXEC, "2", &raw, &reference).as_ref() == Some(&reference));
        let mut abbreviated = reference.clone();
        abbreviated.digest.clear();
        assert!(bind_task(EXEC, "2", &raw, &abbreviated).as_ref() == Some(&reference));
        assert!(bind_task(EXEC, "3", &raw, &reference).is_none());
        crate::atomic_file::atomic_write(
            &fixture
                .ledger(OPERATION)
                .join(format!("{}.json", reference.id)),
            &bytes,
        )
        .unwrap();
        let interrupted = await_update(&docker, &reference).await;
        assert_eq!(interrupted["state"], "unknown");
        assert_eq!(interrupted["stage"], "exec-start-dispatched");
        assert_eq!(interrupted["execObservedRunning"], true);
        assert_eq!(interrupted["result"], json!({"persisted":"Go"}));
    }
    save(
        &credentials,
        &json!([{"containerId":ID,"credentials":{"SECRET":"private-credential"}}]),
    );

    let auth = Authority::new(|_| Ok(()));
    let catalogs = Catalogs::new_with_host_services(
        Registry::new(auth.clone(), vec![]),
        crate::platform::Platform::new(Arc::new(crate::platform::SystemSource), fixture.0.clone()),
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
                capacity: crate::platform::capacity::HostCapacity::new(Arc::new(
                    crate::platform::SystemSource,
                )),
                firewall: None,
            }),
            ..Default::default()
        },
    );
    const V3: &str = "c64f8eac2ab40c2590dddf6b2c7d47bc582dc24c24d3f7bf4408136ed94173de";
    const V4: &str = "80aa2e64fc78a584f6818c554d483ec862c665e6a6e760e5fca48a08420e0ec1";
    let call = |catalog: &'static str, arguments: Value| {
        let (auth, catalogs) = (auth.clone(), catalogs.clone());
        async move {
            let cancel = CancellationToken::new();
            let lease = catalogs.acquire(catalog, cancel.clone()).await.unwrap();
            let handler = lease.lookup(EXEC).unwrap();
            let ticket = auth
                .issue(Binding {
                    run: "run".into(),
                    operation: "operation".into(),
                    dispatch: "dispatch".into(),
                    tool: EXEC.into(),
                    arguments_digest: arguments_digest(&arguments).unwrap(),
                    snapshot_digest: "snapshot".into(),
                    catalog: catalog.into(),
                })
                .unwrap();
            let outcome = handler
                .dispatch(ticket, arguments, cancel)
                .await
                .unwrap()
                .outcome;
            lease.release().await.unwrap();
            outcome
        }
    };
    let mut args = json!({"id":ID,"requestId": "1".repeat(64),"argv":["printf","<fixture>&"],"workdir":"/srv"});
    assert!(matches!(
        call(V3, args.clone()).await,
        Err(ToolError::Business {
            not_dispatched: true,
            ..
        })
    ));
    assert_eq!(writes.load(SeqCst), 0);
    let reference = operation_reference(EXEC, "4", &args.to_string()).unwrap();
    let accepted = call(V4, args.clone()).await.unwrap();
    assert_eq!(accepted["task"]["digest"], reference.digest);
    let done = await_update(&docker, &reference).await;
    assert_eq!(done["result"]["stdout"], "[REDACTED]");
    assert_eq!(done["result"]["stderr"], "notice");
    assert_eq!(done["result"]["ownership"], "user");
    let completed_path = fixture
        .ledger(OPERATION)
        .join(format!("{}.json", reference.id));
    let replay = call(V4, args.clone()).await.unwrap();
    assert_eq!(replay["value"]["state"], "succeeded");
    assert_eq!(writes.load(SeqCst), 2);

    status.store(1, SeqCst);
    args["requestId"] = json!("2".repeat(64));
    let reference = operation_reference(EXEC, "4", &args.to_string()).unwrap();
    call(V4, args.clone()).await.unwrap();
    assert_eq!(await_update(&docker, &reference).await["state"], "unknown");
    let observe = |reference: &task_records::Reference| {
        let (docker, reference) = (docker.clone(), reference.clone());
        tokio::task::spawn_blocking(move || {
            let task = docker
                .observe_container_operation(&reference)
                .unwrap()
                .unwrap();
            let observed = docker.observe_container_exec(task).unwrap();
            serde_json::to_value(observed).unwrap()
        })
    };
    assert!(observe(&reference).await.unwrap()["observation"].is_null());
    status.store(4, SeqCst);
    assert!(observe(&reference).await.unwrap()["execObservedRunning"].is_null());
    status.store(2, SeqCst);
    assert_eq!(
        observe(&reference).await.unwrap()["execObservedRunning"],
        true
    );
    let resolve = || {
        let (docker, reference) = (docker.clone(), reference.clone());
        tokio::task::spawn_blocking(move || {
            docker.resolve_container_operation(
                task_records::Resolution {
                    id: "review".into(),
                    task_id: reference.id,
                    request_id: reference.request_id,
                    target: reference.target,
                    digest: reference.digest,
                    decision: "confirmed-stopped".into(),
                    evidence: "已核实容器状态".into(),
                    effect: String::new(),
                },
                OperationKind::Exec,
            )
        })
    };
    assert!(resolve().await.unwrap().is_err());
    status.store(3, SeqCst);
    let observed = observe(&reference).await.unwrap();
    assert_eq!(observed["state"], "unknown");
    assert_eq!(observed["observation"]["exitCode"], 17);
    assert_eq!(observed["observation"]["outputRecovered"], false);
    assert!(observed["result"].is_null());
    let store = docker.service().unwrap().mutations.as_ref().unwrap();
    assert!(store.verify(ID, "app").await.is_err());
    resolve().await.unwrap().unwrap();
    status.store(4, SeqCst);
    resolve().await.unwrap().unwrap();
    assert!(store.verify(ID, "app").await.is_ok());

    status.store(1, SeqCst);
    args["requestId"] = json!("4".repeat(64));
    let zero_exit = operation_reference(EXEC, "4", &args.to_string()).unwrap();
    call(V4, args).await.unwrap();
    assert_eq!(await_update(&docker, &zero_exit).await["state"], "unknown");
    assert!(store.verify(ID, "app").await.is_err());
    status.store(2, SeqCst);
    assert_eq!(
        observe(&zero_exit).await.unwrap()["execObservedRunning"],
        true
    );
    status.store(1, SeqCst);
    let zero = observe(&zero_exit).await.unwrap();
    assert_eq!(zero["state"], "unknown");
    assert_eq!(zero["observation"]["exitCode"], 0);
    assert_eq!(zero["observation"]["outputRecovered"], false);
    assert!(zero["result"].is_null());
    assert!(store.verify(ID, "app").await.is_ok());
    assert_eq!(writes.load(SeqCst), 6);
    if let Some(root) = go_records {
        let output = root.join("rust");
        fs::DirBuilder::new()
            .mode(0o700)
            .recursive(true)
            .create(&output)
            .unwrap();
        for path in [
            completed_path,
            fixture
                .ledger(OPERATION)
                .join(format!("{}.json", reference.id)),
            fixture
                .ledger(OPERATION)
                .join(format!("{}.json", zero_exit.id)),
        ] {
            fs::copy(&path, output.join(path.file_name().unwrap())).unwrap();
        }
    }
    docker.close().await;
    engine.abort();
}

#[tokio::test]
async fn restricted_creation_checks_capacity_pins_the_image_and_reuses_the_same_request() {
    use crate::docker::agent_creation::RestrictedInput;
    use crate::platform::{DiskUsage, HostSource, capacity::HostCapacity};
    use http_body_util::{BodyExt, Full};
    use hyper::{
        Request,
        body::{Bytes, Incoming},
        service::service_fn,
    };
    use hyper_util::rt::TokioIo;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering::SeqCst};

    struct Capacity(usize);
    impl HostSource for Capacity {
        fn now(&self) -> String {
            "2026-12-03T00:00:00Z".into()
        }
        fn read(&self, path: &str) -> Option<String> {
            (path == "/proc/meminfo")
                .then(|| format!("MemTotal: 1310720 kB\nMemAvailable: {} kB\n", self.0))
        }
        fn disk(&self, _: &Path) -> Option<DiskUsage> {
            None
        }
    }

    let fixture = Fixture::new();
    let socket = fixture.0.join("engine.sock");
    let listener = UnixListener::bind(&socket).unwrap();
    let writes = Arc::new(AtomicUsize::new(0));
    let volumes = Arc::new(AtomicBool::new(true));
    let current = Arc::new(Mutex::new(Value::Null));
    let engine = tokio::spawn({
        let (writes, volumes) = (writes.clone(), volumes.clone());
        async move {
            let mut requests = JoinSet::new();
            loop {
                tokio::select! {
                    task = requests.join_next(), if !requests.is_empty() => { task.unwrap().unwrap(); }
                    connection = listener.accept() => {
                        let (writes, volumes, current) = (writes.clone(), volumes.clone(), current.clone());
                        requests.spawn(async move {
                            let handle = service_fn(move |request: Request<Incoming>| {
                                let (writes, volumes, current) = (writes.clone(), volumes.clone(), current.clone());
                                async move {
                                    let route = request.uri().path().trim_start_matches("/v1.41");
                                    let (status, value) = match (request.method().as_str(), route) {
                                        ("GET", "/version") => (200, json!({"ApiVersion":"1.52"})),
                                        ("GET", "/containers/json") => (200, json!([])),
                                        ("GET", "/images/json") => (200, json!([{"Id":format!("sha256:{OTHER}")}])),
                                        ("GET", route) if route == format!("/images/sha256%3A{OTHER}/json") => {
                                            let volumes = if volumes.load(SeqCst) { json!({"/data":{}}) } else { Value::Null };
                                            (200, json!({"Id":format!("sha256:{OTHER}"),"Size":12,"RepoTags":["local/tool:1"],
                                                "RepoDigests":[format!("mirror.invalid/tool@sha256:{ID}")],"Config":{"Volumes":volumes}}))
                                        }
                                        ("GET", route) if route == "/containers/app/json" || route == format!("/containers/{ID}/json") => {
                                            let container = current.lock().unwrap().clone();
                                            if container.is_null() { (404, json!({})) } else { (200, container) }
                                        }
                                        ("POST", "/containers/create") => {
                                            assert_eq!(request.uri().query(), Some("name=app"));
                                            let body: Value = serde_json::from_slice(
                                                &request.into_body().collect().await.unwrap().to_bytes()
                                            ).unwrap();
                                            assert_eq!(body["Image"], format!("sha256:{OTHER}"));
                                            assert_eq!(body["User"], "65532:65532");
                                            assert_eq!(body["Healthcheck"]["Test"], json!(["NONE"]));
                                            assert_eq!(
                                                body["Labels"]["elysian.agent.create-digest"],
                                                "e9d755174120900655818f8a831defa9c03060eab800a2db9155302cc133dd50"
                                            );
                                            let host = &body["HostConfig"];
                                            assert_eq!(host["ReadonlyRootfs"], true);
                                            assert_eq!(host["NetworkMode"], "none");
                                            assert_eq!(host["CapDrop"], json!(["ALL"]));
                                            assert_eq!(host["SecurityOpt"], json!(["no-new-privileges:true"]));
                                            assert_eq!(host["Memory"], 512 << 20);
                                            assert!(host["Binds"].is_null() && host["Mounts"].is_null());
                                            let mut container = inspect();
                                            container["Config"] = json!({"User":body["User"],"Labels":body["Labels"],
                                                "Image":body["Image"],"Env":["HIDDEN=private"]});
                                            container["HostConfig"] = host.clone();
                                            container["State"] = json!({"Status":"created"});
                                            *current.lock().unwrap() = container;
                                            writes.fetch_add(1, SeqCst);
                                            (201, json!({"Id":ID}))
                                        }
                                        ("POST", route) if route == format!("/containers/{ID}/start") => {
                                            current.lock().unwrap()["State"] = json!({"Status":"running","StartedAt":"2026-12-03T01:00:00Z"});
                                            writes.fetch_add(1, SeqCst);
                                            (200, json!({}))
                                        }
                                        _ => (404, json!({})),
                                    };
                                    Ok::<_, std::io::Error>(hyper::Response::builder().status(status)
                                        .body(Full::new(Bytes::from(value.to_string()))).unwrap())
                                }
                            });
                            let _ = hyper::server::conn::http1::Builder::new()
                                .serve_connection(TokioIo::new(connection.unwrap().0), handle).await;
                        });
                    }
                }
            }
        }
    });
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
    let super::super::State::Ready(service) = Arc::get_mut(&mut docker.0).unwrap() else {
        panic!("expected fixture Docker engine")
    };
    service.runtime = "host";
    let call = async |request_id: &str, available| {
        let args = json!({"name":"app","image":format!("local/tool:1@sha256:{ID}"),"requestId":request_id});
        docker
            .create_restricted(
                RestrictedInput::parse(&args.to_string()).unwrap(),
                HostCapacity::new(Arc::new(Capacity(available))),
                None,
                async { Ok(()) },
            )
            .await
    };
    let cause = call(OTHER, 786431).await.err().unwrap();
    assert!(cause.to_string().contains("当前可容纳的档位：无"));
    assert_eq!(writes.load(SeqCst), 0);
    let cause = call(OTHER, 786432).await.err().unwrap();
    assert!(cause.to_string().contains("匿名卷"));
    assert_eq!(writes.load(SeqCst), 0);

    volumes.store(false, SeqCst);
    let container = call(OTHER, 786432).await.unwrap();
    let created = serde_json::to_value(container.summary()).unwrap();
    assert_eq!(created["id"], ID);
    assert_eq!(created["status"], "running");
    assert!(!created.to_string().contains("private"));
    let retry = call(OTHER, 0).await.unwrap();
    assert_eq!(serde_json::to_value(retry.summary()).unwrap(), created);
    assert!(call(ID, 786432).await.is_err());
    assert_eq!(writes.load(SeqCst), 2);
    docker.close().await;
    engine.abort();
}

async fn lifecycle_fixture(
    socket: UnixStream,
    state: Arc<std::sync::atomic::AtomicU8>,
    kind: Arc<std::sync::atomic::AtomicU8>,
    writes: Arc<std::sync::atomic::AtomicUsize>,
    pids: Arc<std::sync::atomic::AtomicI64>,
) {
    use std::sync::atomic::Ordering::SeqCst;
    use tokio::io::AsyncReadExt;
    let mut stream = BufReader::new(socket);
    let mut line = String::new();
    if stream.read_line(&mut line).await.unwrap() == 0 {
        return;
    }
    let request = line.trim_end().to_owned();
    let mut length = 0;
    loop {
        line.clear();
        if stream.read_line(&mut line).await.unwrap() == 0 || line == "\r\n" {
            break;
        }
        if let Some((name, size)) = line.split_once(':')
            && name.eq_ignore_ascii_case("content-length")
        {
            length = size.trim().parse().unwrap();
        }
    }
    let (status, body) = match request.as_str() {
        "GET /v1.41/version HTTP/1.1" => (200, json!({"ApiVersion":"1.52"})),
        "GET /v1.41/containers/json?all=1 HTTP/1.1" => (200, json!([])),
        request if request == format!("GET /v1.41/containers/{ID}/json HTTP/1.1") => {
            let current = state.load(SeqCst);
            let mut info = inspect();
            info["HostConfig"]["PidsLimit"] = json!(pids.load(SeqCst));
            if kind.load(SeqCst) == 1 {
                info["Config"] = json!({"Image":"fixture:web","Labels":{
                    "elysian.managed":"true", "elysian.website":"true", "elysian.website.project":"fixture-site",
                    "elysian.website.kind":"html", "elysian.website.version":"html"
                }});
                info["Mounts"] = json!([{"Type":"bind","Source":"/srv/site","Destination":"/usr/share/nginx/html"}]);
            }
            if kind.load(SeqCst) == 2 {
                info["Config"] = json!({"Labels":{"elysian.agent.execution":"true"}});
            }
            if current == 2 {
                (404, Value::Null)
            } else {
                let running = current != 0;
                info["State"]["Running"] = json!(running);
                info["State"]["Status"] = json!(if running { "running" } else { "exited" });
                (200, info)
            }
        }
        request if request == format!("POST /v1.41/containers/{ID}/start HTTP/1.1") => {
            writes.fetch_add(1, SeqCst);
            state.store(1, SeqCst);
            (204, Value::Null)
        }
        request if request == format!("POST /v1.41/containers/{ID}/stop?t=10 HTTP/1.1") => {
            writes.fetch_add(1, SeqCst);
            if state.load(SeqCst) != 3 {
                state.store(0, SeqCst);
            }
            (204, Value::Null)
        }
        request if request == format!("POST /v1.41/containers/{ID}/update HTTP/1.1") => {
            let mut body = vec![0; length];
            stream.read_exact(&mut body).await.unwrap();
            let request: Value = serde_json::from_slice(&body).unwrap();
            match request["PidsLimit"].as_i64().unwrap() {
                -1 => pids.store(-1, SeqCst),
                20 => {}
                limit => panic!("unexpected fixture PID limit {limit}"),
            }
            writes.fetch_add(1, SeqCst);
            (200, json!({"Warnings":["fixture warning"]}))
        }
        request
            if request == format!("DELETE /v1.41/containers/{ID}?force=false&v=false HTTP/1.1") =>
        {
            assert_eq!(state.load(SeqCst), 0);
            writes.fetch_add(1, SeqCst);
            state.store(2, SeqCst);
            (204, Value::Null)
        }
        _ => panic!("unexpected fixture Engine request: {request}"),
    };
    let body = if status == 204 {
        String::new()
    } else {
        body.to_string()
    };
    stream.write_all(format!("HTTP/1.1 {status} Fixture\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).as_bytes()).await.unwrap();
}
