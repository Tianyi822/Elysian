use super::*;
use std::sync::atomic::{AtomicUsize, Ordering};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    net::UnixListener,
    sync::Notify,
    time::timeout,
};
use tokio_util::task::AbortOnDropHandle;

const DIGEST: &str = "sha256:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

struct DockerFixture {
    image: String,
    inspections: AtomicUsize,
    pull_started: Notify,
}

impl DockerFixture {
    async fn serve(self: Arc<Self>, listener: UnixListener) {
        loop {
            let (socket, _) = listener.accept().await.unwrap();
            let mut io = BufReader::new(socket);
            let mut line = String::new();
            io.read_line(&mut line).await.unwrap();
            let path = line.split_whitespace().nth(1).unwrap().to_owned();
            loop {
                line.clear();
                if io.read_line(&mut line).await.unwrap() == 0 || line == "\r\n" {
                    break;
                }
            }
            let (status, value) = if path == "/v1.41/info" {
                (200, json!({"OSType":"linux","Architecture":"aarch64"}))
            } else if path.starts_with("/v1.41/images/") && path.ends_with("/json") {
                self.inspections.fetch_add(1, Ordering::Relaxed);
                (404, Value::Null)
            } else if path.starts_with("/v1.41/distribution/") {
                (
                    200,
                    json!({"Descriptor":{"digest":DIGEST},"Platforms":[{"os":"linux","architecture":"arm64"}]}),
                )
            } else if path.starts_with("/v1.41/images/create?") {
                let query = path.split_once('?').unwrap().1;
                let pairs: std::collections::BTreeMap<_, _> =
                    form_urlencoded::parse(query.as_bytes()).collect();
                assert_eq!(pairs["fromImage"], self.image);
                assert_eq!(pairs["platform"], "linux/arm64");
                self.pull_started.notify_one();
                // The image pull may already be running after transport loss.
                drop(io);
                continue;
            } else {
                panic!("unexpected Docker request: {path}");
            };
            let body = value.to_string();
            let headers = format!(
                "HTTP/1.1 {status} fixture\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            io.get_mut().write_all(headers.as_bytes()).await.unwrap();
            io.get_mut().write_all(body.as_bytes()).await.unwrap();
        }
    }
}

async fn request(agent: &Agent, method: Method, path: &str, body: Value) -> (StatusCode, Value) {
    let req = axum::http::Request::builder()
        .method(method)
        .uri(path)
        .header("host", "127.0.0.1:48100")
        .header("origin", "http://127.0.0.1:48100")
        .header("content-type", "application/json")
        .body(Body::from(body.to_string()))
        .unwrap();
    let response = super::super::super::route(
        agent.clone(),
        req,
        path,
        crate::http::Ingress {
            entry: crate::http::Entry::Public,
            frontend_port: 48100,
        },
        None,
    )
    .await;
    let status = response.status();
    let bytes = to_bytes(response.into_body(), 65536).await.unwrap();
    (status, serde_json::from_slice(&bytes).unwrap())
}

#[tokio::test]
async fn stdio_approval_replays_and_preserves_an_unconfirmed_pull() {
    let uuid = crate::random_id::uuid_v4().unwrap();
    let scratch = Scratch(std::env::temp_dir().join(&uuid[..12]));
    fs::create_dir(&scratch.0).unwrap();
    let socket = scratch.0.join("d.sock");
    let listener = UnixListener::bind(&socket).unwrap();
    let docker = Arc::new(DockerFixture {
        image: format!("example.test/tools@{DIGEST}"),
        inspections: AtomicUsize::new(0),
        pull_started: Notify::new(),
    });
    let _daemon = AbortOnDropHandle::new(tokio::spawn(docker.clone().serve(listener)));
    let mcp = Arc::new(mcp::Store::open(&scratch.0.join("mcp.json")).unwrap());
    let network = json!([{"scheme":"https","host":"registry.example.com","port":443}]);
    let cidrs = json!(["10.1.0.0/16"]);
    let server = mcp.create(serde_json::from_value(json!({
        "name":"approval fixture", "transport":"stdio", "active":true, "revoked":false,
        "stdio":{"image":docker.image,"command":["fixture"],"environment":{"SECRET":"private"},
            "requestedAccess":{"network":network,"privateCidrs":cidrs}}
    })).unwrap()).unwrap();
    let store = Arc::new(SqliteStore::open(&scratch.0.join("harness.sqlite")).unwrap());
    let pool = BatchPool::open(
        store.clone(),
        Arc::new(NoTools),
        elysian_agent_worker::process::Options {
            path: scratch.0.join("unused"),
            args: vec![],
            handshake_timeout: Duration::from_secs(1),
        },
        Default::default(),
        Arc::new(|| Box::pin(async { Ok(Box::new(()) as DispatchPermit) })),
    )
    .unwrap();
    let agent = Agent {
        batch: Some(pool.service()),
        mcp: Some(mcp),
        mcp_engine: Some(
            elysian_execution::engine::Engine::new(socket, scratch.0.join("unused")).unwrap(),
        ),
        ..Agent::default()
    };
    let path = format!("/mcp-servers/{}/probe-request", server.id);
    let input = json!({"revision":1,"requestId":"probe-attempt"});
    let (status, waiting) = request(&agent, Method::POST, &path, input.clone()).await;
    assert_eq!(status, StatusCode::OK, "{waiting}");
    assert_eq!(waiting["state"], "waiting");
    assert_eq!(waiting["environment"]["profile"]["image"], docker.image);
    assert_eq!(waiting["environment"]["profile"]["timeoutSeconds"], 60);
    assert_eq!(waiting["digest"], waiting["access"]["scopeKey"]);
    assert_eq!(waiting["access"]["network"], network);
    assert_eq!(waiting["access"]["privateCidrs"], cidrs);
    assert!(!waiting.to_string().contains("private\""));
    let (status, replay) = request(&agent, Method::POST, &path, input).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(replay, waiting);
    assert_eq!(docker.inspections.load(Ordering::Relaxed), 1);

    let read = format!("/mcp-probe-requests/{}", waiting["id"].as_str().unwrap());
    let decision_path = format!("{read}/decision");
    let decision = json!({"requestId":"approve","expectedVersion":1,"expectedDigest":waiting["digest"],"decision":"allow-once"});
    let mut stale = decision.clone();
    stale["expectedDigest"] = json!("stale");
    let (status, rejected) = request(&agent, Method::POST, &decision_path, stale).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(rejected["code"], "probe-request-changed");

    let (first, second) = tokio::join!(
        request(&agent, Method::POST, &decision_path, decision.clone()),
        request(&agent, Method::POST, &decision_path, decision.clone())
    );
    assert!(first.0 == StatusCode::ACCEPTED || second.0 == StatusCode::ACCEPTED);
    for (status, body) in [&first, &second] {
        assert!(
            matches!(*status, StatusCode::ACCEPTED | StatusCode::OK),
            "{body}"
        );
    }
    assert_eq!(first.1["decisionRequestId"], second.1["decisionRequestId"]);
    timeout(Duration::from_secs(5), docker.pull_started.notified())
        .await
        .unwrap();
    timeout(Duration::from_secs(5), async {
        loop {
            let (status, settled) = request(&agent, Method::GET, &read, Value::Null).await;
            assert_eq!(status, StatusCode::OK);
            if settled["state"] == "unknown" {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(docker.inspections.load(Ordering::Relaxed), 2);
    let (status, replay) = request(&agent, Method::POST, &decision_path, decision).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(replay["state"], "unknown");

    let (status, next) = request(
        &agent,
        Method::POST,
        &path,
        json!({"revision":1,"requestId":"next-probe"}),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let next_path = format!(
        "/mcp-probe-requests/{}/decision",
        next["id"].as_str().unwrap()
    );
    let mut decision = json!({"requestId":"decide-next","expectedVersion":1,"expectedDigest":next["digest"],"decision":"allow-once"});
    let (status, busy) = request(&agent, Method::POST, &next_path, decision.clone()).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(busy["code"], "resource-busy");
    decision["decision"] = json!("deny");
    let (status, denied) = request(&agent, Method::POST, &next_path, decision).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(denied["state"], "denied");
    pool.close().await.unwrap();
}
