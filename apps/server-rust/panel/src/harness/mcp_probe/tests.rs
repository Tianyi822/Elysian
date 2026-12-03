use super::*;
use crate::harness::{
    batch::{
        pool::{BatchPool, DispatchPermit},
        runtime::{BatchTools, ToolFuture, ToolIntent},
    },
    sessionstore::{ReadView, sqlite::SqliteStore},
};
use axum::{
    Json, Router,
    extract::State,
    http::{HeaderMap, StatusCode},
    response::IntoResponse,
    routing::post,
};
use serde_json::{Value, json};
use std::{
    fs,
    path::PathBuf,
    sync::atomic::{AtomicUsize, Ordering},
};
use tokio::{net::TcpListener, sync::Notify};

struct NoTools;
impl BatchTools for NoTools {
    fn available(&self) -> bool {
        false
    }
    fn execute(&self, _: ToolIntent, _: CancellationToken) -> ToolFuture {
        panic!("MCP 探测不使用批处理 Worker")
    }
}

struct Scratch(PathBuf);
impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Mode {
    Paging,
    Stalled,
    CloseFails,
    Redirect,
}

struct Remote {
    mode: Mode,
    waiting: Notify,
    closes: AtomicUsize,
}

async fn exchange(
    State(remote): State<Arc<Remote>>,
    headers: HeaderMap,
    Json(request): Json<Value>,
) -> axum::response::Response {
    assert_eq!(headers["authorization"], "Bearer fixture-secret");
    assert_eq!(headers["mcp-protocol-version"], "2025-11-25");
    let reply = |result| json!({"jsonrpc":"2.0", "id":request["id"], "result":result});
    let session = "fixture-session";
    match request["method"].as_str().unwrap() {
        "initialize" if remote.mode == Mode::Redirect => (
            StatusCode::TEMPORARY_REDIRECT,
            [("location", "/redirected")],
        )
            .into_response(),
        "initialize" => (
            [("mcp-session-id", session)],
            Json(reply(json!({
                "protocolVersion":"2025-11-25", "capabilities":{"tools":{}},
                "serverInfo":{"name":"test", "version":"1"}
            }))),
        )
            .into_response(),
        "notifications/initialized" => {
            assert_eq!(headers["mcp-session-id"], session);
            axum::http::StatusCode::ACCEPTED.into_response()
        }
        "tools/list" => {
            assert_eq!(headers["mcp-session-id"], session);
            if remote.mode == Mode::Stalled {
                remote.waiting.notify_one();
                return std::future::pending().await;
            }
            let tool = |name| json!({"name":name,"inputSchema":{"type":"object"}});
            if request["params"]["cursor"].is_null() {
                let message = reply(json!({"tools":[tool("zeta")],"nextCursor":"next"}));
                (
                    [("content-type", "text/event-stream")],
                    format!(": comment\r\ndata: {message}\r\n\r\n"),
                )
                    .into_response()
            } else {
                assert_eq!(request["params"]["cursor"], "next");
                Json(reply(json!({"tools":[tool("alpha")]}))).into_response()
            }
        }
        other => panic!("unexpected MCP method: {other}"),
    }
}

async fn close(State(remote): State<Arc<Remote>>, headers: HeaderMap) -> axum::http::StatusCode {
    assert_eq!(headers["authorization"], "Bearer fixture-secret");
    assert_eq!(headers["mcp-session-id"], "fixture-session");
    remote.closes.fetch_add(1, Ordering::Relaxed);
    if remote.mode == Mode::CloseFails {
        axum::http::StatusCode::SERVICE_UNAVAILABLE
    } else {
        axum::http::StatusCode::NO_CONTENT
    }
}

struct Fixture {
    pool: BatchPool,
    db: Arc<SqliteStore>,
    servers: Arc<Store>,
    remote: Arc<Remote>,
    server_id: String,
    task: tokio::task::JoinHandle<()>,
    _scratch: Scratch,
}

impl Fixture {
    async fn open(mode: Mode) -> Self {
        let scratch = Scratch(std::env::temp_dir().join(crate::random_id::uuid_v4().unwrap()));
        fs::create_dir(&scratch.0).unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/mcp", listener.local_addr().unwrap());
        let remote = Arc::new(Remote {
            mode,
            waiting: Notify::new(),
            closes: AtomicUsize::new(0),
        });
        let router = Router::new()
            .route("/mcp", post(exchange).delete(close))
            .with_state(remote.clone());
        let task = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        let servers = Arc::new(Store::open(&scratch.0.join("mcp.json")).unwrap());
        let server = servers
            .create(
                serde_json::from_value(json!({
                    "name":"test", "transport":"streamable-http", "url":url,
                    "active":true, "credential":"fixture-secret",
                }))
                .unwrap(),
            )
            .unwrap();
        let public = serde_json::to_value(server).unwrap();
        assert_eq!(public["hasCredential"], true);
        assert!(public.get("credential").is_none());
        let db = Arc::new(SqliteStore::open(&scratch.0.join("harness.sqlite")).unwrap());
        let pool = BatchPool::open(
            db.clone(),
            Arc::new(NoTools),
            elysian_agent_worker::process::Options {
                path: scratch.0.join("unused-worker"),
                args: vec![],
                handshake_timeout: Duration::from_secs(1),
            },
            Default::default(),
            Arc::new(|| Box::pin(async { Ok(Box::new(()) as DispatchPermit) })),
        )
        .unwrap();
        Self {
            pool,
            db,
            servers,
            remote,
            server_id: public["id"].as_str().unwrap().into(),
            task,
            _scratch: scratch,
        }
    }

    fn lease(&self) -> Value {
        let rows = self.db.resource_leases().unwrap();
        assert_eq!(rows.len(), 1);
        serde_json::from_str(rows[0].get()).unwrap()
    }

    async fn close(self) {
        self.task.abort();
        self.pool.close().await.unwrap();
    }
}

fn code(error: UpdateError) -> &'static str {
    let UpdateError::NotCommitted(error) = error else {
        panic!("{error}")
    };
    error
        .get_ref()
        .unwrap()
        .downcast_ref::<crate::harness::state::batch::BatchRejection>()
        .unwrap()
        .code
}

#[tokio::test]
async fn mcp_probe_merges_json_and_sse_and_does_not_follow_redirects() {
    let fixture = Fixture::open(Mode::Paging).await;
    let catalog = probe(
        fixture.pool.service(),
        fixture.servers.clone(),
        fixture.server_id.clone(),
        1,
    )
    .await
    .unwrap();
    let public = serde_json::to_value(catalog.public(&fixture.server_id)).unwrap();
    assert_eq!(
        public["digest"],
        "6180e98719cc8f08a04d950b58c54f60a923da80b4e12768f9d0ae1544bd4523"
    );
    assert_eq!(public["tools"][0]["name"], "alpha");
    assert_eq!(public["tools"][1]["name"], "zeta");
    assert_eq!(fixture.lease()["state"], "released");
    assert_eq!(fixture.remote.closes.load(Ordering::Relaxed), 1);
    assert!(
        fixture
            .servers
            .catalog(&fixture.server_id, 1, public["digest"].as_str().unwrap())
            .is_ok()
    );
    fixture.close().await;
    let fixture = Fixture::open(Mode::Redirect).await;
    let outcome = probe(
        fixture.pool.service(),
        fixture.servers.clone(),
        fixture.server_id.clone(),
        1,
    )
    .await;
    assert_eq!(code(outcome.err().unwrap()), "mcp-redirect-refused");
    assert_eq!(fixture.lease()["state"], "released");
    assert_eq!(fixture.remote.closes.load(Ordering::Relaxed), 0);
    fixture.close().await;
}

#[tokio::test]
async fn shutdown_waits_for_mcp_session_cleanup_and_records_cancellation() {
    let fixture = Fixture::open(Mode::Stalled).await;
    let task = tokio::spawn(probe(
        fixture.pool.service(),
        fixture.servers.clone(),
        fixture.server_id.clone(),
        1,
    ));
    tokio::time::timeout(Duration::from_secs(5), fixture.remote.waiting.notified())
        .await
        .unwrap();
    assert_eq!(fixture.lease()["state"], "held");
    let Fixture {
        pool,
        db,
        remote,
        servers,
        server_id,
        task: listener,
        _scratch,
    } = fixture;
    tokio::time::timeout(Duration::from_secs(5), pool.close())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        code(task.await.unwrap().err().unwrap()),
        "request-cancelled"
    );
    assert_eq!(remote.closes.load(Ordering::Relaxed), 1);
    assert!(
        db.resource_leases().unwrap()[0]
            .get()
            .contains("\"state\":\"released\"")
    );
    assert!(servers.catalog(&server_id, 1, "").is_err());
    listener.abort();
}

#[tokio::test]
async fn unconfirmed_close_blocks_new_probes_until_idempotent_reconciliation() {
    let fixture = Fixture::open(Mode::CloseFails).await;
    let run = || {
        probe(
            fixture.pool.service(),
            fixture.servers.clone(),
            fixture.server_id.clone(),
            1,
        )
    };
    assert_eq!(
        code(run().await.err().unwrap()),
        "mcp-probe-stop-unconfirmed"
    );
    assert_eq!(code(run().await.err().unwrap()), "resource-busy");
    let lease = fixture.lease();
    assert_eq!(lease["state"], "unknown");
    let lease_id = lease["id"].as_str().unwrap().to_owned();
    let verify = |evidence: &str| {
        reconcile(
            fixture.pool.service(),
            lease_id.clone(),
            evidence.into(),
            "confirmed-stopped".into(),
        )
    };
    let released = verify("fixture session stopped").await.unwrap();
    assert_eq!(
        verify("fixture session stopped").await.unwrap().get(),
        released.get()
    );
    assert_eq!(
        code(verify("different evidence").await.unwrap_err()),
        "lease-state-conflict"
    );
    assert_eq!(fixture.lease()["state"], "released");
    assert!(fixture.servers.catalog(&fixture.server_id, 1, "").is_err());
    fixture.close().await;
}
