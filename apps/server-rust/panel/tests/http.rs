use axum::{
    Router,
    body::{Body, to_bytes},
    http::{Method, Request, StatusCode, header},
};
use elysian_panel::http::{Assets, Entry, Panel, Ports};
use elysian_panel::logs::Logs;
use elysian_panel::maintenance::Maintenance;
use elysian_panel::platform::dependencies::Dependencies;
use serde_json::{Value, json};
use std::{
    fs::{self, OpenOptions},
    io::Write,
    os::unix::fs::OpenOptionsExt,
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};
use tower::ServiceExt;

#[path = "http/chat_admission.rs"]
mod chat_admission;
#[path = "http/container_databases.rs"]
mod container_databases;
#[path = "http/databases.rs"]
mod databases;
#[path = "http/image_pull.rs"]
mod image_pull;

const HOST: &str = "192.0.2.10:48100";
const HASH: &str =
    "scrypt:1024:8:1:ZWx5c2lhbi1maXh0dXJlIQ==:7Aujjq8h6CQZ7wz+xrPvwCdcK0HpU3QRH7zvb3en3cQ=";

struct Fixture(PathBuf);
impl Fixture {
    fn new() -> Self {
        let mut bytes = [0; 16];
        getrandom::fill(&mut bytes).unwrap();
        let dir = std::env::temp_dir().join(format!(
            "elysian-http-{}",
            elysian_panel::tools::digest(&bytes)
        ));
        fs::create_dir(&dir).unwrap();
        Self(dir)
    }
    fn file(&self, name: &str, value: Value) {
        let path = self.0.join(name);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(path)
            .unwrap()
            .write_all(&serde_json::to_vec(&value).unwrap())
            .unwrap();
    }
    fn credentials(&self, epoch: &str) {
        self.file("config/panel-credentials.json", json!({
            "version": 1, "username": "operator", "passwordHash": HASH, "passwordChangedAt": epoch,
        }));
    }
    fn signed_panel(&self) -> Panel {
        let epoch = "2026-10-02T06:00:00.000Z";
        self.credentials(epoch);
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_millis() as u64;
        self.file("state/panel-sessions.json", json!({ "version": 1, "sessions": [
            { "id": "web-id", "username": "operator", "createdAt": now, "lastUsedAt": now, "pwdEpoch": epoch }
        ]}));
        self.panel()
    }
    fn panel(&self) -> Panel {
        Panel::open(
            &self.0,
            false,
            false,
            Assets::new(&[
                ("index.html", b"<title>Elysian</title>"),
                ("assets/app.js", &[b'x'; 1024]),
            ]),
            Ports {
                frontend_port: 48100,
                backend_port: 48101,
            },
            "test-commit".into(),
        )
        .unwrap()
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

async fn call(router: &Router, req: Request<Body>) -> (StatusCode, axum::http::HeaderMap, Vec<u8>) {
    let (parts, body) = router.clone().oneshot(req).await.unwrap().into_parts();
    let bytes = to_bytes(body, 2 * 1024 * 1024).await.unwrap().to_vec();
    (parts.status, parts.headers, bytes)
}

fn get(uri: &str, cookie: &str) -> Request<Body> {
    Request::builder()
        .uri(uri)
        .header(header::HOST, HOST)
        .header(header::COOKIE, cookie)
        .body(Body::empty())
        .unwrap()
}

fn post(uri: &str, payload: Value, cookie: &str) -> Request<Body> {
    Request::builder()
        .method(Method::POST)
        .uri(uri)
        .header(header::HOST, HOST)
        .header(header::ORIGIN, format!("http://{HOST}"))
        .header(header::CONTENT_TYPE, "application/json")
        .header(header::COOKIE, cookie)
        .body(Body::from(payload.to_string()))
        .unwrap()
}

fn upload_images(files: &[(&str, &[u8])], cookie: &str) -> Request<Body> {
    const BOUNDARY: &str = "elysian-http-fixture";
    let mut bytes = Vec::new();
    for (name, data) in files {
        bytes.extend_from_slice(
            format!("--{BOUNDARY}\r\nContent-Disposition: form-data; name=\"file\"; filename=\"{name}\"\r\nContent-Type: text/plain\r\n\r\n").as_bytes(),
        );
        bytes.extend_from_slice(data);
        bytes.extend_from_slice(b"\r\n");
    }
    bytes.extend_from_slice(format!("--{BOUNDARY}--\r\n").as_bytes());
    Request::builder()
        .method(Method::POST)
        .uri("/api/agent/attachments")
        .header(header::HOST, HOST)
        .header(header::ORIGIN, format!("http://{HOST}"))
        .header(header::COOKIE, cookie)
        .header(
            header::CONTENT_TYPE,
            format!("multipart/form-data; boundary={BOUNDARY}"),
        )
        .body(Body::from(bytes))
        .unwrap()
}

#[tokio::test]
async fn model_settings_and_catalog_keep_revisions_credentials_and_http_contract() {
    use axum::response::IntoResponse;
    use elysian_panel::harness::model::Store;
    use std::sync::{Arc, Mutex};

    const COOKIE: &str = "elysian_session=web-id";
    const SECRET: &str = "fixture-catalog-key";
    const AUTHORIZATION: &str = "Bearer fixture-catalog-key";
    const SERVICES: &str = "/api/agent/model-services";
    const PROFILES: &str = "/api/agent/model-profiles";
    const DISCOVER: &str = "/api/agent/model-services/discover";
    let fixture = Fixture::new();
    let path = fixture.0.join("config/agent/models.json");
    let store = Store::open(&path).unwrap();
    let router = fixture
        .signed_panel()
        .with_model_profiles(store.clone())
        .router(Entry::Public);
    let observed = Arc::new(Mutex::new(Vec::new()));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let upstream = Router::new().fallback({
        let observed = observed.clone();
        move |uri: axum::http::Uri, headers: axum::http::HeaderMap| {
            let observed = observed.clone();
            async move {
                observed.lock().unwrap().push(uri.path().to_owned());
                match uri.path() {
                    "/v1/models" if headers.get("authorization").is_some_and(|value| value == AUTHORIZATION) => {
                        axum::Json(json!({"data":[{"id":"model-a","display_name":"显示名称","context_window":8192,"max_output_tokens":1024,"api_key":SECRET}]})).into_response()
                    }
                    "/compat/v1/models" if headers.get("x-api-key").is_some_and(|value| value == SECRET)
                        && headers.get("anthropic-version").is_some_and(|value| value == "2023-06-01") => {
                        axum::Json(json!({"data":[{"id":"anthropic-model"}]})).into_response()
                    }
                    "/redirect/models" => (StatusCode::TEMPORARY_REDIRECT, [(header::LOCATION, "/trap")], SECRET).into_response(),
                    "/duplicate/models" => (StatusCode::OK, "{\"data\":[],\"data\":[]}").into_response(),
                    "/large/models" => (StatusCode::OK, "x".repeat(512 * 1024 + 1)).into_response(),
                    _ => (StatusCode::UNAUTHORIZED, SECRET).into_response(),
                }
            }
        }
    });
    let server = tokio::spawn(async move { axum::serve(listener, upstream).await.unwrap() });

    let reply = |bytes: &[u8]| {
        assert!(!String::from_utf8_lossy(bytes).contains(SECRET));
        serde_json::from_slice::<Value>(bytes).unwrap()
    };
    let (status, _, _) = call(&router, get(SERVICES, "")).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    let (status, _, bytes) = call(&router, get(&format!("{SERVICES}?limit=2"), COOKIE)).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(reply(&bytes)["code"], "invalid-request");
    let mut raw = post(PROFILES, Value::Null, COOKIE);
    *raw.body_mut() = Body::from(r#"{"model":"a","model":"b"}"#);
    let (status, _, bytes) = call(&router, raw).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(reply(&bytes)["error"], "请求必须为 JSON 对象");

    let test_model = |name: &str| {
        json!({"model":name,"contextTokens":8192,"outputTokens":1024,"enabled":true,
        "capabilities":{"text":true,"tools":true,"source":"用户配置","reasoningLevels":["high"],"defaultReasoningLevel":"high"}})
    };
    let base = format!("http://{addr}/v1");
    let mut input = json!({"name":" 本机模型 ","provider":"openai-compatible","apiFORMAT":"chat-completions",
        "baseUrl":format!("{base}/"),"credential":SECRET,"active":true,"models":[test_model("z-model"),test_model("a-model")]});
    let (status, headers, bytes) = call(&router, post(SERVICES, input.clone(), COOKIE)).await;
    assert_eq!(status, StatusCode::CREATED);
    assert_eq!(headers[header::CACHE_CONTROL], "no-store");
    let created = reply(&bytes);
    assert_eq!(created["baseUrl"], base);
    assert_eq!(created["hasCredential"], true);
    assert_eq!(created["name"], "本机模型");
    assert_eq!(created["models"][0]["model"], "z-model");
    let kept = created["models"][0]["id"].as_str().unwrap();
    let removed = created["models"][1]["id"].as_str().unwrap();
    let service_id = created["id"].as_str().unwrap();
    let (status, _, bytes) = call(&router, get(SERVICES, COOKIE)).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(reply(&bytes)[0]["models"][0]["id"], removed);

    let mut discovery = json!({"serviceId":service_id,"expectedRevision":1,"provider":"openai-compatible",
        "apiFormat":"chat-completions","baseUrl":base});
    let saved = fs::read(&path).unwrap();
    let (status, _, bytes) = call(&router, post(DISCOVER, discovery.clone(), COOKIE)).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        reply(&bytes),
        json!([{"model":"model-a","name":"显示名称","contextTokens":8192,"outputTokens":1024}])
    );
    discovery["baseUrl"] = json!(format!("http://{addr}/redirect"));
    let (status, _, bytes) = call(&router, post(DISCOVER, discovery, COOKIE)).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(reply(&bytes)["code"], "discovery-credential-required");

    for (provider, format, suffix, status, code) in [
        (
            "openai-compatible",
            "anthropic-messages",
            "compat",
            StatusCode::OK,
            "",
        ),
        (
            "deepseek",
            "anthropic-messages",
            "v1/anthropic/v1",
            StatusCode::OK,
            "",
        ),
        (
            "openai-compatible",
            "chat-completions",
            "redirect",
            StatusCode::BAD_GATEWAY,
            "model-redirect-refused",
        ),
        (
            "openai-compatible",
            "chat-completions",
            "duplicate",
            StatusCode::BAD_GATEWAY,
            "invalid-model-catalog",
        ),
        (
            "openai-compatible",
            "chat-completions",
            "large",
            StatusCode::BAD_GATEWAY,
            "model-response-too-large",
        ),
        (
            "openai-compatible",
            "responses",
            "bad",
            StatusCode::BAD_GATEWAY,
            "model-auth-failed",
        ),
    ] {
        let request = post(
            DISCOVER,
            json!({"provider":provider,"apiFormat":format,"baseUrl":format!("http://{addr}/{suffix}"),"credential":SECRET}),
            COOKIE,
        );
        let (got, _, bytes) = call(&router, request).await;
        assert_eq!(got, status, "{suffix}");
        let got = reply(&bytes);
        if code.is_empty() {
            assert_eq!(got.as_array().unwrap().len(), 1);
        } else {
            assert_eq!(got["code"], code);
        }
    }
    assert_eq!(
        *observed.lock().unwrap(),
        [
            "/v1/models",
            "/compat/v1/models",
            "/v1/models",
            "/redirect/models",
            "/duplicate/models",
            "/large/models",
            "/bad/models"
        ]
    );
    assert_eq!(fs::read(&path).unwrap(), saved);

    let edit = |input: Value| {
        let mut request = post(&format!("{SERVICES}/{service_id}"), input, COOKIE);
        *request.method_mut() = Method::PUT;
        request
    };
    input.as_object_mut().unwrap().remove("credential");
    input["expectedRevision"] = json!(1);
    input["models"][0]["id"] = json!(kept);
    input["models"][1]["id"] = json!("outside-service");
    let (status, _, bytes) = call(&router, edit(input.clone())).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(reply(&bytes)["code"], "invalid-service");
    assert_eq!(fs::read(&path).unwrap(), saved);
    input["models"].as_array_mut().unwrap().pop();
    let (status, _, bytes) = call(&router, edit(input.clone())).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(reply(&bytes)["revision"], 2);
    let (status, _, bytes) = call(&router, edit(input)).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(reply(&bytes)["code"], "revision-conflict");
    let reopened = Store::open(&path).unwrap();
    assert_eq!(reopened.profiles().unwrap().len(), 1);
    assert_eq!(reopened.resolve(kept, 2, false).unwrap().credential, SECRET);
    assert_eq!(
        reopened.resolve(removed, 1, true).unwrap().credential,
        SECRET
    );
    assert_eq!(
        reopened.resolve(removed, 2, false).err().unwrap().code,
        "profile-inactive"
    );
    server.abort();
    assert!(server.await.unwrap_err().is_cancelled());
}

#[test]
#[ignore = "requires a model store created by the frozen Go baseline"]
fn model_configuration_go_interop() {
    use elysian_panel::harness::model::{Capabilities, ServiceInput, ServiceModelInput, Store};
    use std::os::unix::fs::PermissionsExt;

    let path = PathBuf::from(std::env::var_os("ELYSIAN_MODEL_INTEROP_PATH").unwrap());
    let id = std::env::var("ELYSIAN_MODEL_INTEROP_ID").unwrap();
    let store = Store::open(&path).unwrap();
    assert_eq!(
        fs::metadata(&path).unwrap().permissions().mode() & 0o777,
        0o600
    );
    let services = store.services().unwrap();
    assert_eq!(services.len(), 1);
    assert_eq!(services[0].id, id);
    assert_eq!(services[0].models[0].profile.model, "test-model");
    assert_eq!(
        store.resolve(&id, 1, false).unwrap().credential,
        "go-fixture-key"
    );
    let updated = store
        .update_service(
            &id,
            1,
            ServiceInput {
                name: "converted".into(),
                provider: services[0].provider.clone(),
                api_format: services[0].api_format.clone(),
                base_url: services[0].base_url.clone(),
                active: true,
                credential: Some("rust-fixture-key".into()),
                models: vec![ServiceModelInput {
                    model: "retained".into(),
                    context_tokens: 8192,
                    output_tokens: 1024,
                    capabilities: Capabilities {
                        text: true,
                        tools: true,
                        source: "interop".into(),
                        ..Default::default()
                    },
                    enabled: true,
                    ..Default::default()
                }],
            },
        )
        .unwrap();
    assert_eq!(updated.id, id);
    assert_eq!(updated.revision, 2);
    assert_eq!(updated.models.len(), 1);
    assert_ne!(updated.models[0].profile.id, id);
    assert_eq!(Store::open(&path).unwrap().profiles().unwrap().len(), 1);
}

#[tokio::test]
async fn request_id_is_returned_on_api_errors_and_static_responses() {
    let fixture = Fixture::new();
    let router = fixture.panel().router(Entry::Single);
    let mut request = get("/api/platform/memory", "");
    request
        .headers_mut()
        .insert("x-request-id", "cli-trace.12".parse().unwrap());
    let (status, headers, _) = call(&router, request).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_eq!(headers["x-request-id"], "cli-trace.12");

    for invalid in ["", "trace with spaces", &"a".repeat(129)] {
        let mut request = get("/settings", "");
        request
            .headers_mut()
            .insert("x-request-id", invalid.parse().unwrap());
        let (status, headers, _) = call(&router, request).await;
        assert_eq!(status, StatusCode::OK);
        let id = headers["x-request-id"].to_str().unwrap();
        assert_eq!(id.len(), 16);
        assert!(
            id.bytes()
                .all(|ch| ch.is_ascii_hexdigit() && !ch.is_ascii_uppercase())
        );
    }
}

#[tokio::test]
async fn maintenance_http_projects_old_records_and_pages_logs_without_splitting_unicode() {
    const ID: &str = "0123456789abcdef0123456789abcdef";
    const SESSION: &str = "elysian_session=web-id";
    let fixture = Fixture::new();
    let router = fixture
        .signed_panel()
        .with_maintenance(Maintenance::new(&fixture.0))
        .router(Entry::Public);
    let ports = json!({"frontendPort": 48100, "backendPort": 48101});
    fixture.file(&format!("state/panel-maintenance/{ID}.json"), json!({
        "id": ID, "kind": "restart", "state": "running", "phase": "verifying",
        "oldPorts": ports, "newPorts": ports, "requestId": "request-12",
        "createdAt": "2026-12-01T09:19:21Z", "updatedAt": "2026-12-01T09:20:00Z",
        "worker": "/private/worker", "snapshot": "/private/backup", "origin": "http://sensitive.test",
        "targetCommit": "", "error": ""
    }));
    fs::write(
        fixture.0.join(format!("state/panel-maintenance/{ID}.log")),
        format!("{}端口\n", "a".repeat(32767)),
    )
    .unwrap();
    assert_eq!(
        call(&router, get("/api/panel", "")).await.0,
        StatusCode::UNAUTHORIZED
    );
    let (status, _, body) = call(&router, get("/api/panel/", SESSION)).await;
    assert_eq!(status, StatusCode::OK);
    let info: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(info["available"], false);
    assert_eq!(info["activeTask"], info["lastTask"]);
    assert_eq!(info["activeTask"]["id"], ID);
    assert!(info["activeTask"].get("worker").is_none());
    assert!(info["activeTask"].get("snapshot").is_none());
    assert!(info["activeTask"].get("origin").is_none());

    let (status, _, body) = call(
        &router,
        get("/api/panel/tasks/by-request/request-12", SESSION),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        serde_json::from_slice::<Value>(&body).unwrap(),
        info["activeTask"]
    );
    assert_eq!(
        call(&router, get("/api/panel/tasks/by-request/short", SESSION))
            .await
            .0,
        StatusCode::BAD_REQUEST
    );
    assert_eq!(
        call(
            &router,
            get("/api/panel/tasks/by-request/request-98", SESSION)
        )
        .await
        .0,
        StatusCode::NOT_FOUND
    );
    let task = |query: &str| get(&format!("/api/panel/tasks/{ID}{query}"), SESSION);
    let (status, _, body) = call(&router, task("")).await;
    assert_eq!(status, StatusCode::OK);
    let page: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(page["logs"].as_str().unwrap().len(), 32767);
    assert_eq!(page["nextOffset"], 32767);
    assert_eq!(page["hasMore"], true);
    let (status, _, body) = call(&router, task("?offset=32767")).await;
    assert_eq!(status, StatusCode::OK);
    let page: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(page["logs"], "端口\n");
    assert_eq!(page["nextOffset"], 32774);
    assert_eq!(page["hasMore"], false);
    assert_eq!(
        call(&router, task("?offset=-1")).await.0,
        StatusCode::BAD_REQUEST
    );

    let mut foreign = post(
        "/api/panel/restart",
        json!({"requestId": "request-12"}),
        SESSION,
    );
    foreign
        .headers_mut()
        .insert(header::ORIGIN, "http://foreign.test".parse().unwrap());
    assert_eq!(call(&router, foreign).await.0, StatusCode::FORBIDDEN);
    let restart = |body| post("/api/panel/restart", body, SESSION);
    assert_eq!(
        call(&router, restart(json!({"unexpected": true}))).await.0,
        StatusCode::BAD_REQUEST
    );
    assert_eq!(
        call(&router, restart(json!({"requestId": "request-12"})))
            .await
            .0,
        StatusCode::SERVICE_UNAVAILABLE
    );
}

#[tokio::test]
async fn maintenance_checks_existing_records_after_auth_and_before_request_validation() {
    const WRITE: &str = "/api/auth/sessions/logout-others";
    const SESSION: &str = "elysian_session=web-id";
    const ID: &str = "0123456789abcdef0123456789abcdef";
    let fixture = Fixture::new();
    let router = fixture
        .signed_panel()
        .with_maintenance(Maintenance::new(&fixture.0))
        .router(Entry::Public);
    let row = |state| {
        json!({
            "id": ID, "kind": "update", "state": state,
            "oldPorts": {"frontendPort": 48100, "backendPort": 48101},
            "newPorts": {"frontendPort": 48100, "backendPort": 48101}
        })
    };
    let file = format!("state/panel-maintenance/{ID}.json");
    fixture.file(&file, row("running"));
    assert_eq!(
        call(&router, post(WRITE, json!({}), "")).await.0,
        StatusCode::UNAUTHORIZED
    );
    let mut foreign_origin = post(WRITE, json!({}), SESSION);
    foreign_origin
        .headers_mut()
        .insert(header::ORIGIN, "http://example.test".parse().unwrap());
    let (status, _, body) = call(&router, foreign_origin).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(
        serde_json::from_slice::<Value>(&body).unwrap(),
        json!({"error": "面板正在维护，暂不能修改配置或执行部署"})
    );
    assert_eq!(
        call(&router, get("/api/auth/sessions", SESSION)).await.0,
        StatusCode::OK
    );
    assert_eq!(
        call(&router, post("/api/auth/login", json!({}), ""))
            .await
            .0,
        StatusCode::BAD_REQUEST
    );
    assert_eq!(
        call(&router, post("/api/auth/logout", json!({}), ""))
            .await
            .0,
        StatusCode::OK
    );

    fixture.file(&file, row("recovery-failed"));
    assert_eq!(
        call(&router, post(WRITE, json!({}), SESSION)).await.0,
        StatusCode::CONFLICT
    );
    fixture.file(&file, row("succeeded"));
    fixture.file(
        "state/panel-maintenance/agent-workflow-recovery.json",
        json!({"version": 1}),
    );
    assert_eq!(
        call(&router, post(WRITE, json!({}), SESSION)).await.0,
        StatusCode::CONFLICT
    );
    fs::remove_file(
        fixture
            .0
            .join("state/panel-maintenance/agent-workflow-recovery.json"),
    )
    .unwrap();
    assert_eq!(
        call(&router, post(WRITE, json!({}), SESSION)).await.0,
        StatusCode::OK
    );
    fixture.file(&file, json!({"state": "succeeded"}));
    assert_eq!(
        call(&router, post(WRITE, json!({}), SESSION)).await.0,
        StatusCode::INTERNAL_SERVER_ERROR
    );
}

#[tokio::test]
async fn health_exposes_cutover_readiness_and_allows_only_the_recorded_origin() {
    const ID: &str = "0123456789abcdef0123456789abcdef";
    const OLD_ORIGIN: &str = "http://192.0.2.10:58000";
    let fixture = Fixture::new();
    let router = fixture
        .panel()
        .with_maintenance(Maintenance::new(&fixture.0))
        .router(Entry::Public);
    let mut record = json!({
        "id": ID, "kind": "ports", "state": "succeeded", "committed": true,
        "oldPorts": {"frontendPort": 58000, "backendPort": 48101},
        "newPorts": {"frontendPort": 48100, "backendPort": 48101},
        "origin": OLD_ORIGIN,
        "updatedAt": time::OffsetDateTime::now_utc().format(
            &time::format_description::well_known::Rfc3339
        ).unwrap()
    });
    let file = format!("state/panel-maintenance/{ID}.json");
    fixture.file(&file, record.clone());
    let probe = |id: &str, origin: &str| {
        let mut request = get(&format!("/api/health?maintenanceTask={id}"), "");
        request
            .headers_mut()
            .insert(header::ORIGIN, origin.parse().unwrap());
        request
    };
    let (_, headers, body) = call(&router, probe(ID, OLD_ORIGIN)).await;
    assert_eq!(headers[header::ACCESS_CONTROL_ALLOW_ORIGIN], OLD_ORIGIN);
    assert_eq!(headers[header::CACHE_CONTROL], "no-store");
    assert_eq!(
        serde_json::from_slice::<Value>(&body).unwrap()["ready"],
        true
    );
    let (_, headers, _) = call(&router, probe(ID, "http://foreign.example")).await;
    assert!(!headers.contains_key(header::ACCESS_CONTROL_ALLOW_ORIGIN));

    record["committed"] = false.into();
    record["updatedAt"] = "2020-01-01T00:00:00Z".into();
    fixture.file(&file, record);
    let (_, headers, body) = call(&router, probe(ID, OLD_ORIGIN)).await;
    assert!(!headers.contains_key(header::ACCESS_CONTROL_ALLOW_ORIGIN));
    assert_eq!(
        serde_json::from_slice::<Value>(&body).unwrap()["ready"],
        false
    );
}

#[tokio::test]
async fn public_trust_login_cookie_and_epoch_match_go_contracts() {
    let fixture = Fixture::new();
    fixture.credentials("2026-10-02T06:00:00.000Z");
    let panel = fixture.panel();
    let public = panel.router(Entry::Public);
    let private = panel.router(Entry::Private);
    let input = json!({ "username": "operator", "password": "test-credential" });
    let mut forged = post("/api/auth/login", input.clone(), "");
    forged
        .headers_mut()
        .insert("x-elysian-gateway-token", "untrusted".parse().unwrap());
    forged
        .headers_mut()
        .insert("x-elysian-gateway-peer", "192.0.2.10".parse().unwrap());
    assert_eq!(call(&private, forged).await.0, StatusCode::FORBIDDEN);
    assert_eq!(
        call(&public, get("/api/auth/login//", "")).await.0,
        StatusCode::UNAUTHORIZED
    );
    let (status, headers, payload) = call(&public, post("/api/auth/login", input, "")).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body(&payload), json!({ "ok": true }));
    let header = headers[header::SET_COOKIE].to_str().unwrap();
    let (cookie, attributes) = header.split_once(';').unwrap();
    assert_eq!(cookie.strip_prefix("elysian_session=").unwrap().len(), 43);
    assert_eq!(
        attributes,
        " Path=/; HttpOnly; SameSite=Lax; Max-Age=604800"
    );
    assert_eq!(
        call(&public, get("/api/platform/memory", "")).await.0,
        StatusCode::UNAUTHORIZED
    );
    let (status, headers, bytes) = call(&public, get("/api/platform/memory", cookie)).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(headers[header::CACHE_CONTROL], "no-store");
    let reading = body(&bytes);
    assert_eq!(reading["runtime"], "rust");
    assert!(reading.get("rssMb").is_some() && reading.get("gcCount").is_none());
    let mut head = get("/api/platform/memory", cookie);
    *head.method_mut() = Method::HEAD;
    assert_eq!(call(&public, head).await.0, StatusCode::METHOD_NOT_ALLOWED);
    let (_, _, restored) = call(
        &fixture.panel().router(Entry::Public),
        get("/api/auth/session?passive=1", cookie),
    )
    .await;
    assert_eq!(
        body(&restored),
        json!({ "authenticated": true, "devAccount": false, "username": "operator" })
    );
    fixture.credentials("2026-10-03T06:00:00.000Z");
    assert_eq!(
        call(&public, get("/api/platform/memory", cookie)).await.0,
        StatusCode::UNAUTHORIZED
    );
    let (_, headers, _) = call(&public, post("/api/auth/logout", json!(null), cookie)).await;
    assert_eq!(
        headers[header::SET_COOKIE],
        "elysian_session=; Path=/; HttpOnly; SameSite=Lax; Max-Age=0"
    );
}

fn body(bytes: &[u8]) -> Value {
    serde_json::from_slice(bytes).unwrap()
}

#[tokio::test]
async fn retired_session_authorization_routes_use_the_agent_fallback() {
    let fixture = Fixture::new();
    let router = fixture.signed_panel().router(Entry::Public);
    for (method, path) in [
        (Method::GET, "/api/agent/sessions/old/authorizations"),
        (
            Method::DELETE,
            "/api/agent/sessions/old/authorizations/old-authorization",
        ),
    ] {
        let request = |uri, cookie| {
            Request::builder()
                .method(method.clone())
                .uri(uri)
                .header(header::HOST, HOST)
                .header(header::ORIGIN, format!("http://{HOST}"))
                .header(header::COOKIE, cookie)
                .body(Body::empty())
                .unwrap()
        };
        assert_eq!(
            call(&router, request(path, "")).await.0,
            StatusCode::UNAUTHORIZED
        );
        let cookie = "elysian_session=web-id";
        let (status, headers, bytes) = call(&router, request(path, cookie)).await;
        let (fallback_status, fallback_headers, fallback_bytes) =
            call(&router, request("/api/agent/sessions/old/unknown", cookie)).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(status, fallback_status);
        assert_eq!(
            headers[header::CONTENT_TYPE],
            fallback_headers[header::CONTENT_TYPE]
        );
        assert_eq!(bytes, fallback_bytes);
    }
}

#[tokio::test]
async fn existing_session_probe_is_passive_and_redirects_only_to_allowed_loopback() {
    let fixture = Fixture::new();
    let epoch = "2026-10-02T06:00:00.000Z";
    fixture.credentials(epoch);
    fixture.file(
        "config/sso-return-origins.json",
        json!({"version": 1, "origins": ["http://localhost:9000","https://example.com"]}),
    );
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64;
    let session_file = Path::new("state/panel-sessions.json");
    fixture.file(session_file.to_str().unwrap(), json!({ "version": 1, "sessions": [
        { "id": "cli-id", "client": "cli", "createdAt": now, "lastUsedAt": now, "pwdEpoch": epoch },
        { "id": "bad-entry", "lastUsedAt": false }
    ]}));
    let original = fs::read(fixture.0.join(session_file)).unwrap();
    let router = fixture.panel().router(Entry::Public);
    let cookie = "elysian_session=ignored; elysian_session=cli-id";
    for (uri, redirect) in [
        (
            "/api/auth/session?passive=1&returnTo=http%3A%2F%2Flocalhost%3A9000%2Freports",
            json!("http://localhost:9000/reports"),
        ),
        (
            "/api/auth/session?passive=1&returnTo=https%3A%2F%2Fexample.com",
            json!(null),
        ),
    ] {
        let (status, _, bytes) = call(&router, get(uri, cookie)).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            body(&bytes),
            json!({
                "authenticated": true, "devAccount": false, "username": "operator", "returnTo": redirect
            })
        );
        assert_eq!(fs::read(fixture.0.join(session_file)).unwrap(), original);
    }
    assert_eq!(
        call(&router, get("/api/agent/runs", cookie)).await.0,
        StatusCode::FORBIDDEN
    );
}

#[tokio::test]
async fn username_change_and_password_rejection_preserve_audit_and_rotate_epoch() {
    let fixture = Fixture::new();
    let epoch = "2026-10-02T06:00:00.000Z";
    fixture.credentials(epoch);
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64;
    fixture.file("state/panel-sessions.json", json!({ "version": 1, "sessions": [
        { "id": "web-id", "username": "operator", "createdAt": now, "lastUsedAt": now, "pwdEpoch": epoch },
        { "id": "cli-id", "client": "cli", "createdAt": now, "lastUsedAt": now, "pwdEpoch": epoch },
    ]}));
    let router = fixture.panel().router(Entry::Public);
    let web = "elysian_session=web-id";
    let (status, _, bytes) = call(&router, post("/api/auth/password",
        json!({"currentPassword": "test-credential", "newPassword": "testing-next", "confirmNewPassword": "other-next"}), web)).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body(&bytes)["error"], "两次输入的密码不一致");
    let audit = fs::read(fixture.0.join("logs/panel-password-audit.jsonl")).unwrap();
    let audit = body(&audit);
    assert_eq!(audit["actor"], "operator");
    assert_eq!(audit["result"], "failure");
    assert_eq!(audit["source"], "panel-http");
    assert_eq!(audit["reason"], "两次输入的密码不一致");
    let (status, headers, _) = call(
        &router,
        post(
            "/api/auth/username",
            json!({"currentPassword": "test-credential", "newUsername": "new_admin"}),
            web,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        headers[header::SET_COOKIE]
            .to_str()
            .unwrap()
            .contains("Max-Age=0")
    );
    assert_eq!(
        call(&router, get("/api/platform/memory", web)).await.0,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        call(
            &router,
            get("/api/platform/memory", "elysian_session=cli-id")
        )
        .await
        .0,
        StatusCode::UNAUTHORIZED
    );
    let credentials = body(&fs::read(fixture.0.join("config/panel-credentials.json")).unwrap());
    assert_eq!(credentials["username"], "new_admin");
    assert_eq!(credentials["passwordHash"], HASH);
    assert!(credentials["passwordChangedAt"].as_str().unwrap() > epoch);
}

#[tokio::test]
async fn spa_assets_preserve_gzip_head_etags_and_cache_scope() {
    let fixture = Fixture::new();
    let router = fixture.panel().router(Entry::Public);
    let (status, headers, data) = call(&router, get("/settings", "")).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(headers[header::CACHE_CONTROL], "no-cache");
    assert_eq!(data, b"<title>Elysian</title>");
    let mut gzip_req = get("/assets/app.js", "");
    gzip_req
        .headers_mut()
        .insert(header::ACCEPT_ENCODING, "gzip".parse().unwrap());
    let (status, gzip_headers, data) = call(&router, gzip_req).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(gzip_headers[header::CONTENT_ENCODING], "gzip");
    assert_eq!(
        gzip_headers[header::CACHE_CONTROL],
        "public, max-age=31536000, immutable"
    );
    assert_eq!(gzip_headers[header::VARY], "Accept-Encoding");
    assert_eq!(&data[..2], &[0x1f, 0x8b]);
    let mut check = get("/assets/app.js", "");
    check.headers_mut().extend([
        (header::ACCEPT_ENCODING, "gzip".parse().unwrap()),
        (header::IF_NONE_MATCH, gzip_headers[header::ETAG].clone()),
    ]);
    let (status, conditional_headers, data) = call(&router, check).await;
    assert_eq!(status, StatusCode::NOT_MODIFIED);
    assert_eq!(
        conditional_headers[header::ETAG],
        gzip_headers[header::ETAG]
    );
    assert!(conditional_headers.get(header::CONTENT_ENCODING).is_none() && data.is_empty());
    let mut head = get("/assets/app.js", "");
    *head.method_mut() = Method::HEAD;
    let (_, headers, data) = call(&router, head).await;
    assert_eq!(headers[header::CONTENT_LENGTH], "1024");
    assert_ne!(headers[header::ETAG], gzip_headers[header::ETAG]);
    assert!(data.is_empty());
}

#[tokio::test]
async fn existing_logs_query_by_cursor_escape_search_and_record_clear_attempts() {
    let fixture = Fixture::new();
    let data = fixture.0.join("data");
    fs::create_dir(&data).unwrap();
    let db = rusqlite::Connection::open(data.join("logs.sqlite")).unwrap();
    db.execute_batch(
        "CREATE TABLE runtime_logs (
            id INTEGER PRIMARY KEY AUTOINCREMENT, at TEXT NOT NULL, level TEXT NOT NULL,
            source TEXT NOT NULL, message TEXT NOT NULL, source_key TEXT UNIQUE, bytes INTEGER NOT NULL);
         INSERT INTO runtime_logs VALUES
         (100, '2026-09-23T00:00:02.000Z', 'info', 'go', 'ok %_ label', NULL, 10),
         (101, '2026-09-23T00:00:02.000Z', 'info', 'go', 'ok %_ recent', NULL, 12),
         (102, '2026-09-23T00:00:02.000Z', 'info', 'go', 'ok xx recent', NULL, 16);"
    ).unwrap();
    drop(db);
    let router = fixture
        .signed_panel()
        .with_logs(Logs::open(&fixture.0))
        .router(Entry::Public);
    let cookie = "elysian_session=web-id";
    let (status, headers, bytes) =
        call(&router, get("/api/logs/runtime?q=%25_&limit=1", cookie)).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(headers[header::CACHE_CONTROL], "no-store");
    let page = body(&bytes);
    assert_eq!(page["entries"][0]["id"], "101");
    assert_eq!(page["total"], 2);
    assert_eq!(page["truncated"], true);
    assert_eq!(page["storage"]["runtimeBytes"], 38);
    let (_, _, bytes) = call(
        &router,
        get(
            "/api/logs/runtime?q=%25_&before=2026-09-23T00:00:02.000Z&beforeId=101",
            cookie,
        ),
    )
    .await;
    let page = body(&bytes);
    assert_eq!(page["entries"][0]["id"], "100");
    assert_eq!(page["total"], 2);
    assert_eq!(page["truncated"], false);
    let (status, _, bytes) =
        call(&router, get("/api/logs/operation?category=docker", cookie)).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body(&bytes)["error"], "操作日志分类无效：docker");

    let request = post("/api/logs/runtime/clear", json!({}), "");
    assert_eq!(call(&router, request).await.0, StatusCode::UNAUTHORIZED);
    let mut denied = post("/api/logs/runtime/clear", json!({}), cookie);
    denied
        .headers_mut()
        .insert(header::ORIGIN, "http://example.com".parse().unwrap());
    assert_eq!(call(&router, denied).await.0, StatusCode::FORBIDDEN);
    let (status, _, bytes) =
        call(&router, post("/api/logs/runtime/clear", json!({}), cookie)).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body(&bytes)["cleared"]["rowCount"], 5);
    let (_, _, bytes) = call(
        &router,
        get("/api/logs/operation?result=failure&category=logs", cookie),
    )
    .await;
    let failures = body(&bytes);
    assert_eq!(failures["total"], 2);
    assert_eq!(failures["entries"][0]["httpStatus"], 403);
    assert_eq!(failures["entries"][1]["httpStatus"], 401);
}

#[tokio::test]
async fn shard_import_is_idempotent_and_login_audit_records_only_transport_metadata() {
    use axum::extract::ConnectInfo;
    use flate2::{Compression, write::GzEncoder};
    let fixture = Fixture::new();
    let pane = fixture.signed_panel();
    let shards = fixture.0.join("logs/platform/operation");
    fs::create_dir_all(&shards).unwrap();
    let archived = shards.join("operation-20260923T000000Z.jsonl.gz");
    let other = shards.join("operation-20260923T000001Z.jsonl.gz");
    let failed = shards.join("operation-20260923T000002Z.jsonl.gz");
    let not_a_shard = shards.join("operation-20260923T000000Z_1.jsonl");
    let mut encoder = GzEncoder::new(Vec::new(), Compression::fast());
    writeln!(encoder, "bad line").unwrap();
    writeln!(
        encoder,
        "{}",
        json!({
            "at": "2026-09-23T00:00:01.000Z", "seq": 2, "category": "auth", "result": "success",
            "action": "导入测试", "summary": "hello\n\t世界", "actor": "ignore-me"
        })
    )
    .unwrap();
    let gzip = encoder.finish().unwrap();
    fs::write(&archived, &gzip).unwrap();
    fs::write(&other, &gzip).unwrap();
    fs::write(&failed, &gzip[..gzip.len() - 5]).unwrap();
    fs::write(&not_a_shard, &gzip).unwrap();
    let router = pane.with_logs(Logs::open(&fixture.0)).router(Entry::Public);
    assert!(!archived.exists() && !other.exists());
    assert!(failed.exists() && not_a_shard.exists());
    let cookie = "elysian_session=web-id";
    let (_, _, bytes) = call(
        &router,
        get(
            "/api/logs/operation?q=%E5%AF%BC%E5%85%A5%E6%B5%8B%E8%AF%95",
            cookie,
        ),
    )
    .await;
    let output = body(&bytes);
    assert_eq!(output["total"], 1);
    assert_eq!(output["entries"][0]["summary"], "hello 世界");
    assert!(output["entries"][0].get("actor").is_none());
    let mut attempt = post(
        "/api/auth/login",
        json!({
            "username": "operator", "password": "fake-sensitive-secret"
        }),
        "",
    );
    attempt.extensions_mut().insert(ConnectInfo(
        "172.21.0.4:5000".parse::<std::net::SocketAddr>().unwrap(),
    ));
    attempt
        .headers_mut()
        .insert(header::USER_AGENT, "fixture-agent".parse().unwrap());
    attempt
        .headers_mut()
        .insert("x-forwarded-for", "203.0.113.8".parse().unwrap());
    assert_eq!(call(&router, attempt).await.0, StatusCode::UNAUTHORIZED);
    let (_, _, bytes) = call(&router, get("/api/logs/login?status=failure", cookie)).await;
    let page = body(&bytes);
    assert_eq!(page["entries"][0]["ip"], "172.21.0.4");
    assert_eq!(page["entries"][0]["location"], "内网");
    assert_eq!(page["entries"][0]["userAgent"], "fixture-agent");
    assert!(page.get("storage").is_none());
    let db = fs::read(fixture.0.join("data/logs.sqlite")).unwrap();
    assert!(!String::from_utf8_lossy(&db).contains("fake-sensitive-secret"));
    assert!(!String::from_utf8_lossy(&db).contains("203.0.113.8"));
}

#[tokio::test]
async fn dependency_probe_preserves_missing_state_no_store_and_shared_limit() {
    let fixture = Fixture::new();
    // Darwin's AF_UNIX address is shorter than a typical macOS temp path.
    let sockets = Path::new("/tmp").join(fixture.0.file_name().unwrap());
    let panel = fixture.signed_panel().with_dependencies(Dependencies::new(
        sockets.join("d.sock"),
        sockets.join("c.sock"),
    ));
    let public = panel.router(Entry::Public);
    let private = panel.router(Entry::Private);
    let cookie = "elysian_session=web-id";
    let route = "/api/platform/dependencies";
    assert_eq!(
        call(&public, get(route, "")).await.0,
        StatusCode::UNAUTHORIZED
    );
    let mut head = get(route, cookie);
    *head.method_mut() = Method::HEAD;
    assert_eq!(call(&public, head).await.0, StatusCode::METHOD_NOT_ALLOWED);
    for count in 0..30 {
        let entry = if count % 2 == 0 { &public } else { &private };
        let (status, headers, bytes) = call(entry, get(route, cookie)).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(headers[header::CACHE_CONTROL], "no-store");
        assert_eq!(
            body(&bytes),
            json!({
                "docker": {"state": "missing", "detail": "Docker 未安装或未接通"},
                "caddy": {"state": "missing", "detail": "宿主未提供 Caddy 管理通道"}
            })
        );
    }
    let (status, headers, bytes) = call(&public, get(route, cookie)).await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
    assert!(
        (1..=60).contains(
            &headers[header::RETRY_AFTER]
                .to_str()
                .unwrap()
                .parse::<u64>()
                .unwrap()
        )
    );
    assert_eq!(body(&bytes)["error"], "依赖检测请求过于频繁，请稍后再试");
}

#[tokio::test]
async fn emit_log_receipts_for_go_replay() {
    #[derive(serde::Deserialize)]
    struct Case {
        name: String,
        path: String,
    }
    let cases: Vec<Case> = serde_json::from_str(include_str!("../../compat/logs.json")).unwrap();
    let fixture = Fixture::new();
    let panel = fixture.signed_panel();
    let logs = Logs::open(&fixture.0);
    let conn = rusqlite::Connection::open(fixture.0.join("data/logs.sqlite")).unwrap();
    conn.execute_batch(include_str!("../../compat/log-seed.sql"))
        .unwrap();
    drop(conn);
    let router = panel.with_logs(logs).router(Entry::Public);
    for case in cases {
        let (status, _, data) = call(&router, get(&case.path, "elysian_session=web-id")).await;
        let receipt = json!({ "status": status.as_u16(), "body": body(&data) });
        println!("logs-receipt {} {receipt}", case.name);
    }
}

#[tokio::test]
#[ignore = "requires a database written by the isolated Go compatibility runner"]
async fn log_storage_interop() {
    let root = Path::new("/tmp/elysian-log-interop");
    assert!(root.join("data/logs.sqlite").is_file());
    let fixture = Fixture::new();
    let logs = Logs::open(root);
    let router = fixture
        .signed_panel()
        .with_logs(logs.clone())
        .router(Entry::Public);
    for (path, property, value) in [
        ("runtime?q=written+by+Go", "message", "written by Go"),
        (
            "operation?result=success",
            "action",
            "Go compatibility fixture",
        ),
        ("login?status=success", "userAgent", "go-fixture"),
    ] {
        let (status, _, data) = call(
            &router,
            get(&format!("/api/logs/{path}"), "elysian_session=web-id"),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let output = body(&data);
        assert_eq!(output["total"], 1);
        assert_eq!(output["entries"][0]["id"], "1");
        assert_eq!(output["entries"][0][property], value);
    }

    logs.runtime("info", "interop", "written by Rust");
    let mut login = post(
        "/api/auth/login",
        json!({"username": "operator", "password": "incorrect"}),
        "",
    );
    login.extensions_mut().insert(axum::extract::ConnectInfo(
        "192.0.2.21:4000".parse::<std::net::SocketAddr>().unwrap(),
    ));
    login
        .headers_mut()
        .insert(header::USER_AGENT, "rust-fixture".parse().unwrap());
    assert_eq!(call(&router, login).await.0, StatusCode::UNAUTHORIZED);
}

#[derive(serde::Deserialize)]
struct DockerCase {
    name: String,
    endpoint: String,
    #[serde(default)]
    method: Option<String>,
    #[serde(default)]
    body: Value,
    responses: std::collections::HashMap<String, EngineReply>,
}

#[derive(serde::Deserialize)]
struct EngineReply {
    status: u16,
    #[serde(default = "empty_engine_reply")]
    body: Box<serde_json::value::RawValue>,
    #[serde(default)]
    text: Option<String>,
    #[serde(default)]
    repeat: usize,
    #[serde(default)]
    request_body: Option<Value>,
}

fn empty_engine_reply() -> Box<serde_json::value::RawValue> {
    serde_json::value::RawValue::from_string("null".into()).unwrap()
}

fn docker_cases() -> Vec<DockerCase> {
    serde_json::from_str(include_str!("../../compat/docker-views.json")).unwrap()
}

struct EngineFixture {
    path: PathBuf,
    handler: tokio::task::JoinHandle<()>,
    unexpected: std::sync::Arc<std::sync::Mutex<Vec<String>>>,
}
impl EngineFixture {
    fn start(case: DockerCase) -> Self {
        use std::sync::{Arc, Mutex};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let mut entropy = [0; 12];
        getrandom::fill(&mut entropy).unwrap();
        // Keep the name within sockaddr_un.sun_path even on macOS.
        let dir = Path::new("/tmp").join(format!(
            "ely-docker-{}",
            &elysian_panel::tools::digest(&entropy)[..24]
        ));
        fs::create_dir(&dir).unwrap();
        let path = dir.join("engine.sock");
        let listener = tokio::net::UnixListener::bind(&path).unwrap();
        let responses = Arc::new(case.responses);
        let unexpected = Arc::new(Mutex::new(Vec::new()));
        let unexpected_requests = unexpected.clone();
        let handler = tokio::spawn(async move {
            let mut tasks = tokio::task::JoinSet::new();
            loop {
                tokio::select! {
                    Some(result)=tasks.join_next()=>result.unwrap(),
                    accepted=listener.accept()=>{
                        let (mut socket,_)=accepted.unwrap();
                        let responses=responses.clone();
                        let unexpected=unexpected_requests.clone();
                        tasks.spawn(async move {
                            let mut header=Vec::new();
                            while !header.ends_with(b"\r\n\r\n") && header.len()<8192 {
                                let Ok(byte)=socket.read_u8().await else{return;};
                                header.push(byte);
                            }
                            let text=std::str::from_utf8(&header).unwrap();
                            let mut parts=text.split_ascii_whitespace();
                            let method=parts.next().unwrap();
                            let uri=parts.next().unwrap();
                            let key=if method=="GET"{uri.to_owned()}else{format!("{method} {uri}")};
                            let (status,body)=if let Some(reply)=responses.get(&key){
                                if let Some(expected) = &reply.request_body {
                                    let length = text.lines().find_map(|line| {
                                        let (name, value) = line.split_once(':')?;
                                        name.eq_ignore_ascii_case("content-length")
                                            .then(|| value.trim().parse::<usize>().unwrap())
                                    }).unwrap_or_default();
                                    assert!(length <= 64 * 1024);
                                    let mut request_body = vec![0; length];
                                    socket.read_exact(&mut request_body).await.unwrap();
                                    let content_type = text.lines().find_map(|line| {
                                        let (name, value) = line.split_once(':')?;
                                        name.eq_ignore_ascii_case("content-type").then(|| value.trim())
                                    });
                                    if serde_json::from_slice::<Value>(&request_body).ok().as_ref() != Some(expected)
                                        || content_type != Some("application/json") {
                                        unexpected.lock().unwrap().push(format!("Engine request JSON differs for {key}"));
                                    }
                                }
                                let raw=reply.text.as_deref().unwrap_or_else(||reply.body.get());
                                let body=if reply.repeat==0 {raw.to_owned()}
                                else {format!("[{}]",vec![raw;reply.repeat].join(","))};
                                (reply.status,body)
                            } else {
                                match key.as_str() {
                                    "/v1.41/version"=>(200,r#"{"ApiVersion":"1.52"}"#.into()),
                                    "/v1.41/containers/json?all=1"|"/v1.41/images/json"=>(200,"[]".into()),
                                    _=>{
                                        unexpected.lock().unwrap().push(key);
                                        (404,"{}".into())
                                    }
                                }
                            };
                            let (length, body) = if matches!(status, 204 | 304) { (String::new(), "") } else { (format!("Content-Length: {}\r\n", body.len()), body.as_str()) };
                            let response=format!("HTTP/1.1 {status} Fixture\r\nContent-Type: application/json\r\n{length}Connection: close\r\n\r\n{body}");
                            let _=socket.write_all(response.as_bytes()).await;
                        });
                    }
                }
            }
        });
        Self {
            path,
            handler,
            unexpected,
        }
    }

    async fn discover(&self) -> elysian_panel::docker::Docker {
        use elysian_panel::docker::{Docker, Mode, Policy};
        Docker::discover(
            Mode::Host,
            self.path.clone(),
            Policy {
                mount_root: "/srv/fixture".into(),
                reserved_ports: [22, 48100, 48101],
            },
        )
        .await
    }

    fn assert_expected(&self) {
        assert!(
            self.unexpected.lock().unwrap().is_empty(),
            "{:?}",
            self.unexpected
        );
    }
}
impl Drop for EngineFixture {
    fn drop(&mut self) {
        self.handler.abort();
        let _ = fs::remove_file(&self.path);
        let _ = fs::remove_dir(self.path.parent().unwrap());
    }
}

#[tokio::test]
async fn docker_view_receipts_match_frozen_go() {
    let panel = Fixture::new();
    let baseline: std::collections::HashMap<String, Value> =
        serde_json::from_str(include_str!("../../compat/docker-views-expected.json")).unwrap();
    for case in docker_cases() {
        let name = case.name.clone();
        let mode = if name.starts_with("container-create-") {
            elysian_panel::docker::Mode::Container
        } else {
            elysian_panel::docker::Mode::Host
        };
        let endpoint = format!("/api/docker{}", case.endpoint);
        let request = match case.method.as_deref() {
            Some("POST") => post(&endpoint, case.body.clone(), "elysian_session=web-id"),
            Some("DELETE") => {
                let mut request = get(&endpoint, "elysian_session=web-id");
                *request.method_mut() = Method::DELETE;
                request
                    .headers_mut()
                    .insert(header::ORIGIN, format!("http://{HOST}").parse().unwrap());
                request
            }
            None => get(&endpoint, "elysian_session=web-id"),
            Some(method) => panic!("unknown fixture method {method}"),
        };
        let engine = EngineFixture::start(case);
        let docker = elysian_panel::startup::discover_docker(
            mode,
            engine.path.clone(),
            elysian_panel::docker::Policy {
                mount_root: "/srv/fixture".into(),
                reserved_ports: [22, 48100, 48101],
            },
            &panel.0,
        )
        .await;
        let router = panel
            .signed_panel()
            .with_docker(docker)
            .router(Entry::Public);
        let (status, _, body) = call(&router, request).await;
        let body: Value = if body.is_empty() {
            Value::Null
        } else {
            serde_json::from_slice(&body).unwrap()
        };
        let receipt = json!({"status":status.as_u16(),"body":body});
        assert_eq!(receipt, baseline[&name], "Docker case {name}");
        println!("docker-views-receipt {name} {receipt}");
        engine.assert_expected();
    }
}

#[tokio::test]
async fn docker_mutations_respect_auth_maintenance_provision_records_and_audit() {
    use elysian_panel::docker::{Mode, Policy};
    use std::os::unix::fs::PermissionsExt;

    const COOKIE: &str = "elysian_session=web-id";
    const ID: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    const REQUEST_ID: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
    let fixture = Fixture::new();
    let mut case = docker_cases()
        .into_iter()
        .find(|case| case.name == "container-start-alias-readback")
        .unwrap();
    case.responses
        .retain(|route, _| route.ends_with("/app/json"));
    let engine = EngineFixture::start(case);
    let docker = elysian_panel::startup::discover_docker(
        Mode::Host,
        engine.path.clone(),
        Policy {
            mount_root: "/srv".into(),
            reserved_ports: [22, 48100, 48101],
        },
        &fixture.0,
    )
    .await;
    let router = fixture
        .signed_panel()
        .with_docker(docker)
        .with_maintenance(Maintenance::new(&fixture.0))
        .with_logs(Logs::open(&fixture.0))
        .router(Entry::Public);
    let endpoint = "/api/docker/containers/app/start";
    assert_eq!(
        call(&router, post(endpoint, json!({}), "")).await.0,
        StatusCode::UNAUTHORIZED
    );

    let mut cross_origin = post(endpoint, json!({}), COOKIE);
    cross_origin
        .headers_mut()
        .insert(header::ORIGIN, "http://outside.test".parse().unwrap());
    assert_eq!(call(&router, cross_origin).await.0, StatusCode::FORBIDDEN);

    const MAINTENANCE: &str = "state/panel-maintenance/0123456789abcdef0123456789abcdef.json";
    fixture.file(
        MAINTENANCE,
        json!({
            "id":"0123456789abcdef0123456789abcdef", "kind":"update", "state":"running",
            "oldPorts":{"frontendPort":48100,"backendPort":48101},
            "newPorts":{"frontendPort":48100,"backendPort":48101}
        }),
    );
    let (_, _, response) = call(&router, post(endpoint, json!({}), COOKIE)).await;
    assert_eq!(
        serde_json::from_slice::<Value>(&response).unwrap()["error"],
        "面板正在维护，暂不能修改配置或执行部署"
    );
    fs::remove_file(fixture.0.join(MAINTENANCE)).unwrap();

    let id = elysian_panel::tools::digest(format!("database-provision:{REQUEST_ID}").as_bytes());
    let directory = fixture.0.join("state/agent-database-provisions");
    let path = format!("state/agent-database-provisions/{id}.json");
    let task = json!({
        "id":id,"requestId":REQUEST_ID,"target":"mysql/8/app","instanceName":"app",
        "digest":ID,"state":"running","stage":"dispatched",
        "result":{"instanceName":"app","database":"tenant"}
    });
    fixture.file(&path, task.clone());
    fs::set_permissions(&directory, fs::Permissions::from_mode(0o700)).unwrap();
    let (status, _, response) = call(&router, post(endpoint, json!({}), COOKIE)).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(
        serde_json::from_slice::<Value>(&response).unwrap()["error"],
        "该实例已有进行中或结果未确认的部署，请先核实部署结果"
    );
    let recovered: Value =
        serde_json::from_slice(&fs::read(fixture.0.join(&path)).unwrap()).unwrap();
    assert_eq!(recovered["state"], "unknown");
    assert_eq!(recovered["errorCode"], "database-provision-interrupted");
    assert_eq!(recovered["result"], task["result"]);
    assert_eq!(recovered["stage"], task["stage"]);

    fs::set_permissions(fixture.0.join(path), fs::Permissions::from_mode(0o644)).unwrap();
    assert_eq!(
        call(&router, post(endpoint, json!({}), COOKIE)).await.0,
        StatusCode::INTERNAL_SERVER_ERROR
    );
    let (_, _, bytes) = call(
        &router,
        get("/api/logs/operation?category=containers", COOKIE),
    )
    .await;
    let audit: Value = serde_json::from_slice(&bytes).unwrap();
    let rows = audit["entries"].as_array().unwrap();
    assert_eq!(rows.len(), 5);
    assert!(rows.iter().all(|row| row["action"] == "启动容器"
        && row["target"] == "容器 app"
        && row["result"] == "failure"));
    engine.assert_expected();
}

#[tokio::test]
async fn docker_create_audit_preserves_name_and_image_without_arguments_or_environment() {
    use elysian_panel::docker::{Mode, Policy};

    const COOKIE: &str = "elysian_session=web-id";
    let fixture = Fixture::new();
    let case = docker_cases()
        .into_iter()
        .find(|case| case.name == "container-create-engine-body-and-readback")
        .unwrap();
    let payload = case.body.clone();
    let image_id = payload["imageId"].as_str().unwrap();
    let engine = EngineFixture::start(case);
    let docker = elysian_panel::startup::discover_docker(
        Mode::Container,
        engine.path.clone(),
        Policy {
            mount_root: "/srv".into(),
            reserved_ports: [22, 48100, 48101],
        },
        &fixture.0,
    )
    .await;
    let router = fixture
        .signed_panel()
        .with_docker(docker)
        .with_maintenance(Maintenance::new(&fixture.0))
        .with_logs(Logs::open(&fixture.0))
        .router(Entry::Public);
    let status = call(
        &router,
        post("/api/docker/containers", payload.clone(), COOKIE),
    )
    .await
    .0;
    assert_eq!(status, StatusCode::CREATED);
    let (_, _, bytes) = call(
        &router,
        get("/api/logs/operation?category=containers", COOKIE),
    )
    .await;
    let audit: Value = serde_json::from_slice(&bytes).unwrap();
    let rows = audit["entries"].as_array().unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["action"], "创建容器");
    assert_eq!(rows[0]["target"], "app");
    assert_eq!(rows[0]["summary"], format!("镜像 {image_id}"));
    assert_eq!(rows[0]["result"], "success");
    assert!(!String::from_utf8_lossy(&bytes).contains("DEMO"));
    assert!(!String::from_utf8_lossy(&bytes).contains("$literal"));
    engine.assert_expected();
}

#[tokio::test]
async fn docker_views_use_existing_auth_origin_and_mode_guards() {
    use elysian_panel::docker::{Docker, Mode, Policy};
    let panel = Fixture::new();
    let engine = EngineFixture::start(
        docker_cases()
            .into_iter()
            .find(|case| case.name == "engine-status")
            .unwrap(),
    );
    let ready = panel
        .signed_panel()
        .with_docker(engine.discover().await)
        .router(Entry::Public);
    let (unauthorized, _, _) = call(&ready, get("/api/docker/status", "")).await;
    assert_eq!(unauthorized, StatusCode::UNAUTHORIZED);
    let (status, _, body) = call(
        &ready,
        get("/api/docker/registry-presets", "elysian_session=web-id"),
    )
    .await;
    let presets: Value = serde_json::from_slice(&body).unwrap();
    let frozen: Value = serde_json::from_str(include_str!(
        "../../../../packages/foundation/contracts/src/container/registry-presets.json"
    ))
    .unwrap();
    assert_eq!(status, StatusCode::OK);
    assert_eq!(presets, frozen);
    let req = Request::builder()
        .method(Method::POST)
        .uri("/api/docker/status")
        .header(header::HOST, HOST)
        .header(header::COOKIE, "elysian_session=web-id")
        .header(header::ORIGIN, "http://untrusted.example")
        .body(Body::empty())
        .unwrap();
    let (forbidden, _, _) = call(&ready, req).await;
    assert_eq!(forbidden, StatusCode::FORBIDDEN);
    let (fallback, _, _) = call(
        &ready,
        post("/api/docker/status", json!({}), "elysian_session=web-id"),
    )
    .await;
    assert_eq!(fallback, StatusCode::NOT_FOUND);
    let demo = Docker::discover(
        Mode::Demo,
        engine.path.clone(),
        Policy {
            mount_root: "/srv".into(),
            reserved_ports: [22, 48100, 48101],
        },
    )
    .await;
    let demo = panel.signed_panel().with_docker(demo).router(Entry::Single);
    let (unavailable, _, body) =
        call(&demo, get("/api/docker/anything", "elysian_session=web-id")).await;
    assert_eq!(unavailable, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(
        serde_json::from_slice::<Value>(&body).unwrap()["error"],
        "真实容器管理仅在 Docker 容器内可用"
    );
    engine.assert_expected();
}

#[tokio::test]
async fn firewall_published_ports_read_the_live_engine_after_failed_discovery() {
    use elysian_panel::docker::{Docker, Mode, Policy};

    const ENDPOINT: &str = "/api/security/firewall/docker-ports";
    const COOKIE: &str = "elysian_session=web-id";
    let id = "a".repeat(64);
    let engine = EngineFixture::start(serde_json::from_value(json!({
        "name": "firewall-published-ports", "endpoint": ENDPOINT,
        "responses": {
            "/v1.41/version": {"status": 503},
            "/v1.41/containers/json": {"status": 200, "body": [{
                "Id": id, "Names": ["/fixture"],
                "Ports": [
                    {"IP": "0.0.0.0", "PublicPort": 8080, "PrivatePort": 80, "Type": "tcp"},
                    {"IP": "0.0.0.0", "PublicPort": 8080, "PrivatePort": 80, "Type": "tcp"},
                    {"IP": "0:0:0:0:0:0:0:1", "PublicPort": 5353, "PrivatePort": 53, "Type": "udp"},
                    {"PrivatePort": 443, "Type": "tcp"}
                ]
            }]}
        }
    })).unwrap());
    let docker = Docker::discover(
        Mode::Container,
        engine.path.clone(),
        Policy {
            mount_root: "/srv".into(),
            reserved_ports: [22, 48100, 48101],
        },
    )
    .await;
    assert!(docker.service().is_none());
    let panel = Fixture::new();
    let router = panel
        .signed_panel()
        .with_docker(docker)
        .router(Entry::Single);
    assert_eq!(
        call(&router, get(ENDPOINT, "")).await.0,
        StatusCode::UNAUTHORIZED
    );
    let (status, _, bytes) = call(&router, get(ENDPOINT, COOKIE)).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        body(&bytes),
        json!({
            "inventory": "ready", "guard": {"state": "unsupported", "kernelVerified": false},
            "ports": [
                {"containerId": id, "containerName": "fixture", "hostIp": "::1", "hostPort": 5353, "containerPort": 53, "protocol": "udp"},
                {"containerId": id, "containerName": "fixture", "hostIp": "0.0.0.0", "hostPort": 8080, "containerPort": 80, "protocol": "tcp"}
            ]
        })
    );
    engine.assert_expected();
    drop(engine);
    let (status, _, bytes) = call(&router, get(ENDPOINT, COOKIE)).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        body(&bytes),
        json!({
            "inventory": "unavailable", "ports": [], "guard": {"state": "unsupported", "kernelVerified": false}
        })
    );
    let demo = panel.signed_panel().router(Entry::Single);
    assert_eq!(
        call(&demo, get(ENDPOINT, COOKIE)).await.0,
        StatusCode::SERVICE_UNAVAILABLE
    );
}

#[tokio::test]
async fn real_worker_uses_shared_docker_views_without_exposing_container_secrets() {
    use elysian_agent_worker::process::{Options, Worker};
    use elysian_panel::{
        harness::{
            batch::{self, runtime::BatchRuntime},
            sessionstore::{ReadView, SessionStore, sqlite::SqliteStore},
            state::batch::{BatchInput, BatchLimits, BatchStep},
        },
        startup::DockerBatchTools,
    };
    use std::{sync::Arc, time::Duration};
    use tokio_util::sync::CancellationToken;
    let mut cases = docker_cases();
    let mut containers = cases.remove(
        cases
            .iter()
            .position(|case| case.name == "container-ordered")
            .unwrap(),
    );
    let images = cases.remove(
        cases
            .iter()
            .position(|case| case.name == "image-tag-and-digest")
            .unwrap(),
    );
    containers.responses.extend(images.responses);
    let engine = EngineFixture::start(containers);
    let fixture = Fixture::new();
    let store = Arc::new(SqliteStore::open(&fixture.0.join("data/harness.sqlite")).unwrap());
    let runtime = BatchRuntime::open(
        store.clone(),
        Arc::new(DockerBatchTools::new(
            engine.discover().await,
            Some(Maintenance::new(&fixture.0)),
        )),
    )
    .unwrap();
    let cancel = CancellationToken::new();
    let payload = BatchInput {
        request_id: "integrated-docker".into(),
        kind: "tool-batch".into(),
        steps: [
            "docker_containers_list",
            "docker_images_list",
            "docker_policy_view",
            "docker_self_container",
        ]
        .into_iter()
        .map(|tool| BatchStep {
            tool: tool.into(),
            args: None,
        })
        .collect(),
    };
    let accepted =
        batch::submit(&*store, &cancel, payload, BatchLimits::default(), Ok(())).unwrap();
    let run: Value = serde_json::from_str(accepted.accepted.run.get()).unwrap();
    let id = run["id"].as_str().unwrap();
    let path = std::env::var_os("ELYSIAN_TEST_CANDIDATE")
        .unwrap_or_else(|| env!("CARGO_BIN_EXE_elysian-candidate").into());
    let mut worker = Worker::spawn(
        &cancel,
        Options {
            path: path.into(),
            args: vec!["__agent-worker".into()],
            handshake_timeout: Duration::from_secs(5),
        },
    )
    .await
    .unwrap();
    assert_eq!(
        runtime
            .run_next(&mut worker, &cancel)
            .await
            .unwrap()
            .as_deref(),
        Some(id)
    );
    let run: Value = serde_json::from_str(store.run(id).unwrap().unwrap().get()).unwrap();
    assert_eq!(run["status"], "succeeded");
    let results = store.run_calls(id, "", 0).unwrap().items;
    assert_eq!(results.len(), 4);
    let documents = results
        .iter()
        .map(|raw| serde_json::from_str::<Value>(raw.get()).unwrap())
        .collect::<Vec<_>>();
    let first = &documents[0]["result"][0];
    assert_eq!(first["name"], "web-1");
    assert_eq!(first["ports"][0]["containerPort"], 443);
    assert_eq!(first["ports"][0]["hostIp"], "0.0.0.0");
    for field in ["env", "command", "volumes", "removeBlockedReason"] {
        assert!(first.get(field).is_none());
    }
    assert!(!results[0].get().contains("fixture-secret"));
    assert_eq!(documents[1]["result"][0]["name"], "app");
    assert_eq!(
        documents[2]["result"]["reserved_ports"],
        json!([22, 48100, 48101])
    );
    assert_eq!(documents[3]["result"]["identified"], false);
    engine.assert_expected();
    store
        .await_replicated(store.committed_watermark().unwrap(), &cancel)
        .await
        .unwrap();
    worker.close().await;
}

#[tokio::test]
async fn agent_chat_sessions_preserve_fixed_revisions_busy_guards_and_activity_cursors() {
    use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
    use elysian_agent_worker::process::Options;
    use elysian_panel::{
        docker::{Docker, Mode, Policy},
        harness::{
            batch::pool::BatchPool,
            model::Store,
            sessionstore::{SessionStore, sqlite::SqliteStore},
        },
        startup::DockerBatchTools,
    };
    use std::{sync::Arc, time::Duration};

    const COOKIE: &str = "elysian_session=web-id";
    const SESSIONS: &str = "/api/agent/sessions";
    let fixture = Fixture::new();
    let profiles = Store::open(&fixture.0.join("config/agent/models.json")).unwrap();
    let path = fixture.0.join("data/harness.sqlite");
    let store = Arc::new(SqliteStore::open(&path).unwrap());
    let tools = Docker::discover(
        Mode::Demo,
        fixture.0.join("absent.sock"),
        Policy {
            mount_root: "/srv".into(),
            reserved_ports: [22, 48100, 48101],
        },
    )
    .await;
    let pool = BatchPool::open(
        store.clone(),
        Arc::new(DockerBatchTools::new(tools, None)),
        Options {
            path: fixture.0.join("unused-worker"),
            args: vec![],
            handshake_timeout: Duration::from_secs(1),
        },
        Default::default(),
        Arc::new(|| Box::pin(async { Ok(Box::new(()) as Box<dyn Send>) })),
    )
    .unwrap();
    let router = fixture
        .signed_panel()
        .with_agent(pool.service())
        .with_model_profiles(profiles)
        .router(Entry::Public);
    let body = |bytes: &[u8]| {
        assert!(!String::from_utf8_lossy(bytes).contains("session-fixture-key"));
        serde_json::from_slice::<Value>(bytes).unwrap()
    };
    let add_profile = |model: &str, active: bool, supports_tools: bool| {
        post(
            "/api/agent/model-profiles",
            json!({
                "provider":"openai-compatible","apiFormat":"responses","baseUrl":"https://models.example/v1",
                "model":model,"contextTokens":8192,"outputTokens":1024,"active":active,"credential":"session-fixture-key",
                "capabilities":{"text":true,"tools":supports_tools,"source":"fixture"}
            }),
            COOKIE,
        )
    };
    let mut models = Vec::new();
    for (name, active, tools) in [
        ("a", true, true),
        ("b", true, true),
        ("inactive", false, true),
        ("text-only", true, false),
    ] {
        let (status, _, bytes) = call(&router, add_profile(name, active, tools)).await;
        assert_eq!(status, StatusCode::CREATED);
        models.push(body(&bytes));
    }
    let a = &models[0]["id"];
    let b = &models[1]["id"];
    for (i, want, code) in [
        (2, StatusCode::CONFLICT, "profile-inactive"),
        (3, StatusCode::BAD_REQUEST, "model-capability"),
    ] {
        let (status, _, bytes) = call(
            &router,
            post(
                SESSIONS,
                json!({"modelProfileId":models[i]["id"],"modelRevision":1}),
                COOKIE,
            ),
        )
        .await;
        assert_eq!(status, want);
        assert_eq!(body(&bytes)["code"], code);
    }
    let mut ids = Vec::new();
    for (title, expected) in [("  第一条 ", "第一条"), (" ", "新会话")] {
        let (status, headers, bytes) = call(
            &router,
            post(
                SESSIONS,
                json!({"title":title,"modelProfileId":a,"modelRevision":1}),
                COOKIE,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED);
        let created = body(&bytes);
        let id = created["id"].as_str().unwrap();
        assert_eq!(
            headers[header::LOCATION].to_str().unwrap(),
            format!("{SESSIONS}/{id}")
        );
        assert_eq!(created["title"], expected);
        assert_eq!(created["lastSeq"], "0");
        ids.push(id.to_owned());
    }
    let target = format!("{SESSIONS}/{}", ids[0]);
    let edit = |suffix: &str, value: Value| {
        let mut request = post(&format!("{target}/{suffix}"), value, COOKIE);
        *request.method_mut() = Method::PUT;
        request
    };
    let (status, _, bytes) = call(
        &router,
        edit("model", json!({"modelProfileId":b,"modelRevision":1})),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let switched = body(&bytes);
    assert_eq!(switched["modelChange"]["before"]["id"], *a);
    assert_eq!(switched["modelChange"]["after"]["id"], *b);
    let (status, _, bytes) = call(&router, edit("title", json!({"title":" 已改名 "}))).await;
    assert_eq!(status, StatusCode::OK);
    let renamed = body(&bytes);
    assert_eq!(renamed["lastActivityAt"], switched["lastActivityAt"]);
    assert_eq!(renamed["title"], "已改名");
    assert!(renamed.get("modelChange").is_none());
    store
        .update(&tokio_util::sync::CancellationToken::new(), &mut |tx| {
            for (i, id) in ids.iter().enumerate() {
                let mut session = tx.session(id)?.unwrap();
                session.last_activity_at = "1970-01-01T00:00:00.999996001Z".into();
                if i == 0 {
                    session.active_workflow_id = "fixture-workflow".into();
                    session.last_seq = "2".into();
                }
                tx.save_session(&session)?;
            }
            Ok(())
        })
        .unwrap();
    let (status, _, bytes) = call(
        &router,
        edit("model", json!({"modelProfileId":a,"modelRevision":1})),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(body(&bytes)["code"], "session-busy");
    let (status, _, bytes) = call(&router, get(&target, COOKIE)).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body(&bytes)["modelProfileId"], *b);

    let db = rusqlite::Connection::open(&path).unwrap();
    let session_id = ids[0].as_str();
    let thumbnail = base64::engine::general_purpose::STANDARD
        .decode("iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mP8/x8AAwMCAO+aYgAAAABJRU5ErkJggg==")
        .unwrap();
    let now = time::OffsetDateTime::now_utc()
        .format(&time::format_description::well_known::Rfc3339)
        .unwrap();
    for (id, owner) in [("bound-image", Some(session_id)), ("draft-image", None)] {
        let created_at = if owner.is_some() {
            "2026-10-01T00:00:00Z"
        } else {
            &now
        };
        db.execute(
            "INSERT INTO agent_attachments(id,session_id,mime_type,bytes,width,height,name,created_at,content)
             VALUES(?1,?2,'image/png',?3,1,1,'fixture.png',?4,?5)",
            rusqlite::params![id, owner, i64::try_from(thumbnail.len()).unwrap(), created_at, thumbnail],
        ).unwrap();
    }
    for (seq, superseded) in [(1, ""), (2, "replacement-run")] {
        let id = format!("historical-{seq}");
        let task = json!({"id":id,"requestId":id,"kind":"agent","driverVersion":"v2","sessionId":session_id,
            "goal":"当前任务目标","createdAt":"2026-10-01T00:00:00Z","steps":null});
        db.execute(
            "INSERT INTO tasks(id,request_id,input,document,session_id) VALUES(?1,?1,'{}',?2,?3)",
            (&id, task.to_string(), session_id),
        )
        .unwrap();
        let run = json!({"id":id,"sessionId":session_id,"taskId":id,"status":"succeeded","memoryStatus":"updated",
            "model":{"id":a,"revision":1,"model":"original","service":{"name":"旧服务"}},
            "selection":{"reasoningLevel":"high"}, "supersededByRunId":superseded});
        db.execute("INSERT INTO runs(id,task_id,state,created_at,document,request_id,session_id) VALUES(?1,?1,'succeeded','2026-10-01T00:00:00Z',?2,?1,?3)", (&id, run.to_string(), session_id)).unwrap();
        let message = json!({"id":id,"runId":id,"taskId":id,"sessionId":session_id,"seq":seq.to_string(),
            "role":"assistant","content":"历史答复","createdAt":"2026-10-01T00:00:00Z"});
        db.execute("INSERT INTO messages(id,session_id,task_id,run_id,seq,role,document) VALUES(?1,?2,?1,?1,?3,'assistant',?4)", (&id, session_id, seq, message.to_string())).unwrap();
    }
    db.execute(
        "INSERT INTO context_exclusions(kind,id) VALUES('message','historical-1')",
        [],
    )
    .unwrap();
    for revision in [1, 2] {
        let memory = json!({"taskId":"historical-1","revision":revision,"objective":"旧目标",
            "updatedAt":"2026-10-01T00:00:00Z","coverage":{"runNumber":1,"eventSeq":"2"},
            "constraints":[],"facts":[{"text":"核对完毕","sources":[{"runId":"historical-1","eventSeq":"2"}]}],
            "todos":[],"openQuestions":[],"summary":"历史摘要"});
        db.execute(
            "INSERT INTO working_memories(task_id,revision,document) VALUES('historical-1',?,?)",
            (revision, memory.to_string()),
        )
        .unwrap();
    }
    db.execute(
        "INSERT INTO context_exclusions(kind,id) VALUES('memory','historical-1:1')",
        [],
    )
    .unwrap();
    for index in [0, 2] {
        let id = format!("model-request-{index}");
        let record = format!(
            r#"{{"id":"{id}","runId":"historical-1","index":{index},"purpose":"inference","status":"succeeded","startedAt":"2026-10-01T00:00:00Z","contextRefs":[],"response":{{"content":"","toolCalls":[{{"id":"call-a","name":"lookup","arguments":{{"large":9007199254740993,"exact":1.000e-14}}}}],"finishReason":"tool_calls","usage":{{}}}},"historySeq":"1","ignoredField":"fixture-private-field"}}"#
        );
        db.execute("INSERT INTO model_requests(id,run_id,request_index,state,document) VALUES(?1,'historical-1',?2,'succeeded',?3)", (&id, index, record)).unwrap();
    }
    db.execute_batch(r#"
        UPDATE runs SET state='waiting-approval',document=json_set(document,'$.status','waiting-approval')
          WHERE id='historical-2';
        INSERT INTO model_requests(id,run_id,request_index,state,document)
          VALUES('model-question','historical-2',0,'succeeded',
            '{"id":"model-question","purpose":"inference","status":"succeeded","startedAt":"2026-10-01T00:00:00Z","endedAt":"2026-10-01T00:00:01Z","response":{"toolCalls":[{"id":"question","name":"request_user_input","arguments":{}},{"id":"pending","name":"lookup","arguments":{}},{"id":"unknown","name":"lookup","arguments":{}},{"id":"blocked","name":"lookup","arguments":{}}],"finishReason":"tool_calls"}}');
        INSERT INTO operations(id,run_id,model_request_id,call_index,state,document) VALUES
          ('pending-op','historical-2','model-question',1,'waiting-approval',
            '{"modelRequestId":"model-question","modelCallId":"pending","status":"waiting-approval","approvalId":"pending-approval"}'),
          ('unknown-op','historical-2','model-question',2,'unknown',
            '{"modelRequestId":"model-question","modelCallId":"unknown","status":"unknown","dispatchId":"dispatch-1","argumentsJson":"{\"x\":9007199254740993}"}'),
          ('blocked-op','historical-2','model-question',3,'waiting-resource',
            '{"modelRequestId":"model-question","modelCallId":"blocked","status":"waiting-resource","resourceWait":{"resource":"external:*","since":"2026-10-01T00:00:01Z","elapsedSeconds":0,"message":"等待资源","unknown":true}}');
        INSERT INTO approvals(id,operation_id,run_id,state,expires_at,document)
          VALUES('pending-approval','pending-op','historical-2','pending','2026-10-01T00:00:30Z',
            '{"id":"pending-approval","status":"pending"}');
        INSERT INTO user_inputs(id,run_id,model_request_id,model_call_id,state,document)
          VALUES('input-1','historical-2','model-question','question','pending',
            '{"id":"input-1","runId":"historical-2","modelRequestId":"model-question","modelCallId":"question","callId":"question-receipt","status":"pending","questions":[{"id":"service","question":"要检查哪个服务"}]}');
        INSERT INTO calls(id,run_id,step_index,state,document) VALUES
          ('question-receipt','historical-2',0,'waiting-input',
            '{"id":"question-receipt","modelRequestId":"model-question","modelCallId":"question","status":"waiting-input"}'),
          ('unknown-receipt','historical-2',1,'succeeded',
            '{"id":"unknown-receipt","modelRequestId":"model-question","modelCallId":"unknown","status":"succeeded","result":"operation-accepted-secret"}');
        INSERT INTO resource_leases(id,run_id,operation_id,state,document)
          VALUES('independent-lease','','','unknown','{}');
        INSERT INTO operations(id,run_id,model_request_id,call_index,state,document)
          VALUES('other-op','historical-1','older-model',0,'unknown',
            '{"id":"other-op","runId":"historical-1","status":"unknown","capability":{"name":"historical_tool"}}');
        INSERT INTO execution_barriers(id,operation_id,run_id,state,document)
          VALUES('history-barrier','other-op','historical-1','unknown',
            '{"id":"history-barrier","operationId":"other-op","runId":"historical-1","status":"unknown"}');
        INSERT INTO context_items(id,run_id,task_id,document)
          VALUES('history-context','historical-2','historical-2',
            '{"id":"history-context","runId":"historical-2","taskId":"historical-2","content":"历史上下文"}');
    "#).unwrap();
    drop(db);
    let (status, _, bytes) = call(&router, get(&format!("{target}/messages"), COOKIE)).await;
    assert_eq!(status, StatusCode::OK);
    let history = body(&bytes);
    assert_eq!(history["nextCursor"], "1");
    assert_eq!(history["items"].as_array().unwrap().len(), 1);
    assert_eq!(
        history["items"][0]["runConfig"],
        json!({"modelName":"original","modelService":"旧服务",
        "modelProfileId":a,"modelRevision":1,"reasoningLevel":"high"})
    );
    assert_eq!(history["items"][0]["quarantined"], true);
    assert_eq!(history["items"][0]["runStatus"], "succeeded");
    let (status, _, bytes) =
        call(&router, get(&format!("{target}/messages?after=3"), COOKIE)).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body(&bytes)["code"], "future-cursor");

    let tasks = format!("{target}/tasks?limit=1");
    let (status, headers, bytes) = call(&router, get(&tasks, COOKIE)).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(headers[header::CACHE_CONTROL], "no-store");
    let first_tasks = body(&bytes);
    assert_eq!(first_tasks["items"][0]["id"], "historical-2");
    assert_eq!(first_tasks["hasMore"], true);
    let next = first_tasks["nextCursor"].as_str().unwrap();
    let (status, _, bytes) = call(&router, get(&format!("{tasks}&cursor={next}"), COOKIE)).await;
    assert_eq!(status, StatusCode::OK);
    let last_tasks = body(&bytes);
    assert_eq!(last_tasks["items"][0]["id"], "historical-1");
    assert_eq!(last_tasks["items"][0]["latestRun"]["id"], "historical-1");
    assert_eq!(last_tasks["items"][0]["memoryStatus"], "updated");
    assert!(last_tasks["items"][0]["latestRun"].get("task").is_none());
    assert_eq!(last_tasks["nextCursor"], "");
    let task = "/api/agent/tasks/historical-1";
    let (status, _, bytes) = call(&router, get(task, COOKIE)).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body(&bytes), last_tasks["items"][0]);
    for (suffix, revision, memory_status) in [("", 2, "updated"), ("?revision=1", 1, "invalidated")]
    {
        let (status, _, bytes) =
            call(&router, get(&format!("{task}/memory{suffix}"), COOKIE)).await;
        assert_eq!(status, StatusCode::OK);
        let memory = body(&bytes);
        assert_eq!(memory["revision"], revision);
        assert_eq!(memory["memoryStatus"], memory_status);
        assert_eq!(memory["objective"], "当前任务目标");
        assert_eq!(memory["facts"][0]["sources"][0]["eventSeq"], "2");
    }
    let (status, _, bytes) =
        call(&router, get("/api/agent/tasks/historical-2/memory", COOKIE)).await;
    assert_eq!(status, StatusCode::OK);
    let empty = body(&bytes);
    assert_eq!(empty["revision"], 0);
    assert_eq!(empty["facts"], json!([]));
    assert_eq!(empty["coverage"]["eventSeq"], "0");
    for (path, expected, code) in [
        (
            "/api/agent/tasks/missing",
            StatusCode::NOT_FOUND,
            "task-not-found",
        ),
        (
            "/api/agent/tasks/historical-1/memory?revision=3",
            StatusCode::NOT_FOUND,
            "memory-not-found",
        ),
        (
            "/api/agent/tasks/historical-1/memory?revision=0",
            StatusCode::BAD_REQUEST,
            "invalid-revision",
        ),
        (
            "/api/agent/sessions/missing/tasks",
            StatusCode::NOT_FOUND,
            "session-not-found",
        ),
    ] {
        let (status, _, bytes) = call(&router, get(path, COOKIE)).await;
        assert_eq!(status, expected, "{path}");
        assert_eq!(body(&bytes)["code"], code);
    }

    let requests = "/api/agent/runs/historical-1/model-requests?limit=1";
    let (status, headers, bytes) = call(&router, get(requests, COOKIE)).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(headers[header::CACHE_CONTROL], "no-store");
    let wire = String::from_utf8_lossy(&bytes);
    assert!(wire.contains(r#""arguments":{"large":9007199254740993,"exact":1.000e-14}"#));
    assert!(!wire.contains("fixture-private-field"));
    let first_model_page = body(&bytes);
    assert_eq!(first_model_page["items"][0]["id"], "model-request-0");
    assert_eq!(first_model_page["nextCursor"], "1");
    assert_eq!(first_model_page["hasMore"], true);
    let (status, _, bytes) = call(&router, get(&format!("{requests}&cursor=1"), COOKIE)).await;
    assert_eq!(status, StatusCode::OK);
    let second_model_page = body(&bytes);
    assert_eq!(second_model_page["items"][0]["id"], "model-request-2");
    assert_eq!(second_model_page["nextCursor"], "");
    assert_eq!(second_model_page["hasMore"], false);

    let timeline_path = "/api/agent/runs/historical-1/timeline";
    let stream_path = "/api/agent/runs/historical-1/output";
    let (status, _, bytes) = call(&router, get(timeline_path, COOKIE)).await;
    assert_eq!(status, StatusCode::OK);
    let timeline = body(&bytes);
    assert_eq!(timeline["done"], true);
    assert_eq!(timeline["blockingRecovery"], json!([]));
    assert_eq!(
        timeline["contextUsage"]["modelRequestId"],
        "model-request-2"
    );
    assert_eq!(timeline["entries"][0]["status"], "not-executed");
    assert_eq!(
        timeline["entries"][0]["argumentsJson"],
        r#"{"large":9007199254740993,"exact":1.000e-14}"#
    );
    let (status, headers, bytes) = call(&router, get(stream_path, COOKIE)).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(headers["x-accel-buffering"], "no");
    assert_eq!(headers[header::CACHE_CONTROL], "no-store");
    let playback = chat_output_frame(&bytes);
    assert_eq!(playback["timeline"], timeline);
    assert_eq!(playback["responseId"], "model-request-2");

    let attachment = |id| format!("/api/agent/attachments/{id}");
    let delete = |id| {
        let mut req = post(&attachment(id), json!(null), COOKIE);
        *req.method_mut() = Method::DELETE;
        req
    };
    let (status, headers, image) = call(&router, get(&attachment("bound-image"), COOKIE)).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(headers[header::CACHE_CONTROL], "no-store");
    assert_eq!(headers[header::CONTENT_TYPE], "image/png");
    assert_eq!(headers[header::CONTENT_LENGTH], thumbnail.len().to_string());
    assert_eq!(image, thumbnail);
    let (status, _, bytes) = call(&router, delete("bound-image")).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body(&bytes)["code"], "attachment-in-use");
    let mut foreign = delete("draft-image");
    foreign
        .headers_mut()
        .insert(header::ORIGIN, "https://outside.invalid".parse().unwrap());
    assert_eq!(call(&router, foreign).await.0, StatusCode::FORBIDDEN);
    assert_eq!(
        call(&router, delete("draft-image")).await.0,
        StatusCode::NO_CONTENT
    );
    let (status, _, bytes) = call(&router, get(&attachment("draft-image"), COOKIE)).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body(&bytes)["code"], "attachment-not-found");

    let mut jpeg = Vec::new();
    image::codecs::jpeg::JpegEncoder::new(&mut jpeg)
        .encode(
            &[0, 0, 0, 255, 255, 255],
            2,
            1,
            image::ExtendedColorType::Rgb8,
        )
        .unwrap();
    let (status, _, bytes) = call(
        &router,
        upload_images(
            &[("parent/photo.txt", &jpeg), ("still.jpeg", &thumbnail)],
            COOKIE,
        ),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::CREATED,
        "{}",
        String::from_utf8_lossy(&bytes)
    );
    let upload = body(&bytes);
    let items = upload["items"].as_array().unwrap();
    assert_eq!(items.len(), 2);
    assert_eq!(items[0]["name"], "photo.txt");
    assert_eq!(items[0]["mimeType"], "image/jpeg");
    assert_eq!(items[0]["width"], 2);
    assert_eq!(items[1]["mimeType"], "image/png");
    assert_eq!(items[1]["height"], 1);
    for (item, expected) in items.iter().zip([&jpeg, &thumbnail]) {
        let id = item["id"].as_str().unwrap();
        let (status, _, bytes) = call(&router, get(&attachment(id), COOKIE)).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(&bytes, expected);
        assert_eq!(call(&router, delete(id)).await.0, StatusCode::NO_CONTENT);
    }
    let oversized = vec![0; 1_048_577];
    let mut too_wide = Vec::new();
    image::ImageEncoder::write_image(
        image::codecs::png::PngEncoder::new(&mut too_wide),
        &vec![0_u8; 6001],
        6001,
        1,
        image::ExtendedColorType::L8,
    )
    .unwrap();
    for (files, code) in [
        (
            &[
                ("valid.png", thumbnail.as_slice()),
                ("broken.png", b"broken"),
            ][..],
            "invalid-attachment-format",
        ),
        (
            &[("oversized.png", oversized.as_slice())][..],
            "attachment-too-large",
        ),
        (
            &[("wide.png", too_wide.as_slice())][..],
            "invalid-attachment-size",
        ),
        (&[][..], "invalid-upload"),
    ] {
        let (status, _, bytes) = call(&router, upload_images(files, COOKIE)).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(body(&bytes)["code"], code);
    }
    let db = rusqlite::Connection::open(&path).unwrap();
    let image_count: i64 = db
        .query_row("SELECT COUNT(*) FROM agent_attachments", [], |row| {
            row.get(0)
        })
        .unwrap();
    assert_eq!(image_count, 1);
    db.execute(
        "INSERT INTO agent_attachments(id,session_id,mime_type,bytes,width,height,name,created_at,content)
         SELECT 'expired-draft',NULL,mime_type,bytes,width,height,name,created_at,content
         FROM agent_attachments WHERE id='bound-image'",
        [],
    ).unwrap();
    drop(db);
    store
        .update(&tokio_util::sync::CancellationToken::new(), &mut |tx| {
            assert!(tx.attachment("expired-draft")?.is_some());
            tx.prune_unbound_attachments("2026-10-02T00:00:00Z")?;
            assert!(tx.attachment("expired-draft")?.is_none());
            assert!(tx.attachment("bound-image")?.is_some());
            Ok(())
        })
        .unwrap();

    let path_waiting = "/api/agent/runs/historical-2/timeline";
    let (status, _, bytes) = call(&router, get(path_waiting, COOKIE)).await;
    assert_eq!(status, StatusCode::OK);
    assert!(!String::from_utf8_lossy(&bytes).contains("operation-accepted-secret"));
    let waiting = body(&bytes);
    assert_eq!(waiting["done"], false);
    assert_eq!(waiting["entries"][0]["kind"], "user-input");
    assert_eq!(waiting["entries"][0]["callId"], "question-receipt");
    assert_eq!(waiting["entries"][0]["userInput"]["id"], "input-1");
    assert_eq!(waiting["entries"][1]["status"], "waiting-approval");
    assert_eq!(waiting["entries"][2]["status"], "unknown");
    assert_eq!(waiting["entries"][2]["progress"]["state"], "unknown");
    assert_eq!(
        waiting["entries"][2]["argumentsJson"],
        r#"{"x":9007199254740993}"#
    );
    assert_eq!(waiting["entries"][3]["status"], "waiting-resource");
    assert_eq!(
        waiting["blockingRecovery"][0]["leaseId"],
        "independent-lease"
    );
    assert_eq!(waiting["blockingRecovery"][0]["verifiable"], false);
    assert_eq!(waiting["blockingRecovery"][1]["operationId"], "other-op");
    assert_eq!(waiting["blockingRecovery"][1]["tool"], "historical_tool");
    for (path, count, field, expected) in [
        (
            "/api/agent/runs/historical-2/operations",
            3,
            "status",
            "waiting-approval",
        ),
        (
            "/api/agent/runs/historical-2/context-items",
            1,
            "content",
            "历史上下文",
        ),
        (
            "/api/agent/execution-barriers",
            1,
            "operationId",
            "other-op",
        ),
        (
            "/api/agent/execution-barriers?workflowId=missing",
            0,
            "",
            "",
        ),
    ] {
        let (status, headers, bytes) = call(&router, get(path, COOKIE)).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(headers[header::CACHE_CONTROL], "no-store");
        let rows = body(&bytes);
        assert_eq!(rows.as_array().unwrap().len(), count);
        if count > 0 {
            assert_eq!(rows[0][field], expected);
        }
    }
    let db = rusqlite::Connection::open(&path).unwrap();
    db.execute_batch(r#"
        UPDATE approvals SET state='denied',document=json_set(document,'$.status','denied','$.decidedAt','2026-10-01T00:00:03Z');
        UPDATE resource_leases SET state='released';
        UPDATE execution_barriers SET state='reconciled';
        UPDATE runs SET state='failed',document=json_set(document,'$.status','failed','$.error',json('{"code":"fixture","message":"历史失败原因"}')) WHERE id='historical-2';
        INSERT INTO model_requests(id,run_id,request_index,state,document) VALUES
          ('failed-draft','historical-2',1,'failed',
            '{"id":"failed-draft","purpose":"inference","index":1,"status":"failed","startedAt":"2026-10-01T00:00:04Z","content":"中断前的回答"}');
    "#).unwrap();
    let (_, _, bytes) = call(&router, get(path_waiting, COOKIE)).await;
    let failed = body(&bytes);
    assert_eq!(failed["done"], true);
    assert_eq!(failed["entries"][1]["status"], "denied");
    assert_eq!(failed["blockingRecovery"], json!([]));
    assert_eq!(failed["entries"][4]["text"], "中断前的回答");
    assert_eq!(failed["entries"][4]["incomplete"], true);
    assert_eq!(
        failed["terminalResult"]["content"],
        "本轮任务未能完成。\n\n原因：历史失败原因"
    );
    db.execute_batch(r#"
        UPDATE model_requests SET state='cancelled',document=json_set(document,'$.status','cancelled') WHERE id='failed-draft';
        UPDATE runs SET state='cancelled',document=json_remove(json_set(document,'$.status','cancelled'),'$.error') WHERE id='historical-2';
    "#).unwrap();
    let (_, _, bytes) = call(&router, get(path_waiting, COOKIE)).await;
    let cancelled = body(&bytes);
    assert_eq!(cancelled["finalResponseId"], "failed-draft");
    assert_eq!(cancelled["entries"][4]["incomplete"], true);
    assert!(cancelled.get("terminalResult").is_none());
    drop(db);

    let sort = format!("{SESSIONS}?sort=activity&limit=1");
    let (status, _, bytes) = call(&router, get(&sort, COOKIE)).await;
    assert_eq!(status, StatusCode::OK);
    let page = body(&bytes);
    let cursor = page["nextCursor"].as_str().unwrap();
    let first = ids.iter().max().unwrap();
    assert_eq!(
        URL_SAFE_NO_PAD.decode(cursor).unwrap(),
        format!(r#"{{"v":1,"ms":999,"id":"{first}"}}"#).into_bytes()
    );
    assert_eq!(page["items"][0]["id"], *first);
    let (status, _, bytes) = call(&router, get(&format!("{sort}&cursor={cursor}"), COOKIE)).await;
    assert_eq!(status, StatusCode::OK);
    let page = body(&bytes);
    assert_eq!(page["items"][0]["id"], *ids.iter().min().unwrap());
    assert_eq!(page["hasMore"], false);
    let (status, _, bytes) =
        call(&router, get(&format!("{SESSIONS}?cursor={cursor}"), COOKIE)).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body(&bytes)["code"], "invalid-cursor");
    drop(router);
    pool.close().await.unwrap();
    drop(store);
    let reopened = SqliteStore::open(&path).unwrap();
    use elysian_panel::harness::sessionstore::ReadView;
    assert_eq!(reopened.session(&ids[0]).unwrap().unwrap().title, "已改名");
}

fn chat_output_frame(bytes: &[u8]) -> Value {
    let wire = std::str::from_utf8(bytes).unwrap();
    let payload = wire
        .strip_prefix("event: output\ndata: ")
        .unwrap()
        .strip_suffix("\n\n")
        .unwrap();
    serde_json::from_str(payload).unwrap()
}

#[tokio::test]
async fn agent_output_reconnects_until_terminal_and_stops_on_logout_or_shutdown() {
    use elysian_agent_worker::process::Options;
    use elysian_panel::{
        docker::{Docker, Mode, Policy},
        harness::{batch::pool::BatchPool, sessionstore::sqlite::SqliteStore},
        startup::DockerBatchTools,
    };
    use http_body_util::BodyExt;
    use std::{sync::Arc, time::Duration};

    const COOKIE: &str = "elysian_session=web-id";
    const OUTPUT: &str = "/api/agent/runs/fixture-run/output";
    let fixture = Fixture::new();
    let epoch = "2026-10-02T06:00:00.000Z";
    fixture.credentials(epoch);
    let last_used = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64
        - 3_600_000;
    fixture.file("state/panel-sessions.json", json!({"version":1,"sessions":[
        {"id":"web-id","username":"operator","createdAt":last_used,"lastUsedAt":last_used,"pwdEpoch":epoch},
        {"id":"cli-id","username":"operator","client":"cli","createdAt":last_used,"lastUsedAt":last_used,"pwdEpoch":epoch}
    ]}));
    let path = fixture.0.join("data/harness.sqlite");
    let store = Arc::new(SqliteStore::open(&path).unwrap());
    let docker = Docker::discover(
        Mode::Demo,
        fixture.0.join("absent.sock"),
        Policy {
            mount_root: "/srv".into(),
            reserved_ports: [22, 48100, 48101],
        },
    )
    .await;
    let pool = BatchPool::open(
        store,
        Arc::new(DockerBatchTools::new(docker, None)),
        Options {
            path: fixture.0.join("unused-worker"),
            args: vec![],
            handshake_timeout: Duration::from_secs(1),
        },
        Default::default(),
        Arc::new(|| Box::pin(async { Ok(Box::new(()) as Box<dyn Send>) })),
    )
    .unwrap();
    let router = fixture
        .panel()
        .with_agent(pool.service())
        .router(Entry::Public);
    let db = rusqlite::Connection::open(&path).unwrap();
    db.execute("INSERT INTO tasks(id,request_id,input,document) VALUES('fixture-task','fixture-request','{}','{}')", []).unwrap();
    db.execute(
        "INSERT INTO runs(id,task_id,state,created_at,document,request_id)
        VALUES('fixture-run','fixture-task','running','2026-10-01T00:00:00Z',?,'fixture-request')",
        [r#"{"id":"fixture-run","status":"running"}"#],
    )
    .unwrap();
    db.execute("INSERT INTO model_requests(id,run_id,request_index,state,document)
        VALUES('fixture-model','fixture-run',0,'running',?)",
        [r#"{"id":"fixture-model","purpose":"inference","status":"running","startedAt":"2026-10-01T00:00:00Z","content":"当前草稿"}"#]).unwrap();

    let missing = "/api/agent/runs/missing/output";
    assert_eq!(
        call(&router, get(missing, COOKIE)).await.0,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        call(&router, get(OUTPUT, "")).await.0,
        StatusCode::UNAUTHORIZED
    );
    let mut stream = router
        .clone()
        .oneshot(get(OUTPUT, COOKIE))
        .await
        .unwrap()
        .into_body();
    let first = stream.frame().await.unwrap().unwrap().into_data().unwrap();
    assert_eq!(chat_output_frame(&first)["content"], "当前草稿");
    assert!(
        tokio::time::timeout(Duration::from_millis(220), stream.frame())
            .await
            .is_err()
    );
    drop(stream);

    let mut stream = router
        .clone()
        .oneshot(get(OUTPUT, COOKIE))
        .await
        .unwrap()
        .into_body();
    let reconnect = stream.frame().await.unwrap().unwrap().into_data().unwrap();
    assert_eq!(reconnect, first);
    db.execute_batch(r#"
        BEGIN;
        UPDATE model_requests SET state='succeeded',document=json_set(document,'$.status','succeeded',
            '$.response',json('{"content":"正式答复","finishReason":"stop"}'));
        UPDATE runs SET state='succeeded',document=json_set(document,'$.status','succeeded');
        COMMIT;
    "#).unwrap();
    let final_frame = tokio::time::timeout(Duration::from_secs(2), stream.frame())
        .await
        .unwrap()
        .unwrap()
        .unwrap()
        .into_data()
        .unwrap();
    let final_output = chat_output_frame(&final_frame);
    assert_eq!(final_output["done"], true);
    assert_eq!(final_output["content"], "正式答复");
    assert_eq!(final_output["timeline"]["finalResponseId"], "fixture-model");
    assert!(stream.frame().await.is_none());
    let (status, _, bytes) =
        call(&router, get("/api/auth/sessions", "elysian_session=cli-id")).await;
    assert_eq!(status, StatusCode::OK);
    let sessions = body(&bytes);
    let web = sessions["sessions"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["current"] == false)
        .unwrap();
    assert_eq!(web["lastUsedAt"], web["createdAt"]);

    db.execute(
        "UPDATE runs SET state='running',document=json_set(document,'$.status','running')",
        [],
    )
    .unwrap();
    let mut stream = router
        .clone()
        .oneshot(get(OUTPUT, COOKIE))
        .await
        .unwrap()
        .into_body();
    assert!(stream.frame().await.unwrap().is_ok());
    assert_eq!(
        call(&router, post("/api/auth/logout", json!({}), COOKIE))
            .await
            .0,
        StatusCode::OK
    );
    assert!(
        tokio::time::timeout(Duration::from_secs(3), stream.frame())
            .await
            .unwrap()
            .is_none()
    );
    drop(stream);
    let (status, headers, _) = call(
        &router,
        post(
            "/api/auth/login",
            json!({"username":"operator","password":"test-credential"}),
            "",
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let cookie = headers[header::SET_COOKIE]
        .to_str()
        .unwrap()
        .split_once(';')
        .unwrap()
        .0;
    let mut stream = router
        .clone()
        .oneshot(get(OUTPUT, cookie))
        .await
        .unwrap()
        .into_body();
    assert!(stream.frame().await.unwrap().is_ok());
    pool.stop();
    assert!(
        tokio::time::timeout(Duration::from_secs(2), stream.frame())
            .await
            .unwrap()
            .is_none()
    );
    assert_eq!(
        call(&router, get(OUTPUT, cookie)).await.0,
        StatusCode::SERVICE_UNAVAILABLE
    );
    drop(stream);
    drop(db);
    drop(router);
    pool.close().await.unwrap();
}

#[tokio::test]
async fn agent_http_runs_durable_batch_through_the_pool_and_preserves_wire_contracts() {
    use elysian_agent_worker::process::Options;
    use elysian_panel::{
        harness::{
            batch::pool::{BatchPool, DispatchGate, DispatchPermit},
            sessionstore::{ReadView, sqlite::SqliteStore},
            state::batch::{BatchLimits, BatchRejection},
        },
        startup::DockerBatchTools,
    };
    use std::{
        sync::{
            Arc,
            atomic::{AtomicBool, Ordering},
        },
        time::Duration,
    };
    let fixture = Fixture::new();
    let engine = EngineFixture::start(
        docker_cases()
            .into_iter()
            .find(|case| case.name == "engine-status")
            .unwrap(),
    );
    let path = fixture.0.join("data/harness.sqlite");
    let store = Arc::new(SqliteStore::open(&path).unwrap());
    let closed = Arc::new(AtomicBool::new(true));
    let gate: DispatchGate = {
        let closed = closed.clone();
        Arc::new(move || {
            let closed = closed.clone();
            Box::pin(async move {
                if closed.load(Ordering::Acquire) {
                    Err(BatchRejection {
                        status: 409,
                        code: "maintenance-active",
                        message: "面板正在维护，任务派发和审批恢复已冻结",
                    })
                } else {
                    Ok(Box::new(()) as DispatchPermit)
                }
            })
        })
    };
    let binary = std::env::var_os("ELYSIAN_TEST_CANDIDATE")
        .unwrap_or_else(|| env!("CARGO_BIN_EXE_elysian-candidate").into());
    let pool = BatchPool::open(
        store.clone(),
        Arc::new(DockerBatchTools::new(engine.discover().await, None)),
        Options {
            path: binary.into(),
            args: vec!["__agent-worker".into()],
            handshake_timeout: Duration::from_secs(5),
        },
        BatchLimits {
            queue_capacity: 2,
            ..Default::default()
        },
        gate,
    )
    .unwrap();
    let router = fixture
        .signed_panel()
        .with_agent(pool.service())
        .router(Entry::Public);
    let demo = fixture.signed_panel().router(Entry::Public);
    const COOKIE: &str = "elysian_session=web-id";
    let body = |bytes: &[u8]| serde_json::from_slice::<Value>(bytes).unwrap();
    let (status, headers, response) = call(&demo, get("/api/agent/runtime", COOKIE)).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(headers[header::CACHE_CONTROL], "no-store");
    assert_eq!(
        body(&response)["reason"],
        "本地演示模式不启用 Agent 任务运行"
    );
    let (status, _, response) = call(&demo, get("/api/agent/runs", COOKIE)).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(body(&response)["code"], "unavailable");
    let runtimes = "/api/agent/execution-runtimes";
    let (status, _, response) = call(&demo, get(runtimes, COOKIE)).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(body(&response)["code"], "execution-unavailable");
    let (status, _, _) = call(&router, get(runtimes, "")).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    let (status, _, response) = call(&router, get(runtimes, COOKIE)).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body(&response), json!([]));

    let (status, _, _) = call(&router, get("/api/agent/runtime", "")).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    let (status, _, response) = call(&router, get("/api/agent/runtime", COOKIE)).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body(&response)["workflow"]["available"], false);
    assert_eq!(body(&response)["workflowV2"]["available"], false);
    for (method, path) in [
        (Method::GET, "/api/agent/workflow-definitions"),
        (Method::POST, "/api/agent/workflow-instances"),
        (
            Method::GET,
            "/api/agent/workflow-instances/retired/execution-tree",
        ),
        (
            Method::POST,
            "/api/agent/workflow-instances/retired/recover",
        ),
    ] {
        let request = Request::builder()
            .method(method.clone())
            .uri(path)
            .header(header::HOST, HOST)
            .header(header::COOKIE, COOKIE)
            .header(header::ORIGIN, format!("http://{HOST}"))
            .header(header::CONTENT_TYPE, "application/json")
            .body(if method == Method::GET {
                Body::empty()
            } else {
                Body::from("{}")
            })
            .unwrap();
        let (status, _, _) = call(&router, request).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{method} {path}");
    }
    let request = Request::builder()
        .method(Method::POST)
        .uri("/api/agent/runs")
        .header(header::HOST, HOST)
        .header(header::ORIGIN, "http://untrusted.example")
        .header(header::COOKIE, COOKIE)
        .body(Body::empty())
        .unwrap();
    let (status, _, response) = call(&router, request).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(body(&response)["code"], "forbidden-origin");
    let (status, _, response) = call(
        &router,
        post("/api/agent/runs", json!({"unexpected":true}), COOKIE),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body(&response)["error"], "任务请求字段无效或含未声明的字段");

    let payload = |request: &str, tool: &str| json!({"requestId":request,"kind":"tool-batch","steps":[{"tool":tool}]});
    let (status, headers, response) = call(
        &router,
        post(
            "/api/agent/runs",
            payload("agent-wire:one", "docker_images_list"),
            COOKIE,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED);
    let first = body(&response);
    let id = first["id"].as_str().unwrap();
    let endpoint = headers[header::LOCATION].to_str().unwrap().to_owned();
    assert_eq!(endpoint, format!("/api/agent/runs/{id}"));
    assert_eq!(first["task"]["driverVersion"], "v1");
    assert_eq!(first["task"]["steps"][0]["args"], json!({}));
    assert_eq!(first["status"], "queued");
    let (status, _, response) = call(
        &router,
        post(
            "/api/agent/runs",
            payload("agent-wire:one", "docker_images_list"),
            COOKIE,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body(&response)["id"], id);
    let (status, _, response) = call(
        &router,
        post(
            "/api/agent/runs",
            payload("agent-wire:one", "docker_policy_view"),
            COOKIE,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(body(&response)["code"], "request-conflict");

    let (status, headers, _) = call(
        &router,
        post(
            "/api/agent/runs",
            payload("agent-wire:two", "docker_policy_view"),
            COOKIE,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED);
    let second = headers[header::LOCATION].to_str().unwrap().to_owned();
    let (status, _, response) = call(
        &router,
        post(
            "/api/agent/runs",
            payload("agent-wire:three", "docker_policy_view"),
            COOKIE,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(body(&response)["code"], "queue-full");

    let (status, _, response) = call(&router, get("/api/agent/runtime", COOKIE)).await;
    assert_eq!(status, StatusCode::OK);
    let report = body(&response);
    assert_eq!(report["queueDepth"], 2);
    assert_eq!(report["batch"]["available"], false);
    for capability in ["agent", "approvals", "resourceLocks"] {
        assert_eq!(report[capability]["available"], false);
        assert_eq!(report[capability]["reason"], report["batch"]["reason"]);
    }
    assert_eq!(report["tools"].as_array().unwrap().len(), 4);

    let (status, _, response) = call(
        &router,
        get("/api/agent/runs?status=queued&limit=1", COOKIE),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let first_page = body(&response);
    assert_eq!(first_page["hasMore"], true);
    let cursor = first_page["nextCursor"].as_str().unwrap();
    let (_, _, response) = call(
        &router,
        get(
            &format!("/api/agent/runs?status=queued&limit=1&cursor={cursor}"),
            COOKIE,
        ),
    )
    .await;
    assert_eq!(body(&response)["items"][0]["id"], id);
    let (status, _, response) = call(
        &router,
        post(&format!("{second}/cancel"), json!({}), COOKIE),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body(&response)["status"], "cancelled");
    let (status, _, response) =
        call(&router, get(&format!("{endpoint}/events?after=10"), COOKIE)).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body(&response)["code"], "future-cursor");
    let (status, _, response) = call(&router, get("/api/agent/runs?limit=2&limit=3", COOKIE)).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body(&response)["error"], "查询参数无效或重复");

    closed.store(false, Ordering::Release);
    tokio::time::timeout(Duration::from_secs(8), async {
        loop {
            let (status, _, response) = call(&router, get(&endpoint, COOKIE)).await;
            assert_eq!(status, StatusCode::OK);
            let run = body(&response);
            if run["status"] == "succeeded" {
                break;
            }
            assert!(
                matches!(run["status"].as_str(), Some("queued" | "running")),
                "{run}"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    let (_, _, response) = call(&router, get(&format!("{endpoint}/calls"), COOKIE)).await;
    assert_eq!(body(&response)["items"][0]["result"], json!([]));
    let (_, _, response) = call(
        &router,
        get(&format!("{endpoint}/events?after=2&limit=1"), COOKIE),
    )
    .await;
    let result = body(&response);
    assert_eq!(result["items"][0]["type"], "call/started");
    assert_eq!(result["nextCursor"], "3");
    assert_eq!(result["hasMore"], true);

    pool.close().await.unwrap();
    drop(router);
    drop(store);
    engine.assert_expected();
    let reopened = SqliteStore::open(&path).unwrap();
    let run: Value = serde_json::from_str(reopened.run(id).unwrap().unwrap().get()).unwrap();
    assert_eq!(run["status"], "succeeded");
}
