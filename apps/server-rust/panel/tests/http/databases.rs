use super::{Fixture, HOST, call, get, post};
use axum::{
    Router,
    body::{Body, Bytes},
    http::{Method, Request, StatusCode, header},
};
use elysian_panel::{
    http::Entry, logs::Logs, maintenance::Maintenance, sqlite_worker::process::Options,
};
use serde_json::{Value, json};
use std::{fs, os::unix::fs::PermissionsExt, path::Path};
use tower::ServiceExt;

const API: &str = "/api/databases/sqlite";
const COOKIE: &str = "elysian_session=web-id";

fn worker_options() -> Options {
    let mut worker = Options::current().unwrap();
    worker.path = std::env::var_os("ELYSIAN_TEST_CANDIDATE")
        .unwrap_or_else(|| env!("CARGO_BIN_EXE_elysian-candidate").into())
        .into();
    worker
}

fn router(fixture: &Fixture) -> Router {
    router_with_worker(fixture, worker_options())
}

fn router_with_worker(fixture: &Fixture, worker: Options) -> Router {
    fixture
        .signed_panel()
        .with_sqlite(&fixture.0, worker)
        .with_logs(Logs::open(&fixture.0))
        .with_maintenance(Maintenance::new(&fixture.0))
        .router(Entry::Public)
}

fn parsed(bytes: &[u8]) -> Value {
    serde_json::from_slice(bytes).unwrap()
}

fn secure(path: &Path) {
    fs::set_permissions(path, fs::Permissions::from_mode(0o600)).unwrap();
}

fn import(name: &str, bytes: Vec<u8>) -> Request<Body> {
    let chunks = bytes
        .chunks(101)
        .map(Bytes::copy_from_slice)
        .map(Ok::<_, std::io::Error>)
        .collect::<Vec<_>>();
    Request::builder()
        .method(Method::POST)
        .uri(format!("{API}/import?name={name}"))
        .header(header::HOST, HOST)
        .header(header::COOKIE, COOKIE)
        .header(header::ORIGIN, format!("http://{HOST}"))
        .header(header::CONTENT_TYPE, "application/octet-stream")
        .body(Body::from_stream(futures_util::stream::iter(chunks)))
        .unwrap()
}

fn delete(uri: &str, payload: Value) -> Request<Body> {
    let mut request = post(uri, payload, COOKIE);
    *request.method_mut() = Method::DELETE;
    request
}

async fn create(routes: &Router, name: &str) -> Value {
    let (status, _, bytes) = call(routes, post(API, json!({"name":name}), COOKIE)).await;
    assert_eq!(
        status,
        StatusCode::CREATED,
        "{}",
        String::from_utf8_lossy(&bytes)
    );
    parsed(&bytes)
}

#[tokio::test]
async fn sqlite_http_uses_worker_and_streams_committed_wal_as_a_standalone_database() {
    let fixture = Fixture::new();
    let routes = router(&fixture);
    assert_eq!(
        call(&routes, get(API, "")).await.0,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(call(&routes, get(API, COOKIE)).await.2, b"[]");
    let mut foreign = post(API, json!({"name":"note"}), COOKIE);
    foreign
        .headers_mut()
        .insert(header::ORIGIN, "http://example.invalid".parse().unwrap());
    assert_eq!(call(&routes, foreign).await.0, StatusCode::FORBIDDEN);

    let notes = create(&routes, "Notes").await;
    assert_eq!(notes["tableCount"], 0);
    let id = notes["id"].as_str().unwrap();
    let file = Path::new(notes["filePath"].as_str().unwrap());
    assert_eq!(
        fs::metadata(file).unwrap().permissions().mode() & 0o777,
        0o600
    );
    assert_eq!(
        call(&routes, post(API, json!({"name":"nOtEs"}), COOKIE))
            .await
            .0,
        StatusCode::CONFLICT
    );
    assert_eq!(
        call(
            &routes,
            delete(&format!("{API}/{id}/registration"), json!({}))
        )
        .await
        .0,
        StatusCode::CONFLICT
    );
    assert_eq!(
        call(&routes, delete(&format!("{API}/{id}"), json!({})))
            .await
            .0,
        StatusCode::BAD_REQUEST
    );

    let source = rusqlite::Connection::open(file).unwrap();
    source.execute_batch("PRAGMA journal_mode=WAL; PRAGMA wal_autocheckpoint=0; CREATE TABLE facts (id INTEGER); INSERT INTO facts VALUES (17);").unwrap();
    assert!(file.with_extension("db-wal").exists());
    let download = format!("{API}/{id}/download");
    let first = open_download(&routes, &download).await;
    let second = open_download(&routes, &download).await;
    assert_eq!(
        call(&routes, get(&download, COOKIE)).await.0,
        StatusCode::SERVICE_UNAVAILABLE
    );
    drop(first);
    drop(second);

    let (status, headers, body) = call(&routes, get(&download, COOKIE)).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(headers[header::CONTENT_TYPE], "application/vnd.sqlite3");
    assert_eq!(headers[header::CACHE_CONTROL], "no-store");
    assert_eq!(
        headers[header::CONTENT_DISPOSITION],
        "attachment; filename=\"Notes.db\""
    );
    assert_eq!(
        headers[header::CONTENT_LENGTH]
            .to_str()
            .unwrap()
            .parse::<usize>()
            .unwrap(),
        body.len()
    );
    assert_eq!(&body[18..20], &[1, 1]);
    assert_eq!(
        call(&routes, import("Backup", body)).await.0,
        StatusCode::CREATED
    );
    let rows = parsed(&call(&routes, get(API, COOKIE)).await.2);
    let backup = &rows[1];
    assert_eq!(backup["tableCount"], 1);
    let copied = rusqlite::Connection::open(backup["filePath"].as_str().unwrap()).unwrap();
    assert_eq!(
        copied
            .query_row("SELECT id FROM facts", [], |row| row.get::<_, u32>(0))
            .unwrap(),
        17
    );
    drop(copied);
    drop(source);
    assert_eq!(
        call(
            &routes,
            delete(
                &format!("{API}/{id}"),
                json!({"confirm":"DELETE_SQLITE_FILE"})
            )
        )
        .await
        .2,
        br#"{"ok":true}"#
    );
    assert!(!file.exists());
    let entries = fs::read_dir(fixture.0.join("data/sqlite")).unwrap().count();
    assert_eq!(entries, 1);

    let logs = parsed(
        &call(
            &routes,
            get("/api/logs/operation?category=database", COOKIE),
        )
        .await
        .2,
    );
    let logs = logs.to_string();
    assert!(
        logs.contains("新建 SQLite 文件")
            && logs.contains("导入 SQLite 文件")
            && logs.contains("删除 SQLite 文件"),
        "{logs}"
    );
}

#[tokio::test]
async fn sqlite_http_recovers_old_pending_and_deleting_records_and_cleans_failed_imports() {
    let fixture = Fixture::new();
    let routes = router(&fixture);
    let mut wal = vec![0; 100];
    wal[..16].copy_from_slice(b"SQLite format 3\0");
    wal[18] = 2;
    let (status, _, failure) = call(&routes, import("BadWal", wal)).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(
        parsed(&failure)["error"],
        "WAL 数据库请先导出独立快照再上传"
    );
    let failed = &parsed(&call(&routes, get(API, COOKIE)).await.2)[0];
    assert_eq!(failed["status"], "warning");
    assert_eq!(failed["needsAttention"], true);
    assert_eq!(
        fs::read_dir(fixture.0.join("data/sqlite")).unwrap().count(),
        0
    );
    let id = failed["id"].as_str().unwrap();
    assert_eq!(
        call(
            &routes,
            delete(&format!("{API}/{id}/registration"), json!({}))
        )
        .await
        .0,
        StatusCode::OK
    );

    const PENDING: &str = "01234567-89ab-cdef-0123-456789abcdef";
    const DELETING: &str = "a1234567-89ab-cdef-0123-456789abcdef";
    let staging = fixture.0.join(format!("data/sqlite/{PENDING}.db.upload"));
    let local = rusqlite::Connection::open(&staging).unwrap();
    local
        .execute_batch("CREATE TABLE recovered (x TEXT);")
        .unwrap();
    drop(local);
    secure(&staging);
    let deleting = fixture.0.join(format!("data/sqlite/{DELETING}.db-wal"));
    fs::write(&deleting, b"interrupted delete").unwrap();
    fixture.file("config/sqlite-databases.json", json!([
        {"id":PENDING,"name":"pending-upload","origin":"uploaded","state":"pending","createdAt":"2026-10-02T06:00:00.000Z"},
        {"id":DELETING,"name":"deleting","origin":"created","state":"deleting","createdAt":"2026-10-02T06:00:00.000Z"}
    ]));
    drop(routes);
    let routes = router(&fixture);
    let (status, _, body) = call(
        &routes,
        post(
            &format!("{API}/sqlite-{PENDING}/reconcile"),
            json!({}),
            COOKIE,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(parsed(&body)["tableCount"], 1);
    assert!(!staging.exists());
    let (status, headers, body) = call(
        &routes,
        post(&format!("{API}/{DELETING}/reconcile"), json!({}), COOKIE),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        headers[header::CONTENT_TYPE],
        "application/json; charset=utf-8"
    );
    assert!(body.is_empty() && !deleting.exists());

    fixture.file("state/panel-maintenance/0123456789abcdef0123456789abcdef.json", json!({
        "id":"0123456789abcdef0123456789abcdef","kind":"update","state":"recovery-failed",
        "oldPorts":{"frontendPort":48100,"backendPort":48101},"newPorts":{"frontendPort":48100,"backendPort":48101}
    }));
    let (status, _, body) = call(&routes, post(API, json!({"name":"blocked"}), COOKIE)).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert!(
        parsed(&body)["error"]
            .as_str()
            .unwrap()
            .contains("面板正在维护")
    );
    assert_eq!(
        parsed(&call(&routes, get(API, COOKIE)).await.2)
            .as_array()
            .unwrap()
            .len(),
        1
    );
}

async fn open_download(routes: &Router, path: &str) -> axum::response::Response {
    let response = routes.clone().oneshot(get(path, COOKIE)).await.unwrap();
    if response.status() != StatusCode::OK {
        let status = response.status();
        let body = axum::body::to_bytes(response.into_body(), 4096)
            .await
            .unwrap();
        panic!(
            "SQLite download {status}: {}",
            String::from_utf8_lossy(&body)
        );
    }
    response
}

#[tokio::test]
#[ignore = "由冻结 Go SQLite 服务准备并接续真实数据"]
async fn sqlite_http_go_interop() {
    let root = std::env::var_os("ELYSIAN_SQLITE_INTEROP_ROOT").expect("Go fixture directory");
    let fixture = std::mem::ManuallyDrop::new(Fixture(root.into()));
    let routes = router(&fixture);
    let (status, _, body) = call(&routes, get(API, COOKIE)).await;
    assert_eq!(status, StatusCode::OK);
    let rows = parsed(&body);
    assert_eq!(rows.as_array().unwrap().len(), 1);
    assert_eq!(rows[0]["name"], "GoNotes");
    assert_eq!(rows[0]["status"], "running");
    assert_eq!(rows[0]["tableCount"], 1);

    let id = rows[0]["id"].as_str().unwrap();
    let (status, _, bytes) = call(&routes, get(&format!("{API}/{id}/download"), COOKIE)).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(&bytes[18..20], &[1, 1]);
    let (status, _, body) = call(&routes, import("RustCopy", bytes)).await;
    assert_eq!(
        status,
        StatusCode::CREATED,
        "{}",
        String::from_utf8_lossy(&body)
    );
    assert_eq!(parsed(&body)["tableCount"], 1);
}

#[cfg(target_os = "linux")]
#[tokio::test]
#[ignore = "要求隔离的 Linux root 及 CHOWN／DAC_OVERRIDE／SYS_CHROOT／SETUID／SETGID 能力"]
async fn sqlite_http_confined_worker_uses_private_panel_root() {
    use std::os::unix::fs::MetadataExt;

    assert!(nix::unistd::geteuid().is_root());
    let fixture = Fixture::new();
    fs::set_permissions(&fixture.0, fs::Permissions::from_mode(0o700)).unwrap();
    let mut worker = worker_options();
    worker.identity = Some((2001, 2001));
    let routes = router_with_worker(&fixture, worker);
    let row = create(&routes, "confined").await;
    assert_eq!(row["status"], "running");
    let file = Path::new(row["filePath"].as_str().unwrap());
    let metadata = fs::metadata(file).unwrap();
    assert_eq!((metadata.uid(), metadata.gid()), (2001, 2001));
    assert_eq!(fs::metadata(&fixture.0).unwrap().mode() & 0o777, 0o700);
    let id = row["id"].as_str().unwrap();
    let (status, _, bytes) = call(&routes, get(&format!("{API}/{id}/download"), COOKIE)).await;
    assert_eq!(
        status,
        StatusCode::OK,
        "{}",
        String::from_utf8_lossy(&bytes)
    );
    assert_eq!(&bytes[18..20], &[1, 1]);
    assert_eq!(
        call(&routes, import("restored", bytes)).await.0,
        StatusCode::CREATED
    );
    assert_eq!(
        call(
            &routes,
            delete(
                &format!("{API}/{id}"),
                json!({"confirm":"DELETE_SQLITE_FILE"})
            )
        )
        .await
        .0,
        StatusCode::OK
    );
}
