use super::*;
use crate::harness::{
    batch::{
        pool::{BatchPool, DispatchPermit},
        runtime::{BatchTools, ToolFuture, ToolIntent},
    },
    model_runtime::ModelRuntime,
    sessionstore::{ReadView, sqlite::SqliteStore},
};
use axum::body::{Body, to_bytes};
use rusqlite::{Connection, params};
use serde_json::json;
use std::{fs, path::PathBuf, sync::Arc, time::Duration};
use tokio_util::sync::CancellationToken;

mod approval;

struct NoTools;
impl BatchTools for NoTools {
    fn available(&self) -> bool {
        false
    }
    fn execute(&self, _: ToolIntent, _: CancellationToken) -> ToolFuture {
        panic!("reading or cancelling an existing probe cannot dispatch tools")
    }
}

struct Scratch(PathBuf);
impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[tokio::test]
async fn existing_go_probe_requests_are_visible_and_cancel_idempotently() {
    let scratch = Scratch(std::env::temp_dir().join(crate::random_id::uuid_v4().unwrap()));
    fs::create_dir(&scratch.0).unwrap();
    let path = scratch.0.join("harness.sqlite");
    drop(SqliteStore::open(&path).unwrap());
    let db = Connection::open(&path).unwrap();
    let created_at = "2026-09-01T00:00:00Z";
    for (id, state, probe_state) in [
        ("probe-pending", "awaiting-approval", "waiting"),
        ("probe-running", "held", "running"),
    ] {
        let probe = json!({
            "id":id, "version":1, "requestId":format!("submit-{id}"),
            "serverId":"example", "serverRevision":2, "serverName":"Fixture",
            "state":probe_state, "digest":"frozen", "createdAt":created_at,
            "access":{"revision":1,"kind":"mcp","directories":[],"network":[],"sessionAllowed":false},
            "command":["tool"]
        });
        let document = json!({
            "id":id,"source":"mcp-probe", "scopeId":id, "serverId":"example",
            "serverRevision":2,"state":state, "createdAt":created_at,
            "claims":[{"kind":"global","authority":"external","key":"*","access":"write"}],
            "probe":probe
        });
        db.execute(
            "INSERT INTO resource_leases(id,state,document) VALUES(?1,?2,?3)",
            params![id, state, document.to_string()],
        )
        .unwrap();
    }
    db.execute(
        "INSERT INTO resource_leases(id,state,document) VALUES('http','released',?1)",
        [r#"{"source":"mcp-probe","id":"http","scopeId":"http","state":"released"}"#],
    )
    .unwrap();
    drop(db);
    let store = Arc::new(SqliteStore::open(&path).unwrap());
    ModelRuntime::recover_at_start(store.as_ref(), false).unwrap();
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
        ..Agent::default()
    };
    let request = |method: Method, path: &'static str, body: Value| {
        let agent = agent.clone();
        async move {
            let req = axum::http::Request::builder()
                .method(method)
                .uri(path)
                .header("host", "127.0.0.1:48100")
                .header("origin", "http://127.0.0.1:48100")
                .header("content-type", "application/json")
                .body(Body::from(body.to_string()))
                .unwrap();
            let response = super::super::route(
                agent,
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
            (status, serde_json::from_slice::<Value>(&bytes).unwrap())
        }
    };
    let read = "/mcp-probe-requests/probe-pending";
    let cancel = "/mcp-probe-requests/probe-pending/cancel";
    let (status, waiting) = request(Method::GET, read, Value::Null).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(waiting["state"], "waiting");
    let running = "/mcp-probe-requests/probe-running";
    let (status, unknown) = request(Method::GET, running, Value::Null).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(unknown["state"], "unknown");
    let (status, refused) = request(
        Method::POST,
        "/mcp-probe-requests/probe-running/cancel",
        json!({"requestId":"stop"}),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(refused["code"], "probe-state-conflict");
    let (status, missing) = request(Method::GET, "/mcp-probe-requests/http", Value::Null).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(missing["code"], "probe-request-not-found");

    let input = json!({"requestId":"cancel-once"});
    let (status, cancelled) = request(Method::POST, cancel, input.clone()).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(cancelled["state"], "cancelled");
    assert_eq!(cancelled["digest"], waiting["digest"]);
    assert_eq!(
        request(Method::POST, cancel, input).await,
        (status, cancelled.clone())
    );
    let (status, conflict) = request(Method::POST, cancel, json!({"requestId":"different"})).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(conflict["code"], "probe-cancel-conflict");
    let leases: Vec<Value> = store
        .resource_leases()
        .unwrap()
        .into_iter()
        .map(|doc| serde_json::from_str(doc.get()).unwrap())
        .collect();
    let row = |id: &str| leases.iter().find(|row| row["id"] == id).unwrap();
    assert_eq!(row("probe-pending")["state"], "released");
    assert_eq!(row("probe-pending")["probe"], cancelled);
    assert!(row("probe-pending")["endedAt"].is_string());
    assert_eq!(row("probe-running")["state"], "unknown");
    drop(agent);
    pool.close().await.unwrap();
    drop(store);
    let reopened = SqliteStore::open(&path).unwrap();
    let replay: Value =
        serde_json::from_str(reopened.mcp_probe_request("probe-pending").unwrap().get()).unwrap();
    assert_eq!(replay, cancelled);
}
