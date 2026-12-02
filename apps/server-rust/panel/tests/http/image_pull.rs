use super::{Fixture, call, get, post};
use axum::{
    Router,
    body::Body,
    http::{StatusCode, header},
};
use elysian_panel::{
    docker::{Docker, Mode, Policy},
    http::Entry,
    logs::Logs,
    maintenance::Maintenance,
};
use http_body_util::BodyExt;
use serde_json::{Value, json};
use std::{
    fs,
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::{UnixListener, UnixStream},
    sync::mpsc,
    task::{JoinHandle, JoinSet},
    time::timeout,
};
use tower::ServiceExt;

const STREAM: &str = "/api/docker/images/pull/stream";
const PULL: &str = "/api/docker/images/pull";
const COOKIE: &str = "elysian_session=web-id";
const LIMIT: Duration = Duration::from_secs(5);

#[tokio::test]
async fn streamed_image_pull_is_single_flight_and_confirmed_by_a_fresh_list() {
    let panel = Fixture::new();
    let mut engine = PullEngine::start();
    let router = engine.router(&panel).await;
    let input = json!({"name":"redis","tag":"7"});
    let response = router
        .clone()
        .oneshot(post(STREAM, input.clone(), COOKIE))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        response.headers()[header::CONTENT_TYPE],
        "application/x-ndjson; charset=utf-8"
    );
    assert_eq!(response.headers()["x-accel-buffering"], "no");
    assert_eq!(
        response.headers()[header::CACHE_CONTROL],
        "no-cache, no-transform"
    );
    let mut body = response.into_body();
    assert_eq!(
        frame(&mut body).await["progress"]["message"],
        "正在检查本地镜像"
    );
    assert_eq!(
        frame(&mut body).await["progress"]["message"],
        "正在等待 Docker 返回镜像拉取进度"
    );
    let mut stream = engine.take().await;
    stream
        .chunk(b"{\"status\":\"Pulling from redis\",\"id\":\"7\"}\n{\"status\":\"Downloa")
        .await;
    stream
        .chunk(b"ding\",\"id\":\"layer\",\"progressDetail\":{\"current\":2,\"total\":10}}\n")
        .await;
    assert_eq!(
        frame(&mut body).await,
        json!({"type":"progress","progress":{"phase":"preparing"}})
    );
    assert_eq!(
        frame(&mut body).await,
        json!({"type":"progress","progress":{"phase":"downloading","layerId":"layer","currentBytes":2.,"totalBytes":10.}})
    );
    let (status, _, bytes) = call(&router, post(PULL, input.clone(), COOKIE)).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(
        serde_json::from_slice::<Value>(&bytes).unwrap()["error"],
        "已有镜像正在拉取"
    );
    stream.chunk(concat!(
        "{\"status\":\"Downloading\",\"id\":\"layer\",\"progressDetail\":{\"current\":2,\"total\":10}}\n",
        "{\"status\":\"Extracting\",\"id\":\"layer\",\"progressDetail\":{\"current\":20,\"total\":10}}\n",
        "{\"status\":\"Pull complete\",\"id\":\"layer\"}",
    ).as_bytes()).await;
    engine.present.store(true, Ordering::Release);
    stream.finish().await;
    assert_eq!(
        frame(&mut body).await,
        json!({"type":"progress","progress":{"phase":"extracting","layerId":"layer","currentBytes":10.,"totalBytes":10.}})
    );
    assert_eq!(frame(&mut body).await["progress"]["phase"], "finalizing");
    assert_eq!(
        frame(&mut body).await["progress"]["message"],
        "正在核对本地镜像"
    );
    let result = frame(&mut body).await;
    assert_eq!(result["type"], "result");
    assert_eq!(result["image"]["id"], "img");
    assert_eq!(result["image"]["tag"], "7");
    assert!(timeout(LIMIT, body.frame()).await.unwrap().is_none());

    let (status, _, bytes) = call(&router, get("/api/logs/operation?limit=20", COOKIE)).await;
    assert_eq!(status, StatusCode::OK);
    let audit: Value = serde_json::from_slice(&bytes).unwrap();
    let audit = audit.to_string();
    assert!(audit.contains("发起镜像拉取"));
    assert!(audit.contains("redis:7"));
    assert!(audit.contains("拉取镜像"));
}

#[tokio::test]
async fn dropped_pull_cancels_engine_and_releases_the_maintenance_permit() {
    let panel = Fixture::new();
    let mut engine = PullEngine::start();
    let router = engine.router(&panel).await;
    let input = json!({"name":"redis","tag":"7"});
    let response = router
        .clone()
        .oneshot(post(STREAM, input.clone(), COOKIE))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let mut body = response.into_body();
    assert_eq!(frame(&mut body).await["type"], "progress");
    assert_eq!(frame(&mut body).await["type"], "progress");
    let stream = engine.take().await;
    let path = panel.0.join("state/panel-maintenance/operations.lock");
    let open = || {
        fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&path)
            .unwrap()
    };
    use nix::fcntl::{Flock, FlockArg};
    assert!(Flock::lock(open(), FlockArg::LockExclusiveNonblock).is_err());
    drop(body);
    stream.wait_closed().await;
    let exclusive = timeout(LIMIT, async {
        loop {
            if let Ok(lock) = Flock::lock(open(), FlockArg::LockExclusiveNonblock) {
                break lock;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    drop(exclusive);

    let response = router
        .clone()
        .oneshot(post(STREAM, input, COOKIE))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let mut body = response.into_body();
    assert_eq!(frame(&mut body).await["type"], "progress");
    assert_eq!(frame(&mut body).await["type"], "progress");
    let mut stream = engine.take().await;
    stream
        .chunk(b"{\"errorDetail\":{\"message\":\"manifest unknown\"}}\n")
        .await;
    assert_eq!(
        frame(&mut body).await,
        json!({"type":"error","error":"manifest unknown"})
    );
    stream.wait_closed().await;
    assert!(timeout(LIMIT, body.frame()).await.unwrap().is_none());

    let invalid = router
        .clone()
        .oneshot(post(
            STREAM,
            json!({"auth":"fixture-private-field"}),
            COOKIE,
        ))
        .await
        .unwrap();
    assert_eq!(invalid.status(), 200);
    assert_eq!(
        frame(&mut invalid.into_body()).await,
        json!({"type":"error","error":"不支持私有仓库认证"})
    );
    let mut request = post(STREAM, json!({}), COOKIE);
    request.headers_mut().remove(header::CONTENT_TYPE);
    assert_eq!(
        call(&router, request).await.0,
        StatusCode::UNSUPPORTED_MEDIA_TYPE
    );
    let mut request = post(STREAM, json!({}), COOKIE);
    request
        .headers_mut()
        .insert(header::ORIGIN, "http://not-same.test".parse().unwrap());
    assert_eq!(call(&router, request).await.0, StatusCode::FORBIDDEN);
    assert_eq!(
        call(&router, post(STREAM, json!({}), "")).await.0,
        StatusCode::UNAUTHORIZED
    );
}

async fn frame(body: &mut Body) -> Value {
    let bytes = timeout(LIMIT, body.frame())
        .await
        .unwrap()
        .unwrap()
        .unwrap()
        .into_data()
        .unwrap();
    assert_eq!(bytes.last(), Some(&b'\n'));
    serde_json::from_slice(&bytes).unwrap()
}

struct PullEngine {
    path: PathBuf,
    task: JoinHandle<()>,
    present: Arc<AtomicBool>,
    pulls: mpsc::Receiver<UnixStream>,
}

impl PullEngine {
    fn start() -> Self {
        let mut random = [0u8; 16];
        getrandom::fill(&mut random).unwrap();
        let path = PathBuf::from(format!(
            "/tmp/ely-img-{:032x}.sock",
            u128::from_be_bytes(random)
        ));
        let socket = UnixListener::bind(&path).unwrap();
        let present = Arc::new(AtomicBool::new(false));
        let (sender, pulls) = mpsc::channel(4);
        let task = tokio::spawn({
            let present = present.clone();
            async move {
                let mut tasks = JoinSet::new();
                loop {
                    tokio::select! {
                        Some(result) = tasks.join_next(), if !tasks.is_empty() => result.unwrap(),
                        next = socket.accept() => { tasks.spawn(handle(next.unwrap().0, present.clone(), sender.clone())); }
                    }
                }
            }
        });
        Self {
            path,
            task,
            present,
            pulls,
        }
    }

    async fn router(&self, panel: &Fixture) -> Router {
        let docker = Docker::discover(
            Mode::Host,
            self.path.clone(),
            Policy {
                mount_root: "/srv".into(),
                reserved_ports: [22, 48100, 48101],
            },
        )
        .await;
        panel
            .signed_panel()
            .with_docker(docker)
            .with_maintenance(Maintenance::new(&panel.0))
            .with_logs(Logs::open(&panel.0))
            .router(Entry::Public)
    }

    async fn take(&mut self) -> EngineStream {
        let socket = timeout(LIMIT, self.pulls.recv()).await.unwrap().unwrap();
        EngineStream(socket)
    }
}

impl Drop for PullEngine {
    fn drop(&mut self) {
        self.task.abort();
        let _ = fs::remove_file(&self.path);
    }
}

struct EngineStream(UnixStream);

impl EngineStream {
    async fn chunk(&mut self, bytes: &[u8]) {
        self.0
            .write_all(format!("{:x}\r\n", bytes.len()).as_bytes())
            .await
            .unwrap();
        self.0.write_all(bytes).await.unwrap();
        self.0.write_all(b"\r\n").await.unwrap();
    }

    async fn finish(mut self) {
        self.0.write_all(b"0\r\n\r\n").await.unwrap();
    }

    async fn wait_closed(mut self) {
        let mut extra = [0; 1];
        assert_eq!(
            timeout(LIMIT, self.0.read(&mut extra))
                .await
                .unwrap()
                .unwrap(),
            0
        );
    }
}

async fn handle(socket: UnixStream, present: Arc<AtomicBool>, sender: mpsc::Sender<UnixStream>) {
    let mut socket = BufReader::new(socket);
    let mut first = String::new();
    if socket.read_line(&mut first).await.unwrap() == 0 {
        return;
    }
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
    let mut socket = socket.into_inner();
    let body = match first.trim_end() {
        "GET /v1.41/version HTTP/1.1" => r#"{"ApiVersion":"1.52"}"#,
        "GET /v1.41/containers/json?all=1 HTTP/1.1" => "[]",
        "GET /v1.41/images/json HTTP/1.1" if present.load(Ordering::Acquire) => r#"[{"Id":"img"}]"#,
        "GET /v1.41/images/json HTTP/1.1" => "[]",
        "GET /v1.41/images/img/json HTTP/1.1" => r#"{"Id":"img","Size":10,"RepoTags":["redis:7"]}"#,
        "POST /v1.41/images/create?fromImage=redis%3A7 HTTP/1.1" => {
            socket
                .write_all(b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n")
                .await
                .unwrap();
            sender.send(socket).await.unwrap();
            return;
        }
        other => panic!("unexpected Engine request: {other}"),
    };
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
