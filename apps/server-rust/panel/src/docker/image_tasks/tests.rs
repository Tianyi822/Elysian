use super::*;
use crate::{
    docker::Policy,
    startup::discover_docker,
    tools::{
        Authority, Binding, Catalogs, ContentTools, Registry, arguments_digest,
        docker::{ReadTools, images::Images},
        events::ToolError,
    },
};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    net::{UnixListener, UnixStream},
    sync::Notify,
    task::JoinSet,
    time::{sleep, timeout},
};

const WAIT: Duration = Duration::from_secs(5);
const OBJECT: &str = "sha256:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

struct Fixture(PathBuf);

impl Fixture {
    fn new() -> Self {
        let path = Path::new("/tmp").join(format!("ei-{}", crate::random_id::uuid_v4().unwrap()));
        DirBuilder::new().mode(0o700).create(&path).unwrap();
        Self(path)
    }

    async fn connect(&self) -> Docker {
        discover_docker(
            super::super::Mode::Host,
            self.0.join("engine"),
            Policy {
                mount_root: "/srv".into(),
                reserved_ports: [22, 48100, 48101],
            },
            &self.0,
        )
        .await
    }

    fn record(&self, id: &str) -> PathBuf {
        self.0.join(format!("state/agent-docker-tasks/{id}.json"))
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[derive(Default)]
struct Engine {
    attempts: AtomicUsize,
    installed: AtomicBool,
    cancel_ready: Notify,
}

async fn engine_connection(socket: UnixStream, engine: &Engine) {
    let mut socket = BufReader::new(socket);
    let mut request = String::new();
    if socket.read_line(&mut request).await.unwrap() == 0 {
        return;
    }
    loop {
        let mut header = String::new();
        if socket.read_line(&mut header).await.unwrap() == 0 || header == "\r\n" {
            break;
        }
    }
    let path = request.split_ascii_whitespace().nth(1).unwrap();
    let (status, body) = match path {
        "/v1.41/version" => (200, json!({"ApiVersion":"1.52"})),
        "/v1.41/containers/json?all=1" => (200, json!([])),
        "/v1.41/images/json" => (
            200,
            if engine.installed.load(Ordering::SeqCst) {
                json!([{"Id":OBJECT}])
            } else {
                json!([])
            },
        ),
        path if path.starts_with("/v1.41/images/sha256") => (
            200,
            json!({
                "Id":OBJECT, "Size":1_000_000, "Created":"2026-12-01T00:00:00Z", "RepoTags":["alpine:3"]
            }),
        ),
        path if path.starts_with("/v1.41/images/create?fromImage=") => {
            engine.attempts.fetch_add(1, Ordering::SeqCst);
            match path.split_once('=').unwrap().1 {
                "rejected%3A1" => {
                    reply(&mut socket, 200, br#"{"error":"private remote error"}"#).await;
                }
                "alpine%3A3" => {
                    engine.installed.store(true, Ordering::SeqCst);
                    reply(&mut socket, 200, b"{\"status\":\"Pull complete\"}\n").await;
                }
                "slow%3A1" => {
                    socket.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 10000\r\n\r\n{\"status\":\"Downloading\",\"id\":\"layer\",\"progressDetail\":{\"current\":1,\"total\":10}}\n").await.unwrap();
                    engine.cancel_ready.notify_one();
                    let mut after = String::new();
                    let _ = socket.read_line(&mut after).await;
                }
                _ => panic!("unexpected pull request: {request}"),
            }
            return;
        }
        _ => panic!("unexpected Engine request: {request}"),
    };
    reply(&mut socket, status, body.to_string().as_bytes()).await;
}

async fn reply(socket: &mut BufReader<UnixStream>, status: u16, body: &[u8]) {
    let header = format!(
        "HTTP/1.1 {status} Fixture\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    socket.write_all(header.as_bytes()).await.unwrap();
    socket.write_all(body).await.unwrap();
}

async fn wait_terminal(docker: &Docker, reference: &Reference) -> Task {
    timeout(WAIT, async {
        loop {
            let task = docker
                .pull_task(reference, false, || Ok(()))
                .unwrap()
                .unwrap();
            if task.state != State::Running {
                return task;
            }
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap()
}

#[tokio::test]
async fn image_tools_bind_authority_and_keep_durable_pull_outcomes() {
    let fixture = Fixture::new();
    let listener = UnixListener::bind(fixture.0.join("engine")).unwrap();
    let engine = Arc::new(Engine::default());
    let accept = tokio::spawn({
        let engine = engine.clone();
        async move {
            let mut connections = JoinSet::new();
            loop {
                tokio::select! {
                    done = connections.join_next(), if !connections.is_empty() => done.unwrap().unwrap(),
                    client = listener.accept() => {
                        let engine = engine.clone();
                        connections.spawn(async move { engine_connection(client.unwrap().0, &engine).await });
                    }
                }
            }
        }
    });
    let docker = fixture.connect().await;
    let authority = Authority::new(|_| Ok(()));
    let catalog = Catalogs::new_with_host_services(
        Registry::new(authority.clone(), vec![]),
        crate::platform::Platform::new(Arc::new(crate::platform::SystemSource), fixture.0.clone()),
        None,
        ReadTools::new(docker.clone()),
        None,
        None,
        ContentTools {
            docker_images: Some(Images {
                docker: docker.clone(),
                maintenance: None,
            }),
            ..Default::default()
        },
    );
    let inventory: Value =
        serde_json::from_str(include_str!("../../../../compat/go-inventory.json")).unwrap();
    let call = |name: &'static str, args: Value, approved: Option<Value>| {
        let (catalog, authority, inventory) = (catalog.clone(), authority.clone(), &inventory);
        async move {
            let row = inventory["tools"]
                .as_array()
                .unwrap()
                .iter()
                .find(|row| row["name"] == name)
                .unwrap();
            let digest = row["agentDigest"].as_str().unwrap();
            let cancel = CancellationToken::new();
            let lease = catalog.acquire(digest, cancel.clone()).await.unwrap();
            let ticket = authority
                .issue(Binding {
                    run: "run".into(),
                    operation: "operation".into(),
                    dispatch: "dispatch".into(),
                    tool: name.into(),
                    arguments_digest: arguments_digest(approved.as_ref().unwrap_or(&args)).unwrap(),
                    snapshot_digest: "snapshot".into(),
                    catalog: digest.into(),
                })
                .unwrap();
            let result = lease
                .lookup(name)
                .unwrap()
                .dispatch(ticket, args, cancel)
                .await;
            lease.release().await.unwrap();
            result.unwrap().outcome
        }
    };
    let rejected_id = "a".repeat(64);
    let created = call(
        "docker_image_pull",
        json!({"id":"rejected:1","requestId":rejected_id}),
        None,
    )
    .await
    .unwrap();
    let reference: Reference = serde_json::from_value(created["task"].clone()).unwrap();
    let failed = wait_terminal(&docker, &reference).await;
    assert_eq!(failed.state, State::Failed);
    assert_eq!(failed.error_code, "docker-pull-failed");
    assert!(
        !serde_json::to_string(&failed)
            .unwrap()
            .contains("private remote error")
    );

    let ok_id = "b".repeat(64);
    let args = json!({"id":"alpine:3","requestId":ok_id,"registry":"https://DOCKER.IO:443/"});
    let created = call("docker_image_pull", args.clone(), None).await.unwrap();
    let reference: Reference = serde_json::from_value(created["task"].clone()).unwrap();
    let task = wait_terminal(&docker, &reference).await;
    assert_eq!(task.state, State::Succeeded);
    let receipt = call("docker_image_pull", args.clone(), None).await.unwrap();
    assert_eq!(receipt["value"]["image"]["name"], "alpine");
    assert!(receipt["value"].get("registry").is_none());
    assert_eq!(
        call(
            "docker_image_pull_get",
            json!({"id":"alpine:3","taskId":task.id}),
            None
        )
        .await
        .unwrap(),
        receipt["value"]
    );
    let logs = call(
        "docker_image_pull_logs",
        json!({"id":"alpine:3","taskId":task.id,"limit":1}),
        None,
    )
    .await
    .unwrap();
    assert_eq!(logs["entries"][0]["state"], "accepted");
    assert_eq!(logs["next"], "1");

    let slow_id = "c".repeat(64);
    let args = json!({"id":"slow:1","requestId":slow_id});
    let forged = call(
        "docker_image_pull",
        args.clone(),
        Some(json!({"id":"other:1","requestId":slow_id})),
    )
    .await;
    assert!(forged.is_err());
    assert_eq!(engine.attempts.load(Ordering::SeqCst), 2);
    let created = call("docker_image_pull", args.clone(), None).await.unwrap();
    let reference: Reference = serde_json::from_value(created["task"].clone()).unwrap();
    timeout(WAIT, engine.cancel_ready.notified()).await.unwrap();
    let cancel = json!({"id":"slow:1","taskId":reference.id});
    let wrong = json!({"id":"other:1","taskId":reference.id});
    let forged = call("docker_image_pull_cancel", wrong, None).await;
    assert!(matches!(
        forged,
        Err(ToolError::Business {
            not_dispatched: true,
            ..
        })
    ));
    let cancelled = call("docker_image_pull_cancel", cancel, None)
        .await
        .unwrap();
    assert_eq!(cancelled["value"]["cancelRequested"], true);
    let task = wait_terminal(&docker, &reference).await;
    assert_eq!(task.state, State::Unknown);
    assert_eq!(task.error_code, "docker-pull-unknown");
    let repeat = call("docker_image_pull", args, None).await.unwrap();
    assert_eq!(repeat["value"]["state"], "unknown");
    assert!(
        call(
            "docker_image_pull",
            json!({"id":"slow:1","requestId":"d".repeat(64)}),
            None
        )
        .await
        .is_err()
    );
    assert_eq!(engine.attempts.load(Ordering::SeqCst), 3);
    docker.close().await;

    let historical = "e".repeat(64);
    let old_id = task_id(&historical);
    let path = fixture.record(&old_id);
    let interop = std::env::var_os("ELYSIAN_GO_PULL_RECORDS").map(PathBuf::from);
    let raw = if let Some(dir) = &interop {
        std::fs::read(dir.join("go-running.json")).unwrap()
    } else {
        serde_json::to_vec(
            &json!({"id":old_id,"requestId":historical,"imageRef":"go:1","state":"running",
            "createdAt":"2026-12-01T00:00:00Z","updatedAt":"2026-12-01T00:01:00Z",
            "progress":{"phase":"downloading","layerId":"layer","currentBytes":1,"totalBytes":10}}),
        )
        .unwrap()
    };
    task_records::write(&path, &raw).unwrap();
    let raw: Value = serde_json::from_slice(&raw).unwrap();
    let replacement = fixture.connect().await;
    let old_ref = Reference {
        domain: DOMAIN.into(),
        id: String::new(),
        request_id: historical,
        target: "go:1".into(),
        digest: String::new(),
    };
    let restored = replacement
        .pull_task(&old_ref, false, || Ok(()))
        .unwrap()
        .unwrap();
    assert_eq!(restored.state, State::Unknown);
    assert_eq!(restored.error_code, "docker-pull-interrupted");
    let persisted: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    assert_eq!(persisted["progress"], raw["progress"]);
    assert_eq!(persisted["updatedAt"], raw["updatedAt"]);
    replacement.close().await;
    if let Some(dir) = interop {
        for entry in std::fs::read_dir(path.parent().unwrap()).unwrap() {
            let file = entry.unwrap();
            std::fs::copy(file.path(), dir.join("rust-records").join(file.file_name())).unwrap();
        }
    }
    accept.abort();
}
