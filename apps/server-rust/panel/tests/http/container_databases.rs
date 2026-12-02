use super::{Fixture, call, get, post};
use axum::{
    Router,
    body::{Body, Bytes, to_bytes},
    http::{Method, Request, Response, StatusCode, header},
};
use elysian_panel::{
    docker::{Mode, Policy},
    http::Entry,
    logs::Logs,
    maintenance::Maintenance,
    startup,
};
use hyper::{body::Incoming, server::conn::http1::Builder, service::service_fn};
use hyper_util::rt::TokioIo;
use serde_json::{Value, json};
use std::{
    convert::Infallible,
    fs,
    os::unix::fs::PermissionsExt,
    path::PathBuf,
    sync::{Arc, Mutex},
};
use tokio::{net::UnixListener, task::JoinHandle};

#[path = "container_databases/live.rs"]
mod live;

const API: &str = "/api/databases";
const COOKIE: &str = "elysian_session=web-id";
const MANAGED: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const ADOPTABLE: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
const MISSING: &str = "cccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc";
const IMAGE: &str = "sha256:dddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddd";
const EXEC: &str = "eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee";
const VOLUME: &str = "elysian-db-aaaa0000-0000-4000-8000-000000000000";
const LOGICAL_PASSWORD: &str = "logical-secret-fixture";
const ADMIN_PASSWORD: &str = "admin-secret-fixture";
const ADOPTION_PASSWORD: &str = "adoption-secret-fixture";
const CREATED: &str = "ffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff";

fn decode(body: &[u8]) -> Value {
    serde_json::from_slice(body).unwrap_or_else(|_| panic!("{}", String::from_utf8_lossy(body)))
}

fn request(method: Method, id: &str, action: &str, body: Value) -> Request<Body> {
    let mut request = post(&format!("{API}/{id}/{action}"), body, COOKIE);
    *request.method_mut() = method;
    request
}

#[tokio::test]
async fn database_creation_checks_preflight_and_confirms_start_against_saved_credentials() {
    use base64::{
        Engine as _,
        engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD},
    };
    use sha2::{Digest, Sha256};

    for (scope, requested_port, host_ip, host_port, network) in [
        ("localhost", None, "127.0.0.1", "", "elysian-db-local"),
        ("container-network", None, "", "", "elysian-db-shared"),
        (
            "any-host",
            Some(16379),
            "0.0.0.0",
            "16379",
            "elysian-db-shared",
        ),
    ] {
        let fixture = Fixture::new();
        let engine = TestEngine::new();
        let file = fixture.0.join("config/databases.json");
        {
            let mut state = engine.state.lock().unwrap();
            state.registration = Some(file.clone());
            state.start_failed = scope == "localhost";
            state.create_receipt_lost = scope == "any-host";
        }
        let routes = engine.router(&fixture).await;
        let payload = json!({
            "containerName":"new-db", "engine":"Redis", "versionTag":"7.4", "imageId":IMAGE,
            "accessScope":scope, "hostPort":requested_port, "confirmPublic":true
        });
        let mut latest = payload.clone();
        latest["versionTag"] = json!("latest");
        assert_eq!(
            call(&routes, post(API, latest, COOKIE)).await.0,
            StatusCode::BAD_REQUEST
        );
        if scope == "any-host" {
            let mut unconfirmed = payload.clone();
            unconfirmed["confirmPublic"] = json!(false);
            assert_eq!(
                call(&routes, post(API, unconfirmed, COOKIE)).await.0,
                StatusCode::BAD_REQUEST
            );
            let mut reserved = payload.clone();
            reserved["hostPort"] = json!(48101);
            assert_eq!(
                call(&routes, post(API, reserved, COOKIE)).await.0,
                StatusCode::BAD_REQUEST
            );
            let mut occupied = payload.clone();
            occupied["hostPort"] = json!(16380);
            assert_eq!(
                call(&routes, post(API, occupied, COOKIE)).await.0,
                StatusCode::BAD_REQUEST
            );
        }
        assert!(engine.state.lock().unwrap().changes.is_empty());
        let (status, _, body) =
            call(&routes, post(&format!("{API}/"), payload.clone(), COOKIE)).await;
        let stored = decode(&fs::read(&file).unwrap());
        let password = stored[0]["admin"]["password"].as_str().unwrap();
        assert_eq!(URL_SAFE_NO_PAD.decode(password).unwrap().len(), 32);
        assert_eq!(stored[0]["containerId"], CREATED);
        assert_eq!(stored[0]["accessScope"], scope);
        assert_eq!(stored[0]["admin"]["username"], "default");
        assert!(!String::from_utf8_lossy(&body).contains(password));
        let spec = engine.state.lock().unwrap().created_spec.clone().unwrap();
        let command = spec["Cmd"][2].as_str().unwrap();
        assert!(!command.contains(password));
        let acl = command.split('\'').nth(3).unwrap();
        let expected = format!(
            "user default on #{:x} ~* &* +@all\n",
            Sha256::digest(password)
        );
        assert_eq!(STANDARD.decode(acl).unwrap(), expected.as_bytes());
        assert_eq!(spec["HostConfig"]["NetworkMode"], network);
        assert_eq!(
            spec["HostConfig"]["Mounts"][0]["Source"],
            stored[0]["volumeName"]
        );
        assert_eq!(spec["ExposedPorts"], json!({"6379/tcp":{}}));
        if host_ip.is_empty() {
            assert!(spec["HostConfig"].get("PortBindings").is_none());
        } else {
            assert_eq!(
                spec["HostConfig"]["PortBindings"]["6379/tcp"],
                json!([{"HostIp":host_ip,"HostPort":host_port}])
            );
        }
        if scope == "localhost" {
            assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
            assert_eq!(stored[0]["state"], "needs-attention");
            let error = decode(&body)["error"].as_str().unwrap().to_owned();
            assert!(error.contains("面板数据库网络 elysian-db-local 不存在"));
            assert!(!error.contains("raw Engine token"));
            assert_eq!(
                call(&routes, post(API, payload, COOKIE)).await.0,
                StatusCode::CONFLICT
            );
            engine.state.lock().unwrap().created_running = true;
            assert_eq!(
                call(
                    &routes,
                    request(Method::POST, CREATED, "reconcile", json!({}))
                )
                .await
                .0,
                StatusCode::OK
            );
            assert_eq!(decode(&fs::read(&file).unwrap())[0]["state"], "active");
        } else {
            assert_eq!(status, StatusCode::CREATED);
            assert_eq!(stored[0]["state"], "active");
            let body = decode(&body);
            assert_eq!(body["instance"]["id"], CREATED);
            assert_eq!(body["instance"]["status"], "running");
            if let Some(port) = requested_port {
                assert_eq!(
                    body["firewallPort"],
                    json!({
                        "state":"skipped","port":port,"detail":"防火墙片不可用，端口未自动开放",
                    })
                );
            } else {
                assert_eq!(body["firewallPort"], Value::Null);
            }
        }
        assert_eq!(
            engine.state.lock().unwrap().changes,
            ["new-network", "new-volume", "new-container", "start-new"]
        );
    }
}

#[tokio::test]
async fn rejected_database_creation_removes_only_the_new_volume() {
    let fixture = Fixture::new();
    let engine = TestEngine::new();
    engine.state.lock().unwrap().reject_create = true;
    let routes = engine.router(&fixture).await;
    let body = json!({
        "containerName":"new-db", "engine":"Redis", "versionTag":"7.4", "imageId":IMAGE,
        "accessScope":"container-network"
    });
    assert_eq!(
        call(&routes, post(API, body, COOKIE)).await.0,
        StatusCode::CONFLICT
    );
    assert!(!fixture.0.join("config/databases.json").exists());
    let state = engine.state.lock().unwrap();
    assert!(state.volume);
    assert!(state.created_volume.is_none());
    assert_eq!(
        state.changes,
        ["new-network", "new-volume", "remove-new-volume"]
    );
}

#[tokio::test]
async fn go_databases_project_credentials_and_durable_managed_delete_through_http() {
    let fixture = Fixture::new();
    fixture.file("config/databases.json", json!([
        {
            "id": "2", "engine": "Redis", "name": "", "versionTag": "7.4",
            "containerId": MISSING, "source": "adopted", "accessScope": "localhost",
            "admin": {"username":"default", "password":"unused"}, "user":{"username":"","password":""},
            "createdAt": "2026-10-01T01:01:01.100Z", "state": "active", "containerName":"missing"
        },
        {
            "id": "1", "engine": "Redis", "name": "", "versionTag": "7.4",
            "containerId": MANAGED, "source": "managed", "accessScope": "localhost",
            "admin": {"username":"default", "password":ADMIN_PASSWORD}, "user":{"username":"","password":""},
            "createdAt": "2026-10-01T01:01:01.100Z", "state": "needs-attention", "containerName":"managed",
            "volumeName": VOLUME, "resourceTier": "small", "logical":[
                {"id":"active-id", "kind":"acl-user", "name":"notes", "users":[{"username":"reader","password":LOGICAL_PASSWORD,"host":""}],
                    "keyPrefix":"notes:", "state":"active", "requestId":"logical-request", "createdBy":"agent", "createdAt":"2026-10-01T01:01:01.111Z"},
                {"id":"pending-id", "kind":"acl-user", "name":"pending", "users":[{"username":"writer","password":"pending-secret","host":""}],
                    "state":"pending", "requestId":"pending-request", "createdBy":"agent", "createdAt":"2026-10-01T01:01:01.111Z"}
            ]
        }
    ]));
    let engine = TestEngine::new();
    let routes = engine.router(&fixture).await;
    assert_eq!(
        call(&routes, get(API, "")).await.0,
        StatusCode::UNAUTHORIZED
    );
    let (status, _, body) = call(&routes, get(API, COOKIE)).await;
    assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
    let listed = decode(&body);
    assert_eq!(listed[0]["id"], MANAGED);
    assert_eq!(
        listed[0]["address"],
        json!({"host":"127.0.0.1","port":16379})
    );
    assert_eq!(listed[0]["memory"], json!({"usedGb":0.5,"totalGb":2.0}));
    assert_eq!(listed[0]["resourceTier"], "small");
    assert_eq!(listed[0]["databases"][0]["users"], json!(["reader"]));
    assert_eq!(listed[0]["needsAttention"], true);
    assert_eq!(listed[1]["id"], ADOPTABLE);
    assert_eq!(listed[1]["versionTag"], "7.4");
    assert_eq!(listed[2]["status"], "missing");
    let listing = String::from_utf8(body).unwrap();
    for secret in [ADMIN_PASSWORD, LOGICAL_PASSWORD, "pending-secret"] {
        assert!(!listing.contains(secret));
    }

    let reveal = format!("{API}/{MANAGED}/reveal");
    let (status, headers, body) = call(&routes, post(&reveal, json!({}), COOKIE)).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(headers[header::CACHE_CONTROL], "no-store");
    assert_eq!(headers[header::PRAGMA], "no-cache");
    assert_eq!(
        decode(&body),
        json!({"username":"default","password":ADMIN_PASSWORD})
    );
    let (status, _, body) = call(
        &routes,
        post(
            &format!("{reveal}?database=notes&username=reader"),
            json!({}),
            COOKIE,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        decode(&body),
        json!({"username":"reader","password":LOGICAL_PASSWORD})
    );
    assert_eq!(
        call(
            &routes,
            post(
                &format!("{reveal}?database=pending&username=writer"),
                json!({}),
                COOKIE
            )
        )
        .await
        .0,
        StatusCode::CONFLICT
    );
    assert_eq!(
        call(
            &routes,
            post(&format!("{reveal}?database=notes"), json!({}), COOKIE)
        )
        .await
        .0,
        StatusCode::BAD_REQUEST
    );

    let (status, _, body) = call(
        &routes,
        request(Method::POST, MANAGED, "reconcile", json!({})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
    assert_eq!(decode(&body)["needsAttention"], false);
    let registration = fixture.0.join("config/databases.json");
    assert_eq!(
        fs::metadata(&registration).unwrap().permissions().mode() & 0o777,
        0o600
    );
    let persisted = decode(&fs::read(&registration).unwrap());
    assert_eq!(persisted[0]["state"], "active");
    assert_eq!(persisted[0]["logical"][0]["requestId"], "logical-request");
    assert_eq!(
        persisted[0]["logical"][0]["users"][0]["password"],
        LOGICAL_PASSWORD
    );

    assert_eq!(
        call(
            &routes,
            request(Method::DELETE, MANAGED, "registration", json!({}))
        )
        .await
        .0,
        StatusCode::CONFLICT
    );
    assert_eq!(
        call(
            &routes,
            request(Method::DELETE, MISSING, "registration", json!({}))
        )
        .await
        .0,
        StatusCode::OK
    );
    assert_eq!(
        call(
            &routes,
            request(Method::DELETE, MANAGED, "container", json!({}))
        )
        .await
        .0,
        StatusCode::BAD_REQUEST
    );
    let confirmed = json!({"confirm":"DELETE_CONTAINER_AND_DATA"});
    {
        engine.state.lock().unwrap().retain_volume = true;
    }
    assert_eq!(
        call(
            &routes,
            request(Method::DELETE, MANAGED, "container", confirmed.clone())
        )
        .await
        .0,
        StatusCode::SERVICE_UNAVAILABLE
    );
    assert_eq!(
        decode(&fs::read(&registration).unwrap())[0]["containerId"],
        MANAGED
    );
    engine.state.lock().unwrap().retain_volume = false;
    assert_eq!(
        call(
            &routes,
            request(Method::DELETE, MANAGED, "container", confirmed)
        )
        .await
        .0,
        StatusCode::OK
    );
    assert_eq!(decode(&fs::read(&registration).unwrap()), json!([]));
    assert_eq!(
        engine.state.lock().unwrap().changes,
        ["stop", "container", "volume", "volume"]
    );
}

#[tokio::test]
async fn adoption_checks_exec_identity_and_only_changes_registration() {
    let fixture = Fixture::new();
    let engine = TestEngine::new();
    let routes = engine.router(&fixture).await;
    let payload = json!({"password":ADOPTION_PASSWORD});
    engine.state.lock().unwrap().bad_exit_identity = true;
    assert_eq!(
        call(
            &routes,
            request(Method::POST, ADOPTABLE, "adopt", payload.clone())
        )
        .await
        .0,
        StatusCode::BAD_REQUEST
    );
    assert!(!fixture.0.join("config/databases.json").exists());
    engine.state.lock().unwrap().bad_exit_identity = false;
    let (status, headers, body) =
        call(&routes, request(Method::POST, ADOPTABLE, "adopt", payload)).await;
    assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
    assert_eq!(headers[header::CACHE_CONTROL], "no-store");
    let instance = decode(&body);
    assert_eq!(instance["credentialUsername"], "default");
    assert_eq!(instance["source"], "adopted");
    assert!(!String::from_utf8(body).unwrap().contains(ADOPTION_PASSWORD));
    assert_eq!(
        call(
            &routes,
            request(
                Method::DELETE,
                ADOPTABLE,
                "container",
                json!({"confirm":"DELETE_CONTAINER_AND_DATA"})
            )
        )
        .await
        .0,
        StatusCode::FORBIDDEN
    );
    let task_dir = "state/agent-database-provisions";
    let id = elysian_panel::tools::digest(format!("database-provision:{MANAGED}").as_bytes());
    let task = format!("{task_dir}/{id}.json");
    fixture.file(
        &task,
        json!({
            "id":id, "requestId":MANAGED, "target":"redis/7.4/notes", "instanceId":ADOPTABLE,
            "instanceName":"adoptable", "digest":ADOPTABLE, "state":"running", "stage":"dispatched",
        }),
    );
    fs::set_permissions(fixture.0.join(task_dir), fs::Permissions::from_mode(0o700)).unwrap();
    assert_eq!(
        call(
            &routes,
            request(Method::DELETE, ADOPTABLE, "adoption", json!({}))
        )
        .await
        .0,
        StatusCode::CONFLICT
    );
    let mut recovered = decode(&fs::read(fixture.0.join(&task)).unwrap());
    assert_eq!(recovered["state"], "unknown");
    assert_eq!(recovered["stage"], "dispatched");
    recovered["resolution"] = json!({
        "id":"admin-check", "taskId":id, "requestId":MANAGED, "target":"redis/7.4/notes",
        "digest":ADOPTABLE, "decision":"confirmed-stopped", "evidence":"fixture confirmed exit"
    });
    fixture.file(&task, recovered);
    assert_eq!(
        call(
            &routes,
            request(Method::DELETE, ADOPTABLE, "adoption", json!({}))
        )
        .await
        .0,
        StatusCode::OK
    );
    assert_eq!(
        decode(&fs::read(fixture.0.join("config/databases.json")).unwrap()),
        json!([])
    );
    let state = engine.state.lock().unwrap();
    assert_eq!(state.execs, 2);
    assert!(state.changes.is_empty());
}

struct TestEngine {
    path: PathBuf,
    task: JoinHandle<()>,
    state: Arc<Mutex<State>>,
}

struct State {
    running: bool,
    container: bool,
    volume: bool,
    retain_volume: bool,
    bad_exit_identity: bool,
    execs: usize,
    changes: Vec<&'static str>,
    registration: Option<PathBuf>,
    created_spec: Option<Value>,
    created_volume: Option<Value>,
    created_network: Option<String>,
    created_running: bool,
    start_failed: bool,
    create_receipt_lost: bool,
    reject_create: bool,
}

impl TestEngine {
    fn new() -> Self {
        let mut random = [0u8; 16];
        getrandom::fill(&mut random).unwrap();
        let path = PathBuf::from(format!(
            "/tmp/ely-db-{:032x}.sock",
            u128::from_be_bytes(random)
        ));
        let socket = UnixListener::bind(&path).unwrap();
        let state = Arc::new(Mutex::new(State {
            running: true,
            container: true,
            volume: true,
            retain_volume: false,
            bad_exit_identity: false,
            execs: 0,
            changes: Vec::new(),
            registration: None,
            created_spec: None,
            created_volume: None,
            created_network: None,
            created_running: false,
            start_failed: false,
            create_receipt_lost: false,
            reject_create: false,
        }));
        let task = tokio::spawn({
            let state = state.clone();
            async move {
                while let Ok((stream, _)) = socket.accept().await {
                    let state = state.clone();
                    tokio::spawn(async move {
                        let service = service_fn(move |req| handle(req, state.clone()));
                        let _ = Builder::new()
                            .serve_connection(TokioIo::new(stream), service)
                            .await;
                    });
                }
            }
        });
        Self { path, task, state }
    }

    async fn router(&self, fixture: &Fixture) -> Router {
        let docker = startup::discover_docker(
            Mode::Host,
            self.path.clone(),
            Policy {
                mount_root: "/srv".into(),
                reserved_ports: [22, 48100, 48101],
            },
            &fixture.0,
        )
        .await;
        assert!(docker.service().is_some());
        fixture
            .signed_panel()
            .with_container_databases(&fixture.0, docker)
            .with_maintenance(Maintenance::new(&fixture.0))
            .with_logs(Logs::open(&fixture.0))
            .router(Entry::Public)
    }
}

impl Drop for TestEngine {
    fn drop(&mut self) {
        self.task.abort();
        let _ = fs::remove_file(&self.path);
    }
}

async fn handle(
    req: Request<Incoming>,
    state: Arc<Mutex<State>>,
) -> Result<Response<Body>, Infallible> {
    let (parts, request_body) = req.into_parts();
    let path =
        percent_encoding::percent_decode_str(parts.uri.path().strip_prefix("/v1.41").unwrap())
            .decode_utf8()
            .unwrap();
    let payload = to_bytes(Body::new(request_body), 65536).await.unwrap();
    let mut state = state.lock().unwrap();
    let mut status = StatusCode::OK;
    let body = match (parts.method, path.as_ref()) {
        (Method::GET, "/version") => json!({"ApiVersion":"1.52"}),
        (Method::GET, "/containers/json") => {
            let mut rows = vec![json!({"Id":ADOPTABLE})];
            if state.container {
                rows.insert(0, json!({"Id":MANAGED}));
            }
            if parts.uri.query().is_none() {
                rows[0]["Ports"] =
                    json!([{"IP":"0.0.0.0","PublicPort":16380,"PrivatePort":6379,"Type":"tcp"}]);
            }
            if state.created_spec.is_some() {
                rows.push(json!({"Id":CREATED}));
            }
            json!(rows)
        }
        (Method::GET, "/images/json") => json!([{"Id":IMAGE}]),
        (Method::GET, path) if path == format!("/images/{IMAGE}/json") => {
            json!({"Id":IMAGE,"Size":1024,"RepoTags":["library/redis:7.4"],"RepoDigests":[]})
        }
        (Method::GET, path)
            if matches!(path, "/containers/new-db/json")
                || path == format!("/containers/{CREATED}/json") =>
        {
            if let Some(spec) = &state.created_spec {
                created_facts(spec, state.created_running)
            } else {
                status = StatusCode::NOT_FOUND;
                json!({})
            }
        }
        (Method::GET, path) if path.starts_with("/networks/") => {
            let name = path.strip_prefix("/networks/").unwrap();
            if state.created_network.as_deref() == Some(name) {
                json!({"Name":name,"Driver":"bridge"})
            } else {
                status = StatusCode::NOT_FOUND;
                json!({})
            }
        }
        (Method::POST, "/networks/create") => {
            let spec = decode(&payload);
            assert_eq!(spec["Driver"], "bridge");
            state.created_network = Some(spec["Name"].as_str().unwrap().into());
            state.changes.push("new-network");
            status = StatusCode::CREATED;
            json!({})
        }
        (Method::POST, "/volumes/create") => {
            let spec = decode(&payload);
            assert_eq!(spec["Labels"]["elysian.database"], "true");
            state.created_volume = Some(spec.clone());
            state.changes.push("new-volume");
            status = StatusCode::CREATED;
            spec
        }
        (Method::POST, "/containers/create") => {
            assert_eq!(parts.uri.query(), Some("name=new-db"));
            if state.reject_create {
                status = StatusCode::CONFLICT;
                json!({"message":"name collision"})
            } else {
                state.created_spec = Some(decode(&payload));
                state.changes.push("new-container");
                if state.create_receipt_lost {
                    status = StatusCode::INTERNAL_SERVER_ERROR;
                    json!({})
                } else {
                    status = StatusCode::CREATED;
                    json!({"Id":CREATED})
                }
            }
        }
        (Method::POST, path) if path == format!("/containers/{CREATED}/start") => {
            let records = decode(&fs::read(state.registration.as_ref().unwrap()).unwrap());
            assert_eq!(records[0]["state"], "needs-attention");
            assert_eq!(records[0]["containerId"], CREATED);
            state.changes.push("start-new");
            if state.start_failed {
                status = StatusCode::INTERNAL_SERVER_ERROR;
                json!({"message":"network not found raw Engine token"})
            } else {
                state.created_running = true;
                return Ok(empty());
            }
        }
        (Method::GET, path)
            if [MANAGED, ADOPTABLE, MISSING]
                .iter()
                .any(|id| path == format!("/containers/{id}/json")) =>
        {
            let id = path.split('/').nth(2).unwrap();
            if id == MISSING || id == MANAGED && !state.container {
                status = StatusCode::NOT_FOUND;
                json!({})
            } else {
                inspect(id, id == ADOPTABLE || state.running)
            }
        }
        (Method::GET, path) if path.ends_with("/stats") => {
            json!({"memory_stats":{"usage":536870912,"limit":2147483648u64}})
        }
        (Method::POST, path) if path == format!("/containers/{ADOPTABLE}/exec") => {
            let payload = decode(&payload);
            assert_eq!(
                payload["Env"],
                json!([format!("REDISCLI_AUTH={ADOPTION_PASSWORD}")])
            );
            assert_eq!(
                payload["Cmd"],
                json!([
                    "redis-cli",
                    "-h",
                    "127.0.0.1",
                    "-p",
                    "6379",
                    "--user",
                    "default",
                    "--no-auth-warning",
                    "PING"
                ])
            );
            state.execs += 1;
            status = StatusCode::CREATED;
            json!({"Id":EXEC})
        }
        (Method::POST, path) if path == format!("/exec/{EXEC}/start") => {
            return Ok(Response::new(Body::from(Bytes::from_static(
                b"\x01\x00\x00\x00\x00\x00\x00\x05PONG\n",
            ))));
        }
        (Method::GET, path) if path == format!("/exec/{EXEC}/json") => {
            json!({"ContainerID":if state.bad_exit_identity { MANAGED } else { ADOPTABLE }, "Running":false,"ExitCode":0})
        }
        (Method::GET, path) if path == format!("/volumes/{VOLUME}") => {
            if state.volume {
                json!({"Name":VOLUME,"Labels":{"elysian.database":"true","elysian.database.engine":"Redis","elysian.database.version":"7.4"}})
            } else {
                status = StatusCode::NOT_FOUND;
                json!({})
            }
        }
        (Method::POST, path) if path == format!("/containers/{MANAGED}/stop") => {
            state.running = false;
            state.changes.push("stop");
            return Ok(empty());
        }
        (Method::DELETE, path) if path == format!("/containers/{MANAGED}") => {
            assert!(!state.running);
            state.container = false;
            state.changes.push("container");
            return Ok(empty());
        }
        (Method::DELETE, path) if path == format!("/volumes/{VOLUME}") => {
            assert!(!state.container);
            state.volume = state.retain_volume;
            state.changes.push("volume");
            return Ok(empty());
        }
        (Method::GET, path) if path.starts_with("/volumes/elysian-db-") => {
            let name = path.strip_prefix("/volumes/").unwrap();
            match &state.created_volume {
                Some(facts) if facts["Name"] == name => facts.clone(),
                _ => {
                    status = StatusCode::NOT_FOUND;
                    json!({})
                }
            }
        }
        (Method::DELETE, path) if path.starts_with("/volumes/elysian-db-") => {
            let name = path.strip_prefix("/volumes/").unwrap();
            assert_eq!(state.created_volume.take().unwrap()["Name"], name);
            state.changes.push("remove-new-volume");
            return Ok(empty());
        }
        other => panic!("unexpected fixture request: {other:?}"),
    };
    Ok(Response::builder()
        .status(status)
        .body(Body::from(body.to_string()))
        .unwrap())
}

fn created_facts(spec: &Value, running: bool) -> Value {
    let mut info = inspect(CREATED, running);
    info["Name"] = json!("/new-db");
    info["Config"]["Image"] = spec["Image"].clone();
    info["Config"]["Labels"] = spec["Labels"].clone();
    let volume = &spec["HostConfig"]["Mounts"][0];
    info["Mounts"] =
        json!([{"Type":"volume","Name":volume["Source"],"Destination":volume["Target"]}]);
    info["NetworkSettings"]["Ports"] = spec["HostConfig"]["PortBindings"].clone();
    info
}

fn empty() -> Response<Body> {
    Response::builder()
        .status(StatusCode::NO_CONTENT)
        .body(Body::empty())
        .unwrap()
}

fn inspect(id: &str, running: bool) -> Value {
    let managed = id == MANAGED;
    let mut info = json!({
        "Id":id, "Name":if managed {"/managed"} else {"/adoptable"}, "Image":IMAGE,
        "Created":"2026-10-01T00:00:00Z",
        "State":{"Running":running,"Status":if running {"running"} else {"exited"}},
        "Config":{"Image":if managed {"redis:7.4"} else {IMAGE},"Env":[],"Labels":{}},
        "HostConfig":{}, "Mounts":[],
        "NetworkSettings":{"Networks":{"bridge":{}},"Ports":{"6379/tcp":[{"HostIp":"127.0.0.1","HostPort":"16379"}]}}
    });
    if managed {
        info["Config"]["Labels"] = json!({
            "elysian.managed":"true","elysian.database":"true","elysian.database.engine":"Redis",
            "elysian.database.version":"7.4","elysian.database.volume":VOLUME
        });
        info["Mounts"] = json!([{"Type":"volume","Name":VOLUME,"Destination":"/data"}]);
    }
    info
}
