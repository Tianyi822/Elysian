use crate::{
    docker::{Docker, Mode, Policy},
    gateway::{self, Gateway},
    http::{Assets, Panel, Ports},
};
use futures_util::{SinkExt, StreamExt};
use reqwest::{Client, StatusCode};
use serde_json::{Value, json};
use std::{
    fs, io,
    path::{Path, PathBuf},
    process::Command,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    net::{TcpListener, TcpStream, UnixListener, UnixStream},
    time::timeout,
};
use tokio_tungstenite::{
    MaybeTlsStream, WebSocketStream, connect_async,
    tungstenite::{Message, client::IntoClientRequest},
};
use tokio_util::sync::CancellationToken;

const WS: &str = "/api/terminals/ws?protocol=3";
const SESSIONS: &str = "/api/terminals/sessions";
const WAIT: Duration = Duration::from_secs(8);
type Socket = WebSocketStream<MaybeTlsStream<TcpStream>>;

struct Fixture {
    root: PathBuf,
    panel: Panel,
    stop: CancellationToken,
    public: String,
    private: String,
    http: Client,
}

impl Fixture {
    async fn start() -> Self {
        Self::start_with_docker(None).await
    }

    async fn start_with_docker(docker: Option<Docker>) -> Self {
        let root = std::env::temp_dir().join(crate::random_id::uuid_v4().unwrap());
        fs::create_dir(&root).unwrap();
        let public = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let private = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let public_addr = public.local_addr().unwrap();
        let private_addr = private.local_addr().unwrap();
        let mut panel = Panel::open(
            &root,
            true,
            false,
            Assets::embedded(),
            Ports {
                frontend_port: public_addr.port(),
                backend_port: private_addr.port(),
            },
            "terminal-test".to_owned(),
        )
        .unwrap()
        .with_terminals();
        if let Some(docker) = docker {
            panel = panel.with_docker(docker);
        }
        let stop = CancellationToken::new();
        let gateway = Gateway::new(public_addr.port(), private_addr, stop.clone()).unwrap();
        tokio::spawn(gateway::serve(public, gateway.public(), stop.clone()));
        tokio::spawn(gateway::serve(
            private,
            panel.private_router(gateway),
            stop.clone(),
        ));
        Self {
            root,
            panel,
            stop,
            public: public_addr.to_string(),
            private: private_addr.to_string(),
            http: Client::builder().no_proxy().timeout(WAIT).build().unwrap(),
        }
    }

    fn origin(&self) -> String {
        format!("http://{}", self.public)
    }

    async fn login(&self) -> String {
        let response = self
            .http
            .post(format!("{}/api/auth/login", self.origin()))
            .header("origin", self.origin())
            .header("content-type", "application/json")
            .body(json!({ "username": "dev", "password": "dev-elysian" }).to_string())
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        response.headers()["set-cookie"]
            .to_str()
            .unwrap()
            .split(';')
            .next()
            .unwrap()
            .to_owned()
    }

    async fn list(&self, cookie: &str) -> Vec<Value> {
        let response = self
            .http
            .get(format!("{}{SESSIONS}", self.origin()))
            .header("cookie", cookie)
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.headers()["cache-control"], "no-store");
        let body: Value = serde_json::from_slice(&response.bytes().await.unwrap()).unwrap();
        body["sessions"].as_array().unwrap().clone()
    }

    async fn kill(&self, cookie: &str, id: &Value) -> StatusCode {
        self.http
            .post(format!("{}{SESSIONS}/kill", self.origin()))
            .header("cookie", cookie)
            .header("origin", self.origin())
            .header("content-type", "application/json")
            .body(json!({ "session": id }).to_string())
            .timeout(Duration::from_secs(16))
            .send()
            .await
            .unwrap()
            .status()
    }

    async fn socket(&self, address: &str, path: &str, cookie: &str) -> Socket {
        let mut request = format!("ws://{address}{path}")
            .into_client_request()
            .unwrap();
        request
            .headers_mut()
            .insert("origin", format!("http://{address}").parse().unwrap());
        request
            .headers_mut()
            .insert("cookie", cookie.parse().unwrap());
        timeout(WAIT, connect_async(request))
            .await
            .unwrap()
            .unwrap()
            .0
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        self.stop.cancel();
        let _ = fs::remove_dir_all(&self.root);
    }
}

async fn send(socket: &mut Socket, value: Value) {
    socket
        .send(Message::Text(value.to_string().into()))
        .await
        .unwrap();
}

async fn next(socket: &mut Socket, expected: &str) -> Message {
    timeout(WAIT, socket.next())
        .await
        .unwrap_or_else(|_| panic!("timed out waiting for {expected}"))
        .unwrap_or_else(|| panic!("socket ended while waiting for {expected}"))
        .unwrap_or_else(|error| panic!("socket failed while waiting for {expected}: {error}"))
}

async fn control(socket: &mut Socket, kind: &str) -> Value {
    loop {
        match next(socket, kind).await {
            Message::Text(text) => {
                let frame: Value = serde_json::from_str(&text).unwrap();
                if frame["type"] == kind {
                    return frame;
                }
            }
            Message::Binary(bytes) => {
                send(socket, json!({ "type": "ack", "bytes": bytes.len() })).await
            }
            other => panic!("expected {kind}: {other:?}"),
        }
    }
}

async fn has_output(socket: &mut Socket, needle: &[u8]) {
    let mut tail = Vec::new();
    loop {
        match next(socket, "terminal output").await {
            Message::Binary(bytes) => {
                send(socket, json!({ "type": "ack", "bytes": bytes.len() })).await;
                tail.extend_from_slice(&bytes);
                if tail.windows(needle.len()).any(|window| window == needle) {
                    return;
                }
                let discard = tail.len().saturating_sub(needle.len());
                tail.drain(..discard);
            }
            Message::Text(_) => {}
            other => panic!("expected terminal output: {other:?}"),
        }
    }
}

async fn closed(socket: &mut Socket, code: u16) {
    let expected = format!("close {code}");
    loop {
        match next(socket, &expected).await {
            Message::Close(Some(frame)) => {
                assert_eq!(u16::from(frame.code), code, "{}", frame.reason);
                // Tungstenite queues the close reply when it reads the frame.
                socket.flush().await.unwrap();
                return;
            }
            Message::Binary(_) | Message::Text(_) | Message::Ping(_) | Message::Pong(_) => {}
            other => panic!("expected close {code}: {other:?}"),
        }
    }
}

#[tokio::test]
async fn host_pty_survives_login_replacement_and_restores_input_by_claim() {
    let fixture = Fixture::start().await;
    let first = fixture.login().await;
    let mut old_version = fixture
        .socket(&fixture.public, "/api/terminals/ws?protocol=2", &first)
        .await;
    closed(&mut old_version, 1008).await;
    let rejected = fixture
        .http
        .get(format!("{}{WS}", fixture.origin()))
        .header("cookie", &first)
        .header("origin", "http://example.test")
        .send()
        .await
        .unwrap();
    assert_eq!(rejected.status(), StatusCode::FORBIDDEN);

    let mut host = fixture.socket(&fixture.public, WS, &first).await;
    send(&mut host, json!({ "type": "open" })).await;
    let ready = control(&mut host, "ready").await;
    assert_eq!(ready["protocol"], 3);
    assert_eq!(ready["session"]["kind"], "host");
    assert_eq!(
        (ready["cols"].as_u64(), ready["rows"].as_u64()),
        (Some(100), Some(30))
    );
    let id = &ready["session"]["id"];
    assert_eq!(fixture.list(&first).await[0]["own"], true);

    let mut peer = fixture.socket(&fixture.private, WS, &first).await;
    send(&mut peer, json!({ "type": "attach", "session": id })).await;
    assert_eq!(control(&mut peer, "attached").await["input"], false);
    send(
        &mut host,
        json!({ "type": "resize", "cols": 141, "rows": 73 }),
    )
    .await;
    let resized = control(&mut peer, "resized").await;
    assert_eq!(
        (resized["cols"].as_u64(), resized["rows"].as_u64()),
        (Some(141), Some(73))
    );
    host.send(Message::Binary(
        b"printf 'checked=%s|%s\n' \"$(stty size)\" \"$HISTFILE\"\n"
            .as_slice()
            .into(),
    ))
    .await
    .unwrap();
    has_output(&mut peer, b"checked=73 141|/dev/null").await;

    let second = fixture.login().await;
    closed(&mut host, 1008).await;
    closed(&mut peer, 1008).await;
    let list = fixture.list(&second).await;
    assert_eq!(list.len(), 1);
    assert_eq!(list[0]["own"], false);
    assert_eq!(list[0]["attached"], 0);

    let mut unknown = fixture.socket(&fixture.public, WS, &second).await;
    send(
        &mut unknown,
        json!({ "type": "attach", "session": id, "offset": 9_999_999 }),
    )
    .await;
    closed(&mut unknown, 1008).await;
    let mut restored = fixture.socket(&fixture.public, WS, &second).await;
    send(
        &mut restored,
        json!({ "type": "attach", "session": id, "offset": 0 }),
    )
    .await;
    let attached = control(&mut restored, "attached").await;
    assert_eq!(attached["input"], false);
    assert_eq!(attached["own"], false);
    has_output(&mut restored, b"checked=73 141|/dev/null").await;
    send(&mut restored, json!({ "type": "claim" })).await;
    assert_eq!(control(&mut restored, "control").await["input"], true);
    restored
        .send(Message::Binary(b"exit 37\n".as_slice().into()))
        .await
        .unwrap();
    assert_eq!(control(&mut restored, "exit").await["exitCode"], 37);
    closed(&mut restored, 1000).await;
    assert!(fixture.list(&second).await.is_empty());
    fixture.panel.close_terminals().await.unwrap();
}

#[tokio::test]
async fn host_pty_enforces_caps_and_isolates_kill_and_shutdown() {
    let fixture = Fixture::start().await;
    let cookie = fixture.login().await;
    let mut hosts = Vec::new();
    for _ in 0..5 {
        let mut socket = fixture.socket(&fixture.public, WS, &cookie).await;
        send(&mut socket, json!({ "type": "open" })).await;
        let ready = control(&mut socket, "ready").await;
        hosts.push((socket, ready["session"]["id"].clone()));
    }
    let mut excess = fixture.socket(&fixture.public, WS, &cookie).await;
    send(&mut excess, json!({ "type": "open" })).await;
    closed(&mut excess, 1008).await;
    let id = hosts[0].1.clone();
    let mut attached = Vec::new();
    for _ in 0..7 {
        let mut socket = fixture.socket(&fixture.public, WS, &cookie).await;
        send(&mut socket, json!({ "type": "attach", "session": id })).await;
        control(&mut socket, "attached").await;
        attached.push(socket);
    }
    let mut excess = fixture.socket(&fixture.public, WS, &cookie).await;
    send(&mut excess, json!({ "type": "attach", "session": id })).await;
    closed(&mut excess, 1008).await;
    assert_eq!(fixture.kill(&cookie, &id).await, StatusCode::OK);
    assert_eq!(fixture.kill(&cookie, &id).await, StatusCode::NOT_FOUND);
    closed(&mut hosts[0].0, 4004).await;
    for mut socket in attached {
        closed(&mut socket, 4004).await;
    }
    assert_eq!(fixture.list(&cookie).await.len(), 4);
    let (shutdown, ()) = tokio::join!(fixture.panel.close_terminals(), async {
        for (mut socket, _) in hosts.drain(1..) {
            closed(&mut socket, 4004).await;
        }
    });
    shutdown.unwrap();
    assert!(fixture.list(&cookie).await.is_empty());
}

#[tokio::test]
async fn unreadable_credentials_end_detached_host_sessions_and_close_attached_peers() {
    let fixture = Fixture::start().await;
    let cookie = fixture.login().await;
    let mut host = fixture.socket(&fixture.public, WS, &cookie).await;
    send(&mut host, json!({ "type": "open" })).await;
    let ready = control(&mut host, "ready").await;
    let id = &ready["session"]["id"];
    let mut detached = fixture.socket(&fixture.public, WS, &cookie).await;
    send(&mut detached, json!({ "type": "open" })).await;
    let detached_ready = control(&mut detached, "ready").await;
    drop(detached);

    let config = fixture.root.join("config");
    fs::create_dir_all(&config).unwrap();
    fs::write(config.join("panel-credentials.json"), "{").unwrap();
    closed(&mut host, 4004).await;
    assert!(fixture.list(&cookie).await.is_empty());
    fs::remove_file(config.join("panel-credentials.json")).unwrap();
    for id in [id, &detached_ready["session"]["id"]] {
        let mut attempt = fixture.socket(&fixture.public, WS, &cookie).await;
        send(&mut attempt, json!({ "type": "attach", "session": id })).await;
        closed(&mut attempt, 4004).await;
    }
    fixture.panel.close_terminals().await.unwrap();
}

struct TestContainer {
    name: String,
    id: String,
}

impl TestContainer {
    fn start() -> Self {
        let name = format!(
            "elysian-terminal-test-{}",
            crate::random_id::uuid_v4().unwrap()
        );
        let image = std::env::var("ELYSIAN_TEST_TERMINAL_IMAGE")
            .unwrap_or_else(|_| "golang:1.27.4-bookworm".to_owned());
        let output = Command::new("docker")
            .args([
                "run",
                "--detach",
                "--rm",
                "--pull=never",
                "--network=none",
                "--name",
                &name,
                "--entrypoint",
                "/bin/sleep",
                &image,
                "180",
            ])
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let fixture = Self {
            name,
            id: String::from_utf8(output.stdout).unwrap().trim().to_owned(),
        };
        assert_eq!(fixture.id.len(), 64);
        fixture
    }
}

impl Drop for TestContainer {
    fn drop(&mut self) {
        let _ = Command::new("docker")
            .args(["rm", "-f", &self.name])
            .output();
    }
}

struct EngineProxy {
    path: PathBuf,
    inspect_fails: Arc<AtomicBool>,
    task: tokio::task::JoinHandle<()>,
}

impl EngineProxy {
    fn start(engine: PathBuf) -> Self {
        let filename = format!("exec-{}.sock", crate::random_id::uuid_v4().unwrap());
        let path = std::env::temp_dir().join(filename);
        let listener = UnixListener::bind(&path).unwrap();
        let inspect_fails = Arc::new(AtomicBool::new(false));
        let inject = inspect_fails.clone();
        let task = tokio::spawn(async move {
            let mut peers = tokio::task::JoinSet::new();
            loop {
                tokio::select! {
                    _ = peers.join_next(), if !peers.is_empty() => {}
                    stream = listener.accept() => {
                        let Ok((stream, _)) = stream else { return; };
                        let engine = engine.clone();
                        let inject = inject.clone();
                        peers.spawn(async move { proxy_request(stream, &engine, &inject).await });
                    }
                }
            }
        });
        Self {
            path,
            inspect_fails,
            task,
        }
    }
}

impl Drop for EngineProxy {
    fn drop(&mut self) {
        self.task.abort();
        let _ = fs::remove_file(&self.path);
    }
}

async fn proxy_request(stream: UnixStream, engine: &Path, fault: &AtomicBool) -> io::Result<()> {
    let mut request = BufReader::new(stream);
    let mut start = String::new();
    request.read_line(&mut start).await?;
    if fault.load(Ordering::Relaxed)
        && start
            .strip_prefix("GET /v1.41/exec/")
            .is_some_and(|route| route.contains("/json HTTP/1."))
    {
        return request.get_mut().write_all(b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").await;
    }
    let mut upstream = UnixStream::connect(engine).await?;
    upstream.write_all(start.as_bytes()).await?;
    upstream.write_all(request.buffer()).await?;
    let mut downstream = request.into_inner();
    tokio::io::copy_bidirectional(&mut downstream, &mut upstream).await?;
    Ok(())
}

#[tokio::test]
#[ignore = "requires a real Docker Engine and an existing Linux fixture image"]
async fn docker_pty_reopens_on_shared_endpoint_and_reaps_original_exec() {
    let container = TestContainer::start();
    let socket = std::env::var_os("ELYSIAN_TEST_DOCKER_SOCKET")
        .map(PathBuf::from)
        .unwrap_or_else(|| "/var/run/docker.sock".into());
    let proxy = EngineProxy::start(socket);
    let docker = Docker::discover(
        Mode::Host,
        proxy.path.clone(),
        Policy {
            mount_root: "/srv".into(),
            reserved_ports: [22, 48100, 48101],
        },
    )
    .await;
    assert!(docker.service().is_some(), "{:?}", docker.unavailable());
    let fixture = Fixture::start_with_docker(Some(docker)).await;
    let cookie = fixture.login().await;
    let path = format!(
        "/api/docker/containers/{}/terminal?protocol=3",
        container.id
    );
    let mut original = fixture.socket(&fixture.public, &path, &cookie).await;
    send(&mut original, json!({ "type": "open" })).await;
    let ready = control(&mut original, "ready").await;
    assert_eq!(ready["session"]["kind"], "container");
    assert_eq!(ready["session"]["containerId"], container.id);
    let id = ready["session"]["id"].clone();

    let mut wrong_path = fixture.socket(&fixture.public, &path, &cookie).await;
    send(&mut wrong_path, json!({ "type": "attach", "session": id })).await;
    closed(&mut wrong_path, 1008).await;
    let mut peer = fixture.socket(&fixture.private, WS, &cookie).await;
    send(&mut peer, json!({ "type": "attach", "session": id })).await;
    let attached = control(&mut peer, "attached").await;
    assert_eq!(attached["session"]["kind"], "container");
    assert_eq!(attached["input"], false);
    send(
        &mut original,
        json!({ "type": "resize", "cols": 123, "rows": 55 }),
    )
    .await;
    let resized = control(&mut peer, "resized").await;
    assert_eq!(resized["cols"], 123);
    original
        .send(Message::Binary(
            b"printf 'docker=%s|%s\\n' \"$(stty size)\" \"$HISTFILE\"\n"
                .as_slice()
                .into(),
        ))
        .await
        .unwrap();
    has_output(&mut peer, b"docker=55 123|/dev/null").await;

    let second = fixture.login().await;
    closed(&mut original, 1008).await;
    closed(&mut peer, 1008).await;
    assert_eq!(fixture.list(&second).await[0]["own"], false);
    let mut restored = fixture.socket(&fixture.public, WS, &second).await;
    send(&mut restored, json!({ "type": "attach", "session": id })).await;
    assert_eq!(control(&mut restored, "attached").await["input"], false);
    send(&mut restored, json!({ "type": "claim" })).await;
    assert_eq!(control(&mut restored, "control").await["input"], true);
    restored
        .send(Message::Binary(b"exit 43\n".as_slice().into()))
        .await
        .unwrap();
    assert_eq!(control(&mut restored, "exit").await["exitCode"], 43);
    closed(&mut restored, 1000).await;

    let mut running = fixture.socket(&fixture.public, &path, &second).await;
    send(&mut running, json!({ "type": "open" })).await;
    let ready = control(&mut running, "ready").await;
    running
        .send(Message::Binary(
            b"printf 'long-running-%s\\n' ok; sleep 90\n"
                .as_slice()
                .into(),
        ))
        .await
        .unwrap();
    has_output(&mut running, b"long-running-ok").await;
    let (killed, ()) = tokio::join!(
        fixture.kill(&second, &ready["session"]["id"]),
        closed(&mut running, 4004),
    );
    assert_eq!(killed, StatusCode::OK);
    assert!(fixture.list(&second).await.is_empty());

    let mut unresolved = fixture.socket(&fixture.public, &path, &second).await;
    send(&mut unresolved, json!({ "type": "open" })).await;
    let ready = control(&mut unresolved, "ready").await;
    let pending = &ready["session"]["id"];
    proxy.inspect_fails.store(true, Ordering::Relaxed);
    let (killed, ()) = tokio::join!(
        fixture.kill(&second, pending),
        closed(&mut unresolved, 4004),
    );
    assert_eq!(killed, StatusCode::SERVICE_UNAVAILABLE);
    let mut attempt = fixture.socket(&fixture.public, WS, &second).await;
    send(
        &mut attempt,
        json!({ "type": "attach", "session": pending }),
    )
    .await;
    closed(&mut attempt, 4004).await;
    proxy.inspect_fails.store(false, Ordering::Relaxed);
    assert!(matches!(
        fixture.kill(&second, pending).await,
        StatusCode::OK | StatusCode::NOT_FOUND
    ));
    assert_eq!(fixture.kill(&second, pending).await, StatusCode::NOT_FOUND);

    let output = Command::new("docker")
        .args(["inspect", "--format", "{{.State.Running}}", &container.id])
        .output()
        .unwrap();
    assert!(output.status.success());
    assert_eq!(output.stdout, b"true\n");
    fixture.panel.close_terminals().await.unwrap();
}
