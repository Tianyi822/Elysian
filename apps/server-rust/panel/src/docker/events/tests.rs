use super::*;
use crate::{
    auth::Auth,
    docker::{Docker, Mode, Policy},
    gateway::{self, Gateway},
    http::{Assets, Panel, Ports},
};
use serde_json::{Value, json};
use std::{
    fs,
    path::PathBuf,
    sync::atomic::{AtomicUsize, Ordering},
};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::{TcpListener, UnixListener, UnixStream},
    sync::broadcast,
    task::{JoinHandle, JoinSet},
    time::{sleep, timeout},
};

const LIMIT: Duration = Duration::from_secs(6);

#[test]
fn replay_bounds_and_sample_cursor_match_go() {
    let boot = "boot";
    let mut hub = Hub::default();
    hub.emit(boot, "container/resync", &Empty {});
    hub.emit(boot, "container/sample", &Empty {});
    for index in 0..REPLAY_SIZE {
        hub.emit(boot, "container/updated", &index);
    }
    let (send, mut receive) = mpsc::channel(QUEUE_SIZE);
    let publisher = Publisher {
        send,
        done: CancellationToken::new(),
    };
    assert_eq!(hub.recent.len(), REPLAY_SIZE);
    hub.replay(boot, "boot.2", &publisher);
    assert_eq!(receive.len(), REPLAY_SIZE + 1);
    assert!(
        receive
            .try_recv()
            .unwrap()
            .starts_with(b"event: container/sample\nid: boot.2\n")
    );
    assert!(
        receive
            .try_recv()
            .unwrap()
            .starts_with(b"event: container/updated\nid: boot.3\n")
    );
    while receive.try_recv().is_ok() {}

    hub.emit(boot, "container/updated", &Empty {});
    hub.replay(boot, "boot.2", &publisher);
    assert_eq!(receive.len(), 1);
    assert!(
        receive
            .try_recv()
            .unwrap()
            .starts_with(b"event: container/resync\n")
    );
    hub.replay(boot, "old-boot.8", &publisher);
    assert!(
        receive
            .try_recv()
            .unwrap()
            .starts_with(b"event: container/resync\n")
    );
    assert!(
        receive
            .try_recv()
            .unwrap()
            .starts_with(b"event: container/sample\nid: boot.2\n")
    );

    for _ in 0..QUEUE_SIZE {
        publisher.push(LIVE);
    }
    assert!(!publisher.done.is_cancelled());
    publisher.push(CONNECTING);
    assert!(publisher.done.is_cancelled());
}

#[tokio::test]
async fn docker_sse_uses_the_public_gateway_and_recovers_its_engine_stream() {
    let engine = Fixture::start();
    let root = &engine.root;
    let session = Auth::open(root, true, false)
        .unwrap()
        .login("dev".into(), "dev-elysian".into(), "web".into())
        .unwrap()
        .unwrap();
    let cookie = format!("elysian_session={}", session.id);
    let docker = Docker::discover(
        Mode::Host,
        root.join("docker.sock"),
        Policy {
            mount_root: "/srv".into(),
            reserved_ports: [22, 48100, 48101],
        },
    )
    .await;
    let front = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let back = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let public = front.local_addr().unwrap();
    let private = back.local_addr().unwrap();
    let stop = CancellationToken::new();
    let gateway = Gateway::new(public.port(), private, stop.clone()).unwrap();
    let panel = Panel::open(
        root,
        true,
        false,
        Assets::new(&[]),
        Ports {
            frontend_port: public.port(),
            backend_port: private.port(),
        },
        "sse-test".into(),
    )
    .unwrap()
    .with_docker(docker.clone());
    let front = tokio::spawn(gateway::serve(front, gateway.public(), stop.clone()));
    let back = tokio::spawn(gateway::serve(
        back,
        panel.private_router(gateway.clone()),
        stop.clone(),
    ));
    let client = reqwest::Client::builder().no_proxy().build().unwrap();
    let url = format!("http://{public}/api/docker/events");
    let subscribe = |cursor: Option<&str>| {
        let request = client.get(&url).header("cookie", &cookie);
        let request = if let Some(cursor) = cursor {
            request.header("last-event-id", cursor)
        } else {
            request
        };
        timeout(LIMIT, request.send())
    };
    let denied = timeout(LIMIT, client.get(&url).send())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(denied.status(), 401);
    assert_eq!(engine.opened.load(Ordering::Acquire), 0);

    let response = subscribe(None).await.unwrap().unwrap();
    assert_eq!(response.status(), 200);
    assert_eq!(
        response.headers()["content-type"],
        "text/event-stream; charset=utf-8"
    );
    assert_eq!(
        response.headers()["cache-control"],
        "no-cache, no-transform"
    );
    let mut stream = Sse::new(response);
    assert_eq!(stream.frame().await, "retry: 3000\n\n");
    assert_eq!(stream.frame().await, ": status connecting\n\n");
    let first = envelope(&stream.frame().await, "container/resync");
    assert_eq!(first["payload"], json!({}));
    assert_eq!(stream.frame().await, ": status live\n\n");
    let sample = envelope(&stream.frame().await, "container/sample");
    assert_eq!(
        sample["payload"],
        json!({"samples":[{"containerId":"abc","cpuPercent":30.,"memMb":8.}]})
    );
    let (boot, sequence) = first["id"].as_str().unwrap().rsplit_once('.').unwrap();
    assert_eq!(sequence, "1");
    assert_eq!(boot.len(), 36);
    assert!(sample["id"].as_str().unwrap().starts_with(boot));
    engine.wait(&engine.opened, 1).await;

    // One Engine event spans two HTTP chunks and ends with CRLF.
    engine.send(EngineFrame::Chunk(b"{\"Type\":\"contai"));
    engine.send(EngineFrame::Chunk(
        b"ner\",\"Action\":\"create\",\"id\":\"abc\"}\r\n",
    ));
    let created = stream.event("container/created").await;
    assert_eq!(created["payload"]["container"]["name"], "fixture");
    assert_eq!(created["payload"]["container"]["id"], "abc");
    engine.send(EngineFrame::Chunk(
        concat!(
            "{\"Type\":\"container\",\"Action\":\"pause\",\"id\":\"abc\"}\n",
            "{\"Type\":\"container\",\"Action\":\"start\",\"id\":\"abc\"}\n",
        )
        .as_bytes(),
    ));
    let updated = stream.event("container/updated").await;
    assert_eq!(engine.inspects.load(Ordering::Acquire), 2);
    assert_eq!(
        updated["payload"],
        json!({"containerId":"abc","status":"running","startedAt":"2026-10-02T06:00:00Z"})
    );
    engine.send(EngineFrame::Chunk(
        b"{\"Type\":\"container\",\"Action\":\"destroy\",\"id\":\"sha256:abc\"}\n",
    ));
    let removed = stream.event("container/removed").await;
    assert_eq!(removed["payload"], json!({"containerId":"abc"}));

    let mut replay = Sse::new(subscribe(updated["id"].as_str()).await.unwrap().unwrap());
    assert_eq!(replay.frame().await, "retry: 3000\n\n");
    assert_eq!(
        envelope(&replay.frame().await, "container/removed"),
        removed
    );
    let mut remaining = Vec::new();
    for _ in 0..6 {
        let response = subscribe(None).await.unwrap().unwrap();
        assert_eq!(response.status(), 200);
        remaining.push(response);
    }
    let limit = subscribe(None).await.unwrap().unwrap();
    assert_eq!(limit.status(), 503);
    let limit: Value = serde_json::from_slice(&limit.bytes().await.unwrap()).unwrap();
    assert_eq!(limit["error"], "实时连接数已达上限");
    drop(replay);
    drop(remaining);

    engine.send(EngineFrame::Chunk(
        concat!(
            "invalid\n{\"Type\":\"image\",\"Action\":\"pull\"}\n",
            "{\"Type\":\"image\",\"Action\":\"tag\"}\n",
        )
        .as_bytes(),
    ));
    assert_eq!(stream.event("container/resync").await["payload"], json!({}));
    engine.mode.store(1, Ordering::Release);
    let sample = stream.event("container/sample").await;
    assert_eq!(
        sample["payload"],
        json!({"samples":[{"containerId":"abc","cpuPercent":30.,"memMb":9.}]})
    );

    engine.send(EngineFrame::End);
    assert_eq!(stream.frame().await, ": status connecting\n\n");
    assert_eq!(stream.event("container/resync").await["payload"], json!({}));
    assert_eq!(stream.frame().await, ": status live\n\n");
    engine.wait(&engine.opened, 2).await;

    engine.mode.store(2, Ordering::Release);
    assert_eq!(
        stream.event("container/sample").await["payload"],
        json!({"samples":[]})
    );
    engine.mode.store(1, Ordering::Release);
    assert_eq!(
        stream.event("container/sample").await["payload"],
        json!({"samples":[{"containerId":"abc","memMb":9.}]})
    );
    drop(stream);
    engine.wait(&engine.closed, 1).await;

    // A stale boot gets a new baseline, and shutdown closes an open subscription and socket.
    let mut restarted = Sse::new(subscribe(Some("old-boot.7")).await.unwrap().unwrap());
    assert_eq!(restarted.frame().await, "retry: 3000\n\n");
    assert_eq!(
        envelope(&restarted.frame().await, "container/resync")["payload"],
        json!({})
    );
    engine.wait(&engine.opened, 3).await;
    timeout(LIMIT, docker.close()).await.unwrap();
    engine.wait(&engine.closed, 2).await;
    timeout(LIMIT, async {
        while restarted.response.chunk().await.unwrap().is_some() {}
    })
    .await
    .unwrap();
    stop.cancel();
    timeout(LIMIT, async {
        front.await.unwrap().unwrap();
        back.await.unwrap().unwrap();
        gateway.finish().await;
    })
    .await
    .unwrap();
}

struct Sse {
    response: reqwest::Response,
    buffer: Vec<u8>,
}

impl Sse {
    fn new(response: reqwest::Response) -> Self {
        assert_eq!(response.status(), 200);
        Self {
            response,
            buffer: Vec::new(),
        }
    }

    async fn frame(&mut self) -> String {
        timeout(LIMIT, async {
            loop {
                if let Some(end) = self.buffer.windows(2).position(|pair| pair == b"\n\n") {
                    return String::from_utf8(self.buffer.drain(..end + 2).collect()).unwrap();
                }
                let chunk = self.response.chunk().await.unwrap().expect("SSE ended");
                self.buffer.extend_from_slice(&chunk);
            }
        })
        .await
        .expect("SSE frame timeout")
    }

    async fn event(&mut self, name: &str) -> Value {
        let prefix = format!("event: {name}\n");
        timeout(LIMIT, async {
            loop {
                let frame = self.frame().await;
                if frame.starts_with(&prefix) {
                    return envelope(&frame, name);
                }
            }
        })
        .await
        .unwrap_or_else(|_| panic!("missing SSE event {name}"))
    }
}

fn envelope(frame: &str, name: &str) -> Value {
    let mut lines = frame.lines();
    assert_eq!(lines.next().unwrap().strip_prefix("event: ").unwrap(), name);
    let id = lines.next().unwrap().strip_prefix("id: ").unwrap();
    let event: Value =
        serde_json::from_str(lines.next().unwrap().strip_prefix("data: ").unwrap()).unwrap();
    assert_eq!(event["id"], id);
    assert_eq!(event["name"], name);
    assert_eq!(event["at"].as_str().unwrap().len(), 24);
    event
}

#[derive(Clone, Copy, Debug)]
enum EngineFrame {
    Chunk(&'static [u8]),
    End,
}

struct Fixture {
    root: PathBuf,
    task: JoinHandle<()>,
    sender: broadcast::Sender<EngineFrame>,
    opened: Arc<AtomicUsize>,
    closed: Arc<AtomicUsize>,
    mode: Arc<AtomicUsize>,
    inspects: Arc<AtomicUsize>,
}

impl Fixture {
    fn start() -> Self {
        let root =
            std::env::temp_dir().join(format!("ely-sse-{}", crate::random_id::uuid_v4().unwrap()));
        fs::create_dir_all(root.join("state")).unwrap();
        let listener = UnixListener::bind(root.join("docker.sock")).unwrap_or_else(|error| {
            let _ = fs::remove_dir_all(&root);
            panic!("bind Docker events test socket: {error}");
        });
        let (sender, _) = broadcast::channel(16);
        let opened = Arc::new(AtomicUsize::new(0));
        let closed = Arc::new(AtomicUsize::new(0));
        let mode = Arc::new(AtomicUsize::new(0));
        let inspects = Arc::new(AtomicUsize::new(0));
        let task = tokio::spawn({
            let sender = sender.clone();
            let opened = opened.clone();
            let closed = closed.clone();
            let mode = mode.clone();
            let inspects = inspects.clone();
            async move {
                let mut requests = JoinSet::new();
                loop {
                    tokio::select! {
                        Some(result) = requests.join_next(), if !requests.is_empty() => result.unwrap(),
                        accepted = listener.accept() => {
                            let (socket, _) = accepted.unwrap();
                            requests.spawn(handle(socket, sender.clone(), opened.clone(), closed.clone(), mode.clone(), inspects.clone()));
                        }
                    }
                }
            }
        });
        Self {
            root,
            task,
            sender,
            opened,
            closed,
            mode,
            inspects,
        }
    }
    fn send(&self, frame: EngineFrame) {
        self.sender.send(frame).unwrap();
    }
    async fn wait(&self, count: &AtomicUsize, expected: usize) {
        timeout(LIMIT, async {
            while count.load(Ordering::Acquire) < expected {
                sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        self.task.abort();
        fs::remove_dir_all(&self.root).unwrap();
    }
}

async fn handle(
    socket: UnixStream,
    sender: broadcast::Sender<EngineFrame>,
    opened: Arc<AtomicUsize>,
    closed: Arc<AtomicUsize>,
    mode: Arc<AtomicUsize>,
    inspects: Arc<AtomicUsize>,
) {
    let mut socket = BufReader::new(socket);
    let mut request = String::new();
    socket.read_line(&mut request).await.unwrap();
    let mut line = String::new();
    loop {
        line.clear();
        if socket.read_line(&mut line).await.unwrap() == 0 {
            return;
        }
        if line == "\r\n" {
            break;
        }
    }
    let socket = socket.get_mut();
    let path = request.split_whitespace().nth(1).unwrap();
    let body = match path {
        "/v1.41/events?filters=%7B%22type%22%3A%5B%22container%22%2C%22image%22%5D%7D" => {
            let mut feed = sender.subscribe();
            socket.write_all(b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n").await.unwrap();
            opened.fetch_add(1, Ordering::Release);
            let mut unused = [0; 1];
            loop {
                tokio::select! {
                    read = socket.read(&mut unused) => {
                        assert_eq!(read.unwrap(), 0);
                        closed.fetch_add(1, Ordering::Release);
                        break;
                    }
                    frame = feed.recv() => match frame.unwrap() {
                        EngineFrame::End => {
                            socket.write_all(b"0\r\n\r\n").await.unwrap();
                            break;
                        }
                        EngineFrame::Chunk(bytes) => {
                            socket.write_all(format!("{:x}\r\n", bytes.len()).as_bytes()).await.unwrap();
                            socket.write_all(bytes).await.unwrap();
                            socket.write_all(b"\r\n").await.unwrap();
                        }
                    }
                }
            }
            return;
        }
        "/v1.41/version" => json!({"ApiVersion":"1.52"}),
        "/v1.41/containers/json?all=1" => json!([{"Id":"abc","State":if mode.load(Ordering::Acquire) == 2 {"exited"} else {"running"}}]),
        "/v1.41/containers/abc/json" => {
            inspects.fetch_add(1, Ordering::Release);
            json!({"Id":"abc","Name":"/fixture","Created":"2026-10-02T06:00:00Z","Image":"sha256:image",
                "State":{"Status":"running","StartedAt":"2026-10-02T06:00:00Z"},"Config":{},"HostConfig":{},"Mounts":[]})
        }
        "/v1.41/containers/abc/stats?stream=0" if mode.load(Ordering::Acquire) == 0 => json!({
            "cpu_stats":{"cpu_usage":{"total_usage":25},"system_cpu_usage":200,"online_cpus":2},
            "precpu_stats":{"cpu_usage":{"total_usage":10},"system_cpu_usage":100},
            "memory_stats":{"usage":10485760,"stats":{"inactive_file":2097152}}
        }),
        "/v1.41/containers/abc/stats?stream=0" => json!({
            "cpu_stats":{"cpu_usage":{"total_usage":25},"system_cpu_usage":200,"online_cpus":2},
            "memory_stats":{"usage":9437184}
        }),
        _ => panic!("unexpected Engine request: {path}"),
    }.to_string();
    let _ = socket
        .write_all(
            format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            )
            .as_bytes(),
        )
        .await;
}
