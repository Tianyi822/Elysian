use super::*;
use rusqlite::OptionalExtension;
use std::{
    io::Write,
    os::unix::fs::{DirBuilderExt, OpenOptionsExt},
    process::Stdio,
    time::{SystemTime, UNIX_EPOCH},
};
use tokio::{
    io::{AsyncBufReadExt, BufReader},
    process::{Child, Command},
};

const WAIT: Duration = Duration::from_secs(12);

fn write_fixture(root: &Path, path: &str, value: Value) {
    let path = root.join(path);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
        .unwrap()
        .write_all(value.to_string().as_bytes())
        .unwrap();
}

fn seed(root: &Fixture, provider: &TcpListener) -> Fixture {
    seed_catalog(root, provider, tool_execution::snapshot())
}

fn seed_catalog(root: &Fixture, provider: &TcpListener, snapshot: Value) -> Fixture {
    seed_catalog_with_context(root, provider, snapshot, 8192)
}

fn seed_catalog_with_context(
    root: &Fixture,
    provider: &TcpListener,
    snapshot: Value,
    context_tokens: i64,
) -> Fixture {
    seed_catalog_with_limits(root, provider, snapshot, context_tokens, 4096)
}

fn seed_catalog_with_limits(
    root: &Fixture,
    provider: &TcpListener,
    snapshot: Value,
    context_tokens: i64,
    result_bytes: usize,
) -> Fixture {
    let fixture = Fixture(root.0.join("data"));
    fs::create_dir(&fixture.0).unwrap();
    let url = format!("http://{}", provider.local_addr().unwrap());
    let (store, profiles) = fixture.seed_with_context(
        &url,
        json!({
            "snapshot":snapshot,"runNumber":1,"input":"采样并说明读数",
            "limits":{"modelTimeoutSeconds":20,"modelResponseBytes":65536,"resultBytes":result_bytes,"queueCapacity":8}
        }), context_tokens,
    );
    let config = root.0.join("config/agent");
    fs::create_dir_all(&config).unwrap();
    drop(profiles);
    fs::rename(fixture.0.join("models.json"), config.join("models.json")).unwrap();
    drop(store);
    fixture
}

fn discovery_snapshot() -> Value {
    let mut snapshot = tool_execution::snapshot();
    snapshot.as_object_mut().unwrap().remove("eagerTools");
    snapshot["loadingBudget"] = json!({
        "estimator":"local-text/v1","toolDefinitionTokens":1024,
        "skillIndexTokens":512,"skillBodyTokens":2048
    });
    snapshot["tools"].as_array_mut().unwrap().push(json!({
        "name":"tool_search",
        "description":"按任务关键词、领域或精确工具名搜索并加载已授权工具。支持中文和英文，如容器列表、数据库、文件、日志、网站、技能、MCP、Bash。每次最多 5 项，匹配工具从下一次模型请求起可调用；搜索不执行实际操作。同一子目标最多连续搜索两次；无匹配或结果不适用时按目录摘要的 notes 能力边界判断，不要反复换词，用 nextOffset 继续分页。",
        "parameters":{"type":"object","properties":{
            "query":{"type":"string","minLength":1,"maxLength":256},
            "limit":{"type":"integer","minimum":1,"maximum":5},
            "offset":{"type":"integer","minimum":0,"maximum":512}
        },"required":["query"],"additionalProperties":false},
        "source":"tool-discovery","ref":{"id":"","revision":0},"readOnly":true,
        "metadata":{"domain":"tools","action":"search","effect":"read",
            "exposure":"agent","backend":"store","version":"1","readOnly":true}
    }));
    snapshot["digest"] = "".into();
    snapshot["digest"] = elysian_panel::tools::digest(snapshot.to_string().as_bytes()).into();
    snapshot
}

async fn start(root: &Fixture) -> (Child, String) {
    start_with_engine(root, &root.0.join("missing-docker.sock")).await
}

async fn start_with_engine(root: &Fixture, engine: &Path) -> (Child, String) {
    start_candidate(root, engine, false).await
}

async fn start_candidate(root: &Fixture, engine: &Path, docker_mode: bool) -> (Child, String) {
    let binary = std::env::var_os("ELYSIAN_TEST_CANDIDATE")
        .unwrap_or_else(|| env!("CARGO_BIN_EXE_elysian-candidate").into());
    let mut command = Command::new(binary);
    if docker_mode {
        command
            .env("ELYSIAN_DOCKER", "1")
            .env_remove("ELYSIAN_BARE_METAL");
    } else {
        command
            .env("ELYSIAN_BARE_METAL", "1")
            .env_remove("ELYSIAN_DOCKER");
    }
    let mut child = command
        .arg(&root.0)
        .args(["0", "0"])
        .env("HOME", &root.0)
        .env("ELYSIAN_DOCKER_SOCKET", engine)
        .env("ELYSIAN_CADDY_SOCKET", root.0.join("missing-caddy.sock"))
        .stdout(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
    let address = tokio::time::timeout(WAIT, async {
        while let Some(line) = lines.next_line().await.unwrap() {
            if let Some(rest) = line.strip_prefix("Rust 候选服务 public=") {
                return rest.split_whitespace().next().unwrap().to_owned();
            }
        }
        panic!("候选面板没有进入服务状态");
    })
    .await
    .unwrap();
    tokio::spawn(async move { while lines.next_line().await.is_ok_and(|line| line.is_some()) {} });
    (child, format!("http://{address}"))
}

async fn stop(child: &mut Child) {
    let pid = nix::unistd::Pid::from_raw(child.id().unwrap().try_into().unwrap());
    nix::sys::signal::kill(pid, nix::sys::signal::Signal::SIGTERM).unwrap();
    assert!(
        tokio::time::timeout(WAIT, child.wait())
            .await
            .unwrap()
            .unwrap()
            .success()
    );
}

async fn state(db: &Connection, status: &str) -> Value {
    wait_for_run(db, RUN, status).await
}

async fn wait_for_run(db: &Connection, id: &str, status: &str) -> Value {
    tokio::time::timeout(WAIT, async {
        loop {
            let raw: String = db
                .query_row("SELECT document FROM runs WHERE id=?", [id], |row| {
                    row.get(0)
                })
                .unwrap();
            let run: Value = serde_json::from_str(&raw).unwrap();
            if run["status"] == status {
                return run;
            }
            if matches!(
                run["status"].as_str(),
                Some("failed" | "cancelled" | "succeeded" | "interrupted" | "recovery-required")
            ) {
                panic!("expected {status}, got {}", run);
            }
            tokio::time::sleep(Duration::from_millis(30)).await;
        }
    })
    .await
    .unwrap_or_else(|_| {
        let (state, phase, usage, cursor): (String, String, Option<String>, Option<String>) = db
            .query_row(
                "SELECT state,document->>'$.phase',document->'$.usage',document->'$.resume'
                FROM runs WHERE id=?",
                [id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )
            .unwrap();
        panic!(
            "timed out waiting for {status}: {state}/{phase}, usage={usage:?}, cursor={cursor:?}"
        );
    })
}

#[tokio::test]
async fn candidate_restores_discovery_then_retries_pinned_inference_after_restart() {
    let root = Fixture::new();
    let provider = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let snapshot = discovery_snapshot();
    let fixture = seed_catalog(&root, &provider, snapshot.clone());
    let db = Connection::open(fixture.database()).unwrap();
    db.busy_timeout(Duration::from_secs(5)).unwrap();
    let requests = Arc::new(AtomicUsize::new(0));
    let router = Router::new().fallback({
        let requests = requests.clone();
        move |request: HttpRequest| {
            let requests = requests.clone();
            async move {
                assert_eq!(
                    request.headers()[header::AUTHORIZATION],
                    "Bearer frozen-key"
                );
                let n = requests.fetch_add(1, Ordering::SeqCst);
                let payload = axum::body::to_bytes(request.into_body(), 65536)
                    .await
                    .unwrap();
                let body: Value = serde_json::from_slice(&payload).unwrap();
                let names: Vec<_> = body["tools"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|tool| tool["function"]["name"].as_str().unwrap())
                    .collect();
                if n == 0 {
                    assert_eq!(names, ["tool_search"]);
                } else {
                    assert_eq!(names, ["tool_search", "platform_sample"]);
                }
                match n {
                    0 => Json(proposals(vec![proposal(
                        "find",
                        "tool_search",
                        r#"{"query":"查看面板内存"}"#,
                    )]))
                    .into_response(),
                    1 => (
                        StatusCode::TOO_MANY_REQUESTS,
                        [(header::RETRY_AFTER, "900")],
                        "retry",
                    )
                        .into_response(),
                    2 => {
                        let tool = body["messages"]
                            .as_array()
                            .unwrap()
                            .iter()
                            .find(|m| m["role"] == "tool")
                            .unwrap();
                        let receipt: Value =
                            serde_json::from_str(tool["content"].as_str().unwrap()).unwrap();
                        assert_eq!(receipt["result"]["retained"], json!(["platform_sample"]));
                        Json(proposals(vec![proposal(
                            "sample",
                            "platform_sample",
                            r#"{"scope":"host"}"#,
                        )]))
                        .into_response()
                    }
                    3 => {
                        let tool = body["messages"]
                            .as_array()
                            .unwrap()
                            .iter()
                            .rfind(|m| m["role"] == "tool")
                            .unwrap();
                        let receipt: Value =
                            serde_json::from_str(tool["content"].as_str().unwrap()).unwrap();
                        assert!(receipt["result"]["sampledAt"].is_string());
                        Json(response(false)).into_response()
                    }
                    _ => panic!("unexpected extra model request"),
                }
            }
        }
    });
    let upstream = tokio::spawn(async move { axum::serve(provider, router).await.unwrap() });
    let (mut child, _) = start(&root).await;
    let waiting = state(&db, "waiting-model").await;
    let wait = &waiting["wait"];
    assert_eq!(wait["attempts"], 1);
    assert_eq!(wait["reason"]["retryAfterSeconds"], 900);
    let logical_id = wait["requestId"].as_str().unwrap();
    stop(&mut child).await;
    assert_eq!(requests.load(Ordering::SeqCst), 2);
    let search: String = db
        .query_row(
            "SELECT document FROM calls WHERE run_id=? AND document->>'$.tool'='tool_search'",
            [RUN],
            |row| row.get(0),
        )
        .unwrap();
    let search: Value = serde_json::from_str(&search).unwrap();
    assert_eq!(search["status"], "succeeded");
    assert_eq!(search["result"]["snapshotDigest"], snapshot["digest"]);
    assert_eq!(search["result"]["loaded"], json!(["platform_sample"]));
    assert_eq!(search["result"]["retained"], json!(["platform_sample"]));
    assert_eq!(search["result"]["version"], "on-demand/v2");
    assert_eq!(search["result"]["total"], 1);
    assert!(search["modelContent"].is_string());
    db.execute(
        "UPDATE runs SET document=json_set(document,'$.wait.nextAt',?) WHERE id=?",
        params![AT, RUN],
    )
    .unwrap();
    let (mut child, _) = start(&root).await;
    let done = state(&db, "succeeded").await;
    assert_eq!(done["usage"]["calls"], 2);
    assert_eq!(done["usage"]["modelRequests"], 4);
    stop(&mut child).await;
    upstream.abort();
    let mut rows = db
        .prepare("SELECT document FROM model_requests WHERE run_id=? ORDER BY request_index")
        .unwrap();
    let records: Vec<Value> = rows
        .query_map([RUN], |row| row.get::<_, String>(0))
        .unwrap()
        .map(|row| serde_json::from_str(&row.unwrap()).unwrap())
        .collect();
    assert_eq!(records[1]["logicalId"], logical_id);
    assert_eq!(records[2]["logicalId"], logical_id);
    assert_eq!(records[2]["attempt"], 2);
    assert_ne!(records[3]["logicalId"], logical_id);
    assert_eq!(records[3]["attempt"], 1);
}

fn proposals(calls: Vec<Value>) -> Value {
    json!({"choices":[{"message":{"role":"assistant","tool_calls":calls},
        "finish_reason":"tool_calls"}],"usage":{"total_tokens":23}})
}

fn proposal(id: &str, name: &str, arguments: &str) -> Value {
    json!({"id":id,"type":"function","function":{"name":name,"arguments":arguments}})
}

#[tokio::test]
#[ignore = "requires the isolated OpenSSH credential fixture"]
async fn candidate_worker_replays_frozen_security_tools() {
    assert_eq!(
        std::env::var("ELYSIAN_TEST_SSH_FIXTURE").as_deref(),
        Ok("1")
    );
    let root = Fixture::new();
    let provider = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let definitions = [
        (
            "security_snapshot",
            "snapshot",
            "读取 SSH 状态、认证策略与密钥指纹，不读取密钥内容",
        ),
        (
            "security_users",
            "users",
            "读取最多 200 条托管系统账号状态，不含备注",
        ),
        (
            "security_login_records",
            "login-records",
            "读取最多 200 条 SSH 登录记录",
        ),
    ];
    let inventory: Value =
        serde_json::from_str(include_str!("../../../compat/go-inventory.json")).unwrap();
    let tools: Vec<_> = definitions
        .iter()
        .map(|(name, action, description)| {
            let frozen = inventory["tools"]
                .as_array()
                .unwrap()
                .iter()
                .find(|row| row["name"] == *name)
                .unwrap();
            json!({
                "name":name,"description":description,"source":"builtin",
                "catalogDigest":frozen["agentDigest"],"readOnly":true,
                "ref":{"id":"","revision":0},
                "parameters":{"type":"object","properties":{},"additionalProperties":false},
                "metadata":{"domain":"security","action":action,"effect":"read","exposure":"agent",
                    "backend":"domain","version":"1","readOnly":true,"default":true},
            })
        })
        .collect();
    let mut snapshot = tool_execution::snapshot();
    snapshot["eagerTools"] = json!(definitions.map(|(name, _, _)| name));
    snapshot["tools"] = json!(tools);
    snapshot["digest"] = "".into();
    snapshot["digest"] = elysian_panel::tools::digest(snapshot.to_string().as_bytes()).into();
    let fixture = seed_catalog_with_limits(&root, &provider, snapshot, 32768, 65536);
    let auth_log = root.0.join("logs");
    fs::create_dir_all(&auth_log).unwrap();
    let now = time::OffsetDateTime::now_utc()
        .format(&time::format_description::well_known::Rfc3339)
        .unwrap();
    let rows: String = (1..=201).map(|port| format!(
        "{now} fixture sshd[12]: Accepted publickey for ely-ssh-fixture from 192.0.2.5 port {} ssh2\n", 50000 + port
    )).collect();
    fs::write(auth_log.join("sshd.log"), rows).unwrap();
    let requests = Arc::new(AtomicUsize::new(0));
    let seen = requests.clone();
    let router = Router::new().fallback(move |request: HttpRequest| {
        let requests = requests.clone();
        async move {
            let payload = axum::body::to_bytes(request.into_body(), 65536)
                .await
                .unwrap();
            let body: Value = serde_json::from_slice(&payload).unwrap();
            let turn = requests.fetch_add(1, Ordering::SeqCst);
            if turn == 0 {
                return Json(proposals(
                    definitions
                        .iter()
                        .map(|(name, action, _)| proposal(action, name, "{}"))
                        .collect(),
                ));
            }
            assert_eq!(turn, 1);
            let receipts: Vec<Value> = body["messages"]
                .as_array()
                .unwrap()
                .iter()
                .filter(|message| message["role"] == "tool")
                .map(|message| serde_json::from_str(message["content"].as_str().unwrap()).unwrap())
                .collect();
            assert_eq!(receipts.len(), 3);
            assert_eq!(receipts[0]["result"]["rootPolicy"], "prohibit-password");
            let key = &receipts[0]["result"]["rootKey"];
            assert_eq!(key["present"], true);
            assert!(key["fingerprint"].as_str().unwrap().starts_with("SHA256:"));
            assert!(key.get("publicKey").is_none() && key.get("privateKey").is_none());
            let users = receipts[1]["result"]["users"].as_array().unwrap();
            let account = users
                .iter()
                .find(|account| account["name"] == "ely-ssh-fixture")
                .unwrap();
            assert!(account["note"].is_null());
            assert_eq!(receipts[2]["result"]["truncated"], true);
            assert_eq!(
                receipts[2]["result"]["records"].as_array().unwrap().len(),
                200
            );
            Json(response(false))
        }
    });
    let server = tokio::spawn(async move { axum::serve(provider, router).await.unwrap() });
    let (mut child, _) = start_candidate(&root, &root.0.join("missing-docker.sock"), true).await;
    let db = Connection::open(fixture.database()).unwrap();
    let done = state(&db, "succeeded").await;
    assert_eq!(done["usage"]["calls"], 3);
    assert_eq!(seen.load(Ordering::SeqCst), 2);
    stop(&mut child).await;
    server.abort();
    let replica = fs::read_to_string(fixture.replica()).unwrap();
    for (name, _, _) in definitions {
        assert!(replica.contains(name));
    }
    for secret in [
        "ssh-fixture-note",
        "ssh-ed25519 AAAA",
        "BEGIN OPENSSH PRIVATE KEY",
    ] {
        assert!(!replica.contains(secret));
    }
}

#[tokio::test]
async fn candidate_dispatches_frozen_docker_observation_versions() {
    const INSPECT: &str = "docker_container_inspect";
    const LOGS: &str = "docker_container_logs";
    const REGISTRY: &str = "docker_registry_list";
    const PROBE: &str = "docker_registry_probe";
    const LEGACY_HOST_CHECK: &str = "registry_host_check";
    const SEARCH: &str = "docker_image_search";
    const TAGS: &str = "docker_image_tags";
    const MANAGED: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    const USER: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
    const INTERNAL: &str = "cccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc";
    let descriptors: Vec<Value> = serde_json::from_str(include_str!(
        "../../../compat/docker-observation-catalog.json"
    ))
    .unwrap();
    let in_linux_fixture = fs::read_to_string("/proc/sys/kernel/hostname")
        .is_ok_and(|hostname| hostname.trim_end() == "0123456789ab");
    for version in ["1", "2", "3", "4", "5"] {
        let current = version == "5";
        let legacy = version == "1";
        let mut tools = vec![INSPECT, LOGS, REGISTRY];
        if current {
            tools.extend([PROBE, SEARCH, TAGS]);
        }
        if legacy {
            tools.push(LEGACY_HOST_CHECK);
        }
        let expected_calls = if current {
            9
        } else if legacy {
            5
        } else {
            4
        };
        let root = Fixture::new();
        let provider = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let engine_path = root.0.join("docker.sock");
        let engine = tokio::net::UnixListener::bind(&engine_path).unwrap();
        let capabilities: Vec<_> = tools
            .iter()
            .map(|&name| {
                let version = match name {
                    INSPECT => version,
                    LOGS if current => "2",
                    _ => "1",
                };
                let entry = descriptors
                    .iter()
                    .find(|entry| {
                        entry["schema"]["name"] == name
                            && entry["schema"]["metadata"]["version"] == version
                    })
                    .unwrap();
                let mut descriptor = entry["schema"].clone();
                descriptor["source"] = "builtin".into();
                descriptor["catalogDigest"] = entry["catalogDigest"].clone();
                descriptor["ref"] = json!({"id":"","revision":0});
                descriptor["readOnly"] = true.into();
                descriptor
            })
            .collect();
        let mut snapshot = tool_execution::snapshot();
        snapshot["tools"] = json!(capabilities);
        snapshot["eagerTools"] = json!(tools);
        snapshot["digest"] = "".into();
        snapshot["digest"] = elysian_panel::tools::digest(snapshot.to_string().as_bytes()).into();
        let fixture = seed_catalog_with_context(&root, &provider, snapshot, 32768);

        let engine = tokio::spawn(async move {
            let router = Router::new().fallback(move |request: HttpRequest| async move {
                assert_eq!(request.method(), "GET");
                let path = request.uri().path();
                if path == "/v1.41/version" {
                    return Json(json!({"ApiVersion":"1.52"})).into_response();
                }
                if path == "/v1.41/images/search" {
                    assert_eq!(request.uri().query(), Some("limit=10&term=redis"));
                    return Json(json!([{"name":"redis"},{"name":"library/redis"}])).into_response();
                }
                if path == "/v1.41/containers/json" {
                    let own = fs::read_to_string("/proc/sys/kernel/hostname").unwrap_or_default();
                    let own = own.trim_end();
                    let rows = if own.len() == 12 && own.bytes().all(|byte| byte.is_ascii_hexdigit()) {
                        json!([{"Id":format!("{own}{}", "0".repeat(52))}])
                    } else {
                        json!([])
                    };
                    return Json(rows).into_response();
                }
                let (id, operation) = path.strip_prefix("/v1.41/containers/").unwrap()
                    .split_once('/').unwrap();
                match operation {
                    "json" => {
                        let labels = match id {
                            MANAGED => json!({"elysian.managed":"true","elysian.database":"true",
                                "com.docker.compose.project":"stack","com.docker.compose.working_dir":"fixture-secret"}),
                            USER => json!({}),
                            INTERNAL => json!({"elysian.panel":"true"}),
                            _ => panic!("unexpected inspect {id}"),
                        };
                        Json(json!({"Id":id,"Name":"/fixture","Created":"2026-11-30T12:34:56Z",
                            "Image":"sha256:image","Path":"/bin/app","Args":["fixture-secret"],
                            "Config":{"Labels":labels,"Env":["SECRET=fixture-secret","ALPHA=x","SECRET=another"]},
                            "State":{"Status":"running","Health":{"Status":"healthy"},"OOMKilled":false},
                            "HostConfig":{"NetworkMode":"host","Privileged":true,"Memory":42},
                            "Mounts":[{"Type":"bind","Source":"/fixture-secret/docker.sock",
                                "Destination":"/work/socket","RW":true}],
                            "NetworkSettings":{"Networks":{"second":{"NetworkID":"b"},"first":{"IPAddress":"10.0.0.2"}}}
                        })).into_response()
                    }
                    "logs" if current && id == MANAGED => {
                        assert_eq!(request.uri().query(), Some("stderr=1&stdout=1&tail=100&timestamps=1"));
                        (StatusCode::SERVICE_UNAVAILABLE, "fixture-secret").into_response()
                    }
                    "logs" if id == (if current { USER } else { MANAGED }) => {
                        assert_eq!(request.uri().query(), Some("stderr=1&stdout=1&tail=2&timestamps=1"));
                        let payload = b"timestamp recent output\n";
                        let mut frame = vec![2, 0, 0, 0];
                        frame.extend((payload.len() as u32).to_be_bytes());
                        frame.extend(payload);
                        frame.into_response()
                    }
                    _ => panic!("unexpected request {}", request.uri()),
                }
            });
            axum::serve(engine, router).await.unwrap();
        });
        let requests = Arc::new(AtomicUsize::new(0));
        let expected_tools: Arc<[_]> = tools.into();
        let router = Router::new().fallback(move |request: HttpRequest| {
            let requests = requests.clone();
            let expected_tools = expected_tools.clone();
            async move {
                let turn = requests.fetch_add(1, Ordering::SeqCst);
                let payload = axum::body::to_bytes(request.into_body(), 65536).await.unwrap();
                let body: Value = serde_json::from_slice(&payload).unwrap();
                if turn == 0 {
                    let names: Vec<_> = body["tools"].as_array().unwrap().iter()
                        .map(|entry| entry["function"]["name"].as_str().unwrap()).collect();
                    assert_eq!(names, *expected_tools);
                    let detail = if current { json!({"id":MANAGED,"detail":true}) }
                        else if matches!(version, "2" | "3") {
                            json!({"id":INTERNAL,"database":{"id":"frozen","metrics":true}})
                        } else { json!({"id":INTERNAL}) };
                    let other_id = if current { INTERNAL } else { USER };
                    let log_id = if current { USER } else { MANAGED };
                    let mut calls = vec![
                        proposal("inspect", INSPECT, &detail.to_string()),
                        proposal("logs", LOGS, &format!(r#"{{"id":"{log_id}","tail":2e0}}"#)),
                        proposal("scope", LOGS, &json!({"id":other_id}).to_string()),
                        proposal("registry", REGISTRY, "{}"),
                    ];
                    if current {
                        calls.push(proposal("engine", LOGS, &json!({"id":MANAGED}).to_string()));
                        calls.push(proposal("tail", LOGS, &json!({"id":USER,"tail":501}).to_string()));
                        calls.push(proposal("probe", PROBE, r#"{"registry":"registry.internal"}"#));
                        calls.push(proposal("search", SEARCH, r#"{"term":"redis","registry":"docker.io"}"#));
                        calls.push(proposal("tags", TAGS, r#"{"name":"redis","registry":"registry.internal"}"#));
                    }
                    if legacy {
                        calls.push(proposal("host-check", LEGACY_HOST_CHECK, r#"{"host":"registry.internal"}"#));
                    }
                    return Json(proposals(calls));
                }
                assert_eq!(turn, 1);
                let receipts: Vec<Value> = body["messages"].as_array().unwrap().iter()
                    .filter(|message| message["role"] == "tool")
                    .map(|message| serde_json::from_str(message["content"].as_str().unwrap()).unwrap())
                    .collect();
                assert_eq!(receipts.len(), expected_calls);
                let known = receipts[0]["error"]["message"] != "面板自身容器身份未确认，暂不能访问此容器";
                assert!(!in_linux_fixture || known, "Linux fixture must exercise identified targets");
                if !current || known {
                    let detail = &receipts[0]["result"];
                    assert_eq!(detail["id"], if current { MANAGED } else { INTERNAL });
                    assert_eq!(detail["name"], "fixture");
                    assert_eq!(receipts[1]["result"], json!({
                        "lines":[{"t":"timestamp","stream":"stderr","line":"recent output"}],"truncated":false
                    }));
                    if current {
                        assert_eq!(detail["health"], "healthy");
                        assert_eq!(detail["ownership"], "database");
                        assert_eq!(detail["envKeys"], json!(["ALPHA","SECRET"]));
                        assert_eq!(detail["program"], "app");
                        assert_eq!(detail["argumentCount"], 1);
                        assert_eq!(detail["networks"][0], json!({"name":"first","ipv4":"10.0.0.2"}));
                        assert_eq!(detail["mounts"], json!([{"type":"bind","destination":"/work/socket","writable":true}]));
                        assert_eq!(detail["compose"], json!({"project":"stack"}));
                        assert_eq!(detail["exposure"], json!(["privileged","host-network","docker-socket","root-user"]));
                        assert_eq!(receipts[4]["error"]["code"], "docker-logs-failed");
                    } else {
                        assert!(detail.get("envKeys").is_none());
                        assert!(detail.get("mounts").is_none());
                    }
                } else {
                    assert_eq!(receipts[1]["error"]["code"], "docker-operation-rejected");
                }
                let rejection = &receipts[2]["error"];
                assert_eq!(rejection["code"], "docker-operation-rejected");
                assert_eq!(rejection["evidence"]["stage"], "preflight");
                if !current {
                    assert_eq!(rejection["message"], "Agent 只读取面板纳管容器的日志");
                } else {
                    if known {
                        assert_eq!(rejection["message"], "面板内部容器不可经 Agent 读取");
                    }
                    assert_eq!(receipts[5]["error"]["message"], "日志行数必须在 1 至 500 之间");
                    assert_eq!(receipts[6]["error"]["code"], "docker-registry-query-failed");
                    assert_eq!(receipts[7]["result"], json!({"names":["redis","library/redis"],"searchable":true}));
                    assert_eq!(receipts[8]["error"]["code"], "docker-registry-query-failed");
                }
                assert_eq!(receipts[3]["result"].as_array().unwrap().len(), 4);
                assert_eq!(receipts[3]["result"][0]["id"], "official");
                if legacy {
                    assert_eq!(receipts[4]["error"]["code"], "tool-failed");
                }
                assert!(!json!(receipts).to_string().contains("fixture-secret"));
                Json(response(false))
            }
        });
        let upstream = tokio::spawn(async move { axum::serve(provider, router).await.unwrap() });
        let (mut child, _) = start_with_engine(&root, &engine_path).await;
        let db = Connection::open(fixture.database()).unwrap();
        let done = state(&db, "succeeded").await;
        assert_eq!(done["usage"]["calls"], expected_calls, "inspect v{version}");
        stop(&mut child).await;
        upstream.abort();
        engine.abort();
        let replica = fs::read_to_string(fixture.replica()).unwrap();
        assert!(replica.contains("docker_container_logs"));
        assert!(!replica.contains("fixture-secret"));
    }
}

#[tokio::test]
async fn candidate_dispatches_frozen_docker_reads() {
    const WEB_ID: &str = "cccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc";
    const IMAGE_ID: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    const STOPPED_ID: &str = "dddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddd";
    const INTERNAL_ID: &str = "eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee";
    const BROKEN_ID: &str = "ffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff";
    let root = Fixture::new();
    let provider = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let engine_path = root.0.join("docker.sock");
    let engine = tokio::net::UnixListener::bind(&engine_path).unwrap();
    let reads = [
        (
            "docker_containers_list",
            "列出容器摘要，最多 200 条；超限时标记截断",
        ),
        (
            "docker_images_list",
            "列出镜像摘要，最多 200 条；超限时标记截断",
        ),
        (
            "docker_context_view",
            "返回面板 Docker 运行上下文事实：挂载根、保留端口与面板自身所在容器 ID（未识别时 identified 为 false）",
        ),
        ("docker_policy_view", "返回挂载根与保留端口这两条策略事实"),
        (
            "docker_self_container",
            "返回面板自身所在容器的 ID，未识别时 identified 为 false",
        ),
        (
            "docker_networks_list",
            "只读列出本机网络、网段和关联容器，结果有界",
        ),
        ("docker_volumes_list", "只读列出本机卷及引用容器，结果有界"),
        (
            "docker_host_capacity",
            "只读核对创建容器前的宿主容量：返回可用内存、系统保留量与 small/medium/large 各档位当前能否容纳，读数不可得时明确说明。不创建任何资源；提交创建时会按同一口径再核对一次",
        ),
        (
            "docker_container_stats",
            "只读采样指定本机容器的 CPU、内存、PID、网络和磁盘 IO。需要完整容器 ID；面板自身和内部容器拒绝",
        ),
        (
            "docker_image_inspect",
            "只读查看本机已安装镜像的完整 ID、名称、标签、摘要、大小和时间；不查询远程镜像库，不返回镜像构建历史或配置",
        ),
    ];
    let inventory: Value =
        serde_json::from_str(include_str!("../../../compat/go-inventory.json")).unwrap();
    let mut snapshot = tool_execution::snapshot();
    snapshot["tools"] = json!(reads.map(|(name, description)| {
        let descriptor = inventory["tools"]
            .as_array()
            .unwrap()
            .iter()
            .find(|schema| schema["name"] == name)
            .unwrap();
        let action = match name {
            "docker_networks_list" => "networks_list",
            "docker_volumes_list" => "volumes_list",
            "docker_host_capacity" => "host_capacity",
            "docker_container_stats" => "stats",
            "docker_image_inspect" => "inspect",
            _ => name,
        };
        let mut frozen = json!({"name":name,"description":description,"source":"builtin",
            "ref":{"id":"","revision":0},"readOnly":true,"catalogDigest":descriptor["agentDigest"],
            "parameters":{"additionalProperties":false,"properties":{},"type":"object"},
            "metadata":{"domain":"docker","action":action,"effect":"read","exposure":"agent",
                "backend":"domain","version":"1","readOnly":true,"default":true}});
        if matches!(name, "docker_container_stats" | "docker_image_inspect") {
            let (kind, id) = if name == "docker_container_stats" {
                ("docker-container", json!({"type":"string"}))
            } else {
                (
                    "docker-image",
                    json!({"description":"本地列表返回的完整对象 ID","type":"string"}),
                )
            };
            frozen["parameters"]["properties"] = json!({"id":id});
            frozen["parameters"]["required"] = json!(["id"]);
            frozen["metadata"]["resourceType"] = kind.into();
            frozen["metadata"]["resourceKeyArgument"] = "id".into();
        }
        frozen
    }));
    snapshot["eagerTools"] = json!(reads.map(|(name, _)| name));
    snapshot["digest"] = "".into();
    snapshot["digest"] = elysian_panel::tools::digest(snapshot.to_string().as_bytes()).into();
    let fixture = seed_catalog_with_context(&root, &provider, snapshot, 32768);
    let db = Connection::open(fixture.database()).unwrap();
    db.busy_timeout(Duration::from_secs(5)).unwrap();
    let provider_received = Arc::new(tokio::sync::Notify::new());
    let ready = Arc::new(tokio::sync::Notify::new());

    let engine = tokio::spawn(async move {
        let volume_reads = Arc::new(AtomicUsize::new(0));
        let container_lists = Arc::new(AtomicUsize::new(0));
        let router = Router::new().fallback(move |request: HttpRequest| {
            let volume_reads = volume_reads.clone();
            let container_lists = container_lists.clone();
            async move {
                assert_eq!(request.method(), "GET");
                match request.uri().path() {
                    "/v1.41/version" => Json(json!({"ApiVersion":"1.52"})),
                    "/v1.41/containers/json" => {
                        assert_eq!(request.uri().query(), Some("all=1"));
                        if container_lists.fetch_add(1, Ordering::SeqCst) == 0
                            && fs::read_to_string("/proc/sys/kernel/hostname")
                                .is_ok_and(|name| name.trim_end() == "0123456789ab")
                        {
                            return Json(json!([{"Id":format!("0123456789ab{}", "0".repeat(52))}]));
                        }
                        Json(json!([{"Id":WEB_ID,"Names":["/web"],
                        "NetworkSettings":{"Networks":{"edge":{"NetworkID":"net"}}},
                        "Mounts":[{"Type":"volume","Name":"config"}]}]))
                    }
                    path if path
                        .strip_prefix("/v1.41/containers/")
                        .and_then(|id| id.strip_suffix("/json"))
                        == Some(WEB_ID) =>
                    {
                        Json(json!({"Id":WEB_ID,"Name":"/web",
                    "Created":"2026-11-30T12:34:56Z","Mounts":[],
                    "State":{"Status":"running"},"Config":{"Env":["API_TOKEN=fixture-secret"]},
                    "HostConfig":{},"Image":"sha256:image"}))
                    }
                    "/v1.41/images/json" => Json(json!([{"Id":"small"},{"Id":"large"}])),
                    path if path == format!("/v1.41/containers/{WEB_ID}/stats") => {
                        assert_eq!(request.uri().query(), Some("stream=false"));
                        Json(json!({"pids_stats":{"current":2}}))
                    }
                    path if path == format!("/v1.41/containers/{STOPPED_ID}/json") =>
                        Json(json!({"Id":STOPPED_ID,"Config":{},"State":{"Status":"exited"}})),
                    path if path == format!("/v1.41/containers/{INTERNAL_ID}/json") =>
                        Json(json!({"Id":INTERNAL_ID,"Config":{"Labels":{"elysian.panel":"true"}}})),
                    path if path == format!("/v1.41/containers/{BROKEN_ID}/json") =>
                        Json(json!({"Id":BROKEN_ID,"Config":{},"State":{"Running":true}})),
                    path if path == format!("/v1.41/containers/{BROKEN_ID}/stats") => Json(json!([])),
                    "/v1.41/images/small/json" => {
                        Json(json!({"Id":"small","Size":1000000,"RepoTags":["demo:v1"]}))
                    }
                    path if path == format!("/v1.41/images/{IMAGE_ID}/json") =>
                        Json(json!({"Id":format!("sha256:{IMAGE_ID}"),"Size":2500000,
                            "RepoTags":["demo:v1","demo:dev"],"Config":{"Env":["API_TOKEN=fixture-secret"]}})),
                    "/v1.41/images/large/json" => Json(json!({"Id":"large","Size":1000000,
                    "RepoTags":[format!("fixture/{}:v1", "a".repeat(5000))]})),
                    "/v1.41/networks" => Json(json!([{"Id":"net","Name":"edge","Driver":"bridge",
                    "IPAM":{"Config":[{"Subnet":"10.0.0.0/24"}]}}])),
                    "/v1.41/volumes" => match volume_reads.fetch_add(1, Ordering::SeqCst) {
                        0 => Json(json!({"Volumes":[{"Name":"config","Driver":"local",
                        "Labels":{"com.docker.compose.project":"app"},"Mountpoint":"/private-mount",
                        "Options":{"password":"fixture-secret"}}]})),
                        1 => Json(json!({"Volumes":{"message":"internal-engine-detail"}})),
                        _ => panic!("unexpected extra volume request"),
                    },
                    _ => panic!("unexpected Docker request: {}", request.uri()),
                }
            }
        });
        axum::serve(engine, router).await.unwrap();
    });
    let requests = Arc::new(AtomicUsize::new(0));
    let router = Router::new().fallback({
        let requests = requests.clone();
        let provider_received = provider_received.clone();
        let ready = ready.clone();
        move |request: HttpRequest| {
            let requests = requests.clone();
            let provider_received = provider_received.clone();
            let ready = ready.clone();
            async move {
                let payload = axum::body::to_bytes(request.into_body(), 65536)
                    .await
                    .unwrap();
                let body: Value = serde_json::from_slice(&payload).unwrap();
                match requests.fetch_add(1, Ordering::SeqCst) {
                    0 => {
                        provider_received.notify_one();
                        ready.notified().await;
                        let names: Vec<_> = body["tools"]
                            .as_array()
                            .unwrap()
                            .iter()
                            .map(|tool| tool["function"]["name"].as_str().unwrap())
                            .collect();
                        assert_eq!(names, reads.map(|(name, _)| name));
                        Json(proposals(
                            reads
                                .into_iter()
                                .map(|(name, _)| {
                                    let args = match name {
                                        "docker_container_stats" => json!({"id":WEB_ID}),
                                        "docker_image_inspect" => {
                                            json!({"id":format!("sha256:{IMAGE_ID}")})
                                        }
                                        _ => json!({}),
                                    };
                                    proposal(name, name, &args.to_string())
                                })
                                .collect(),
                        ))
                    }
                    1 => {
                        let receipts: Vec<Value> = body["messages"]
                            .as_array()
                            .unwrap()
                            .iter()
                            .filter(|message| message["role"] == "tool")
                            .map(|message| {
                                serde_json::from_str(message["content"].as_str().unwrap()).unwrap()
                            })
                            .collect();
                        assert_eq!(receipts.len(), reads.len());
                        assert_eq!(receipts[0]["result"][0]["id"], WEB_ID, "{}", receipts[0]);
                        assert!(!receipts[0].to_string().contains("fixture-secret"));
                        assert_eq!(receipts[1]["result"].as_array().unwrap().len(), 1);
                        assert_eq!(receipts[1]["result"][0]["id"], "small");
                        let context = &receipts[2]["result"];
                        let note = match context["panel_runtime"].as_str() {
                            Some("host") => "面板直接运行在宿主机，没有自身容器 ID",
                            Some("container") => "已识别面板自身容器",
                            Some("unknown") => "面板运行位置未能确认，扩展容器路径暂不可用",
                            _ => panic!("unexpected runtime: {context}"),
                        };
                        assert_eq!(context["runtime_note"], note);
                        assert_eq!(
                            receipts[3]["result"]["reserved_ports"],
                            receipts[2]["result"]["reserved_ports"]
                        );
                        assert_eq!(
                            receipts[4]["result"]["identified"],
                            context["panel_runtime"] == "container"
                        );
                        let known = context["panel_runtime"] != "unknown";
                        let expected_members = if known {
                            json!([{"id":WEB_ID,"name":"web"}])
                        } else {
                            json!([])
                        };
                        let networks = &receipts[5]["result"];
                        assert_eq!(networks["membershipAvailable"], known);
                        assert_eq!(
                            networks["items"][0]["subnets"],
                            json!([{"subnet":"10.0.0.0/24"}])
                        );
                        assert_eq!(networks["items"][0]["containers"], expected_members);
                        let volumes = &receipts[6]["result"];
                        assert_eq!(volumes["membershipAvailable"], known);
                        assert_eq!(volumes["items"][0]["usedBy"], expected_members);
                        assert_eq!(volumes["items"][0]["compose"], json!({"project":"app"}));
                        assert!(!volumes.to_string().contains("fixture-secret"));
                        let capacity = &receipts[7]["result"];
                        if capacity["available"] == true {
                            assert_eq!(capacity["tiers"].as_array().unwrap().len(), 3);
                        } else {
                            assert_eq!(capacity["tiers"], json!([]));
                            assert_eq!(capacity["reason"], "无法读取宿主内存读数");
                        }
                        let image = &receipts[9]["result"];
                        assert_eq!(image["id"], IMAGE_ID);
                        assert_eq!(image["sizeMb"], 3);
                        assert_eq!(image["otherTags"], json!(["demo:v1"]));
                        assert!(!image.to_string().contains("fixture-secret"));
                        if known {
                            let stats = &receipts[8]["result"];
                            assert_eq!(stats["id"], WEB_ID);
                            assert_eq!(stats["pids"], 2);
                            assert_eq!(stats["cpuPercent"], Value::Null);
                        } else {
                            let error = &receipts[8]["error"];
                            assert_eq!(error["code"], "docker-operation-rejected");
                            assert_eq!(error["evidence"]["execution"], "not-started");
                            assert_eq!(error["evidence"]["changes"], "none");
                            assert_eq!(error["evidence"]["recovery"], "correct");
                            assert_eq!(error["evidence"]["stage"], "preflight");
                        }
                        let mut next = vec![proposal("bad-inventory", "docker_volumes_list", "{}")];
                        if known {
                            next.extend(
                                [
                                    ("stopped", STOPPED_ID),
                                    ("internal", INTERNAL_ID),
                                    ("broken", BROKEN_ID),
                                ]
                                .map(|(call, id)| {
                                    proposal(
                                        call,
                                        "docker_container_stats",
                                        &json!({"id":id}).to_string(),
                                    )
                                }),
                            );
                        }
                        Json(proposals(next))
                    }
                    2 => {
                        let messages = body["messages"].as_array().unwrap();
                        let group = messages
                            .iter()
                            .rfind(|message| {
                                message["role"] == "assistant" && message["tool_calls"].is_array()
                            })
                            .unwrap()["tool_calls"]
                            .as_array()
                            .unwrap();
                        let tool_message = |index: usize| {
                            let id = &group[index]["id"];
                            messages
                                .iter()
                                .find(|message| {
                                    message["role"] == "tool" && &message["tool_call_id"] == id
                                })
                                .unwrap()
                        };
                        if group.len() > 1 {
                            assert_eq!(group.len(), 4);
                            let stopped = tool_message(1);
                            let stopped: Value =
                                serde_json::from_str(stopped["content"].as_str().unwrap()).unwrap();
                            assert_eq!(stopped["result"]["status"], "exited");
                            assert_eq!(stopped["result"]["pids"], Value::Null);
                            let internal: Value =
                                serde_json::from_str(tool_message(2)["content"].as_str().unwrap())
                                    .unwrap();
                            assert_eq!(
                                internal["error"]["message"],
                                "面板内部容器不可经 Agent 读取"
                            );
                            assert_eq!(internal["error"]["evidence"]["stage"], "preflight");
                            let broken: Value =
                                serde_json::from_str(tool_message(3)["content"].as_str().unwrap())
                                    .unwrap();
                            assert_eq!(broken["error"]["code"], "docker-observation-failed");
                            assert_eq!(broken["error"]["message"], "容器统计响应格式无效");
                        }
                        let last = tool_message(0);
                        let content = last["content"].as_str().unwrap();
                        let failure: Value = serde_json::from_str(content).unwrap();
                        assert_eq!(failure["error"]["code"], "docker-observation-failed");
                        assert_eq!(failure["error"]["message"], "Docker 卷清单响应格式无效");
                        assert!(!content.contains("internal-engine-detail"));
                        Json(response(false))
                    }
                    _ => panic!("unexpected extra model request"),
                }
            }
        }
    });
    let upstream = tokio::spawn(async move { axum::serve(provider, router).await.unwrap() });
    let (mut child, _) = start_with_engine(&root, &engine_path).await;
    tokio::time::timeout(WAIT, provider_received.notified())
        .await
        .expect("candidate did not reach the fixture model");
    for (blocker, target) in [("stats-conflict", WEB_ID), ("stats-unrelated", IMAGE_ID)] {
        db.execute(
            "INSERT INTO resource_leases(id,state,document) VALUES(?,'held',?)",
            params![
                blocker,
                json!({"claims":[{"kind":"docker-container","authority":"local",
                "key":format!("/{target}"),"access":"write"}]})
                .to_string()
            ],
        )
        .unwrap();
    }
    ready.notify_one();
    state(&db, "waiting-resource").await;
    let (operation_id, call_id): (String, String) = db.query_row(
        "SELECT id,document->>'$.callId' FROM operations
         WHERE run_id=? AND state='waiting-resource' AND document->>'$.modelCallId'='docker_container_stats'",
        [RUN], |row| Ok((row.get(0)?, row.get(1)?)),
    ).unwrap();
    db.execute(
        "UPDATE resource_leases SET state='released' WHERE id='stats-conflict'",
        [],
    )
    .unwrap();
    let done = state(&db, "succeeded").await;
    let calls = done["usage"]["calls"].as_u64().unwrap() as usize;
    assert!([reads.len() + 1, reads.len() + 4].contains(&calls));
    stop(&mut child).await;
    upstream.abort();
    engine.abort();
    let facts: (i64, i64, i64, i64) = db
        .query_row(
            "SELECT (SELECT count(*) FROM calls WHERE run_id=?1 AND state='succeeded'
                 AND document->>'$.result' IS NOT NULL AND document NOT LIKE '%fixture-secret%'),
                (SELECT count(*) FROM operations WHERE run_id=?1 AND state='completed'
                 AND document->>'$.decisionSource'='trusted-read-only'),
                (SELECT count(*) FROM resource_leases WHERE run_id=?1 AND state='released'),
                (SELECT count(*) FROM calls WHERE run_id=?1 AND state='failed'
                 AND document->>'$.error.code'='docker-observation-failed'
                 AND document->>'$.error.message'='Docker 卷清单响应格式无效')",
            [RUN],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )
        .unwrap();
    let calls = i64::try_from(calls).unwrap();
    let success = if calls == reads.len() as i64 + 1 {
        calls - 2
    } else {
        calls - 3
    };
    assert_eq!(facts, (success, calls, calls, 1));
    let (call, lease): (String, String) = db
        .query_row(
            "SELECT CAST(c.document AS TEXT),CAST(l.document AS TEXT)
         FROM calls c JOIN resource_leases l ON l.operation_id=c.document->>'$.operationId'
         WHERE c.run_id=? AND c.document->>'$.tool'='docker_container_stats'
         AND c.document->>'$.modelCallId'='docker_container_stats'",
            [RUN],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    let call: Value = serde_json::from_str(&call).unwrap();
    let lease: Value = serde_json::from_str(&lease).unwrap();
    assert_eq!(
        lease["claims"],
        json!([{"kind":"docker-container","authority":"local",
        "key":format!("/{WEB_ID}"),"access":"read"}])
    );
    assert_eq!(call["evidence"], call["error"]["evidence"]);
    assert_eq!(call["operationId"], operation_id);
    assert_eq!(call["id"], call_id);
    let records = fs::read_to_string(fixture.replica()).unwrap();
    assert!(records.contains("docker_containers_list"));
    assert!(records.contains("docker_volumes_list"));
    assert!(!records.contains("fixture-secret"));
    assert!(!records.contains("internal-engine-detail"));
}

fn local_descriptor(
    name: &str,
    source: &str,
    action: &str,
    description: &str,
    parameters: Value,
) -> Value {
    json!({"name":name,"source":source,"description":description,"parameters":parameters,
            "ref":{"id":"","revision":0},"readOnly":true,"metadata":{
                "domain":"agent","action":action,"effect":"read","exposure":"agent",
                "version":"1","readOnly":true}})
}

fn local_tool_snapshot() -> Value {
    let plan = local_descriptor(
        "update_plan",
        "task-plan",
        "update-plan",
        "规划并更新当前轮复杂任务的进度。提交完整的有序步骤列表，保留仍属同一步骤的稳定 ID；状态为 pending、in_progress 或 completed，最多一个进行中。问答、只读查询和单一交付目标的简单任务无需计划；只有 3 个及以上可独立检查的步骤、跨多个领域或要依据中间结果决策时才使用。根据新发现可增删或调整步骤，开始执行及确认完成时更新；只有结果已确认才标记完成，最终答复前核对。计划不授予执行权限。",
        json!({"type":"object","properties":{"steps":{"type":"array","minItems":1,"maxItems":20,
            "items":{"type":"object","properties":{
                "id":{"type":"string","minLength":1,"maxLength":64},
                "title":{"type":"string","minLength":1,"maxLength":200},
                "status":{"type":"string","enum":["pending","in_progress","completed"]}
            },"required":["id","title","status"],"additionalProperties":false}
        }},"required":["steps"],"additionalProperties":false}),
    );
    let history = local_descriptor(
        "task_history",
        "task-history",
        "task-history",
        "只读检索当前任务的持久事件、工具回执和模型回复。支持证据引用 runId:eventSeq、关键词和增量游标；每次最多20项、16KiB。长记录按原引用与 nextOffset 分段读取。用于压缩后追溯原始事实，不能读取其他任务，不授予执行权限。",
        json!({"type":"object","properties":{
            "reference":{"type":"string","maxLength":200},
            "keyword":{"type":"string","maxLength":200},
            "cursor":{"type":"string","maxLength":32},
            "offset":{"type":"integer","minimum":0}
        },"additionalProperties":false}),
    );
    let mut snapshot = json!({"digest":"","environment":{"sessionId":SESSION},
        "toolLoading":"on-demand/v2","tools":[plan,history],
        "loadingBudget":{"estimator":"local-text/v1","toolDefinitionTokens":1024,"skillIndexTokens":512,"skillBodyTokens":2048}});
    snapshot["digest"] = elysian_panel::tools::digest(snapshot.to_string().as_bytes()).into();
    snapshot
}

fn input_snapshot() -> Value {
    let mut snapshot = local_tool_snapshot();
    snapshot["tools"].as_array_mut().unwrap().push(local_descriptor(
        "request_user_input", "user-input", "request-user-input",
        "缺少会影响结论或操作的目标、范围或偏好时，请用户选择后继续原任务。一次 1–3 题，每题 2–3 个单选项，用户也可自行填写。必须单独调用，不能与其他工具混批；已有明确默认值、可通过工具查询的信息和模型服务错误不应提问。用户回答不授予额外执行权限。",
        json!({"type":"object","properties":{"questions":{"type":"array","minItems":1,"maxItems":3,"items":{
            "type":"object","properties":{
                "id":{"type":"string","minLength":1,"maxLength":64},
                "header":{"type":"string","minLength":1,"maxLength":40},
                "question":{"type":"string","minLength":1,"maxLength":1000},
                "recommendedOptionId":{"type":"string","maxLength":64},
                "options":{"type":"array","minItems":2,"maxItems":3,"items":{"type":"object","properties":{
                    "id":{"type":"string","minLength":1,"maxLength":64},
                    "label":{"type":"string","minLength":1,"maxLength":100},
                    "description":{"type":"string","minLength":1,"maxLength":300}
                },"required":["id","label","description"],"additionalProperties":false}}
            },"required":["id","header","question","options"],"additionalProperties":false
        }}},"required":["questions"],"additionalProperties":false}),
    ));
    snapshot["digest"] = "".into();
    snapshot["digest"] = elysian_panel::tools::digest(snapshot.to_string().as_bytes()).into();
    snapshot
}

#[tokio::test]
async fn candidate_suspends_for_input_and_resumes_after_restart_and_http_answer() {
    const QUESTIONS: &str = r#"{"questions":[{"id":"scope","header":"范围","question":"选择检查范围","recommendedOptionId":"host","options":[
        {"id":"host","label":"主机","description":"读取主机指标"},
        {"id":"process","label":"进程","description":"读取进程指标"}
    ]}]}"#;
    let root = Fixture::new();
    let provider = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let fixture = seed_catalog(&root, &provider, input_snapshot());
    seed_auth(&root);
    let db = Connection::open(fixture.database()).unwrap();
    db.busy_timeout(Duration::from_secs(5)).unwrap();
    let requests = Arc::new(AtomicUsize::new(0));
    let router = Router::new().fallback({
        let requests = requests.clone();
        move |request: HttpRequest| {
            let requests = requests.clone();
            async move {
                let bytes = axum::body::to_bytes(request.into_body(), 65536)
                    .await
                    .unwrap();
                let body: Value = serde_json::from_slice(&bytes).unwrap();
                let results: Vec<Value> = body["messages"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .filter(|msg| msg["role"] == "tool")
                    .map(|msg| serde_json::from_str(msg["content"].as_str().unwrap()).unwrap())
                    .collect();
                Json(match requests.fetch_add(1, Ordering::SeqCst) {
                    0 => proposals(vec![
                        proposal(
                            "mixed-plan",
                            "update_plan",
                            r#"{"steps":[{"id":"check","title":"检查","status":"pending"}]}"#,
                        ),
                        proposal("mixed-input", "request_user_input", QUESTIONS),
                    ]),
                    1 => {
                        assert_eq!(results.len(), 2);
                        assert!(results.iter().all(|value| {
                            value["error"]["code"] == "invalid-user-input"
                                && value["error"]["message"]
                                    .as_str()
                                    .unwrap()
                                    .contains("必须单独调用")
                        }));
                        proposals(vec![proposal(
                            "invalid",
                            "request_user_input",
                            r#"{"questions":[]}"#,
                        )])
                    }
                    2 => {
                        assert_eq!(results[2]["error"]["code"], "invalid-user-input");
                        proposals(vec![proposal("ask", "request_user_input", QUESTIONS)])
                    }
                    3 => {
                        assert_eq!(results[3]["result"]["answers"]["scope"]["optionId"], "host");
                        assert_eq!(
                            results[3]["result"]["questions"][0]["recommendedOptionId"],
                            "host"
                        );
                        response(false)
                    }
                    _ => panic!("unexpected model request"),
                })
            }
        }
    });
    let upstream = tokio::spawn(async move { axum::serve(provider, router).await.unwrap() });
    let (mut child, _) = start(&root).await;
    let waiting = state(&db, "waiting-input").await;
    assert_eq!(waiting["usage"]["calls"], 4);
    assert!(waiting["plan"].is_null());
    assert_eq!(waiting["resume"]["callIndex"], 0);
    let raw: String = db
        .query_row(
            "SELECT document FROM user_inputs WHERE run_id=? AND state='pending'",
            [RUN],
            |row| row.get(0),
        )
        .unwrap();
    let question: Value = serde_json::from_str(&raw).unwrap();
    let question_id = question["id"].as_str().unwrap();
    assert_eq!(question["modelCallId"], "ask");
    stop(&mut child).await;
    assert_eq!(requests.load(Ordering::SeqCst), 3);
    let (mut child, address) = start(&root).await;
    state(&db, "waiting-input").await;
    let client = reqwest::Client::new();
    let answer = |option| {
        client
            .post(format!(
                "{address}/api/agent/runs/{RUN}/user-inputs/{question_id}/answer"
            ))
            .header(header::ORIGIN, &address)
            .header(header::COOKIE, "elysian_session=worker-test")
            .header(header::CONTENT_TYPE, "application/json")
            .body(
                json!({"requestId":"answer-host","answers":{"scope":{"optionId":option}}})
                    .to_string(),
            )
    };
    assert_eq!(
        answer("missing").send().await.unwrap().status(),
        StatusCode::BAD_REQUEST
    );
    for _ in 0..2 {
        let reply = answer("host").send().await.unwrap();
        let status = reply.status();
        let body = reply.text().await.unwrap();
        assert_eq!(status, StatusCode::OK, "{body}");
        let body: Value = serde_json::from_str(&body).unwrap();
        assert_eq!(body["userInput"]["id"], question_id);
        assert_eq!(body["userInput"]["status"], "answered");
    }
    let done = state(&db, "succeeded").await;
    assert_eq!(done["usage"]["calls"], 4);
    assert_eq!(done["usage"]["modelRequests"], 4);
    let facts: (i64, i64, i64) = db
        .query_row(
            "SELECT (SELECT COUNT(*) FROM user_inputs WHERE run_id=?1 AND state='answered'),
                (SELECT COUNT(*) FROM operations WHERE run_id=?1),
                (SELECT COUNT(*) FROM resource_leases WHERE run_id=?1)",
            [RUN],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .unwrap();
    assert_eq!(facts, (1, 0, 0));
    stop(&mut child).await;
    upstream.abort();
}

#[tokio::test]
async fn candidate_checks_plan_completion_and_reads_only_current_task_history() {
    let root = Fixture::new();
    let provider = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let fixture = seed_catalog(&root, &provider, local_tool_snapshot());
    let db = Connection::open(fixture.database()).unwrap();
    db.busy_timeout(Duration::from_secs(5)).unwrap();
    db.execute(
        "INSERT INTO tasks(id,request_id,input,document,session_id) VALUES('foreign-task','foreign','{}',?,?)",
        params![json!({"id":"foreign-task","sessionId":SESSION,"kind":"agent"}).to_string(), SESSION],
    ).unwrap();
    db.execute(
        "INSERT INTO runs(id,task_id,state,created_at,document,session_id,request_id,run_number)
            VALUES('foreign-run','foreign-task','succeeded',?,?,?,'foreign',1)",
        params![AT, json!({"id":"foreign-run","taskId":"foreign-task","sessionId":SESSION,"status":"succeeded","createdAt":AT,"lastSeq":"1"}).to_string(), SESSION],
    ).unwrap();
    db.execute("INSERT INTO run_events(run_id,seq,document) VALUES('foreign-run',1,?)",
        [json!({"runId":"foreign-run","seq":"1","type":"plan/update","data":{"secret":"隔离证据"},"at":AT}).to_string()]).unwrap();
    let requests = Arc::new(AtomicUsize::new(0));
    let router =
        Router::new().fallback({
            let requests = requests.clone();
            move |request: HttpRequest| {
                let requests = requests.clone();
                async move {
                    let bytes = axum::body::to_bytes(request.into_body(), 65536)
                        .await
                        .unwrap();
                    let body: Value = serde_json::from_slice(&bytes).unwrap();
                    let messages = body["messages"].as_array().unwrap();
                    let result = |name: &str, index: usize| -> Value {
                        let id = messages
                            .iter()
                            .flat_map(|m| m["tool_calls"].as_array().into_iter().flatten())
                            .filter(|call| call["function"]["name"] == name)
                            .nth(index)
                            .unwrap()["id"]
                            .as_str()
                            .unwrap();
                        let message = messages.iter().find(|m| m["tool_call_id"] == id).unwrap();
                        serde_json::from_str(message["content"].as_str().unwrap()).unwrap()
                    };
                    Json(match requests.fetch_add(1, Ordering::SeqCst) {
                        0 => {
                            assert_eq!(body["tools"][0]["function"]["name"], "update_plan");
                            proposals(vec![proposal(
                                "plan",
                                "update_plan",
                                r#"{"steps":[
                            {"id":"observe","title":"  记录本任务证据  ","status":"in_progress"}
                        ]}"#,
                            )])
                        }
                        1 => {
                            let plan = result("update_plan", 0);
                            assert_eq!(plan["result"]["revision"], 1);
                            assert_eq!(plan["result"]["steps"][0]["title"], "记录本任务证据");
                            response(false)
                        }
                        2 => {
                            assert!(messages.iter().any(|m| {
                                m["content"]
                                    .as_str()
                                    .is_some_and(|text| text.contains("结束核对发现计划未完成"))
                            }));
                            proposals(vec![
                                proposal("history", "task_history", r#"{"keyword":"plan/update"}"#),
                                proposal(
                                    "foreign",
                                    "task_history",
                                    r#"{"reference":"foreign-run:1"}"#,
                                ),
                            ])
                        }
                        3 => {
                            let history = result("task_history", 0);
                            let items = history["result"]["items"].as_array().unwrap();
                            let plan_event = items
                                .iter()
                                .find(|item| item["detail"]["event"]["type"] == "plan/update")
                                .unwrap();
                            assert_eq!(
                                plan_event["detail"]["call"]["result"]["steps"][0]["id"],
                                "observe"
                            );
                            assert!(items.iter().all(|item| {
                                item["reference"].as_str().unwrap().starts_with(RUN)
                            }));
                            assert_eq!(result("task_history", 1)["result"]["items"], json!([]));
                            proposals(vec![proposal(
                                "completed",
                                "update_plan",
                                r#"{"steps":[
                            {"id":"observe","title":"记录本任务证据","status":"completed"}
                        ]}"#,
                            )])
                        }
                        4 => {
                            assert_eq!(result("update_plan", 1)["result"]["revision"], 2);
                            response(false)
                        }
                        _ => panic!("unexpected extra model request"),
                    })
                }
            }
        });
    let upstream = tokio::spawn(async move { axum::serve(provider, router).await.unwrap() });
    let (mut child, _) = start(&root).await;
    let done = state(&db, "succeeded").await;
    assert_eq!(done["completionChecks"], 1);
    assert_eq!(done["plan"]["revision"], 2);
    assert_eq!(done["plan"]["steps"][0]["status"], "completed");
    assert_eq!(done["usage"]["calls"], 4);
    assert_eq!(done["usage"]["modelRequests"], 5);
    let facts: (i64, i64, i64) = db
        .query_row(
            "SELECT (SELECT COUNT(*) FROM calls WHERE run_id=?1 AND state='succeeded'
                   AND document->>'$.modelContent'<>'' AND document->>'$.operationId' IS NULL),
                (SELECT COUNT(*) FROM operations WHERE run_id=?1),
                (SELECT COUNT(*) FROM resource_leases WHERE run_id=?1)",
            [RUN],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .unwrap();
    assert_eq!(facts, (4, 0, 0));
    stop(&mut child).await;
    upstream.abort();
}

#[tokio::test]
async fn candidate_rejects_entire_batch_including_search_when_a_tool_is_not_loaded() {
    let root = Fixture::new();
    let provider = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let fixture = seed_catalog(&root, &provider, discovery_snapshot());
    let db = Connection::open(fixture.database()).unwrap();
    db.busy_timeout(Duration::from_secs(5)).unwrap();
    let router = Router::new().fallback(|| async {
        Json(proposals(vec![
            proposal("find", "tool_search", r#"{"query":"platform_sample"}"#),
            proposal("sample", "platform_sample", r#"{"scope":"host"}"#),
        ]))
    });
    let upstream = tokio::spawn(async move { axum::serve(provider, router).await.unwrap() });
    let (mut child, _) = start(&root).await;
    let failed = state(&db, "failed").await;
    assert_eq!(failed["endReason"], "model-tool-not-loaded");
    stop(&mut child).await;
    upstream.abort();
    let facts: (i64, i64) = db
        .query_row(
            "SELECT (SELECT COUNT(*) FROM calls WHERE run_id=?1),
                (SELECT COUNT(*) FROM operations WHERE run_id=?1)",
            [RUN],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!(facts, (0, 0));
}

fn seed_auth(root: &Fixture) {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64;
    write_fixture(
        &root.0,
        "config/panel-credentials.json",
        json!({
            "version":1,"username":"operator","passwordChangedAt":AT,
            "passwordHash":"scrypt:1024:8:1:ZWx5c2lhbi1maXh0dXJlIQ==:7Aujjq8h6CQZ7wz+xrPvwCdcK0HpU3QRH7zvb3en3cQ="
        }),
    );
    write_fixture(
        &root.0,
        "state/panel-sessions.json",
        json!({"version":1,"sessions":[
            {"id":"worker-test","username":"operator","createdAt":now,"lastUsedAt":now,"pwdEpoch":AT}
        ]}),
    );
}

#[tokio::test]
async fn candidate_cancels_active_model_through_the_public_route() {
    let root = Fixture::new();
    let provider = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let fixture = seed(&root, &provider);
    let db = Connection::open(fixture.database()).unwrap();
    db.busy_timeout(Duration::from_secs(5)).unwrap();
    let started = Arc::new(Notify::new());
    let router = Router::new().fallback({
        let started = started.clone();
        move || {
            let started = started.clone();
            async move {
                started.notify_one();
                std::future::pending::<StatusCode>().await
            }
        }
    });
    let upstream = tokio::spawn(async move { axum::serve(provider, router).await.unwrap() });
    seed_auth(&root);
    let (mut child, address) = start(&root).await;
    tokio::time::timeout(WAIT, started.notified())
        .await
        .unwrap();
    let response = reqwest::Client::new()
        .post(format!("{address}/api/agent/runs/{RUN}/cancel"))
        .header(header::ORIGIN, &address)
        .header(header::COOKIE, "elysian_session=worker-test")
        .header(header::CONTENT_TYPE, "application/json")
        .body("{}")
        .send()
        .await
        .unwrap();
    let status = response.status();
    let body = response.text().await.unwrap();
    assert!(status.is_success(), "{status}: {body}");
    let done = state(&db, "cancelled").await;
    assert_eq!(done["endReason"], "cancelled");
    assert!(done["cancelRequestedAt"].is_string());
    let model_state: String = db
        .query_row(
            "SELECT state FROM model_requests WHERE run_id=?",
            [RUN],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(model_state, "cancelled");
    let active: String = db
        .query_row(
            "SELECT active_run_id FROM sessions WHERE id=?",
            [SESSION],
            |row| row.get(0),
        )
        .unwrap();
    assert!(active.is_empty());
    stop(&mut child).await;
    upstream.abort();
}

#[tokio::test]
async fn production_chat_discovers_website_alias_and_replays_shared_task_ledger() {
    const TOOL: &str = "website_deployment_get";
    const TASK: &str = "be77ab76-1d95-4d82-aaee-8fa45dd72d16";
    const SECRET: &str = "fixture-private-deployment-diagnostic";
    let root = Fixture::new();
    let provider = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let socket = root.0.join("web.sock");
    let listener = tokio::net::UnixListener::bind(&socket).unwrap();
    let engine = tokio::spawn(async move {
        let router = Router::new().fallback(|request: HttpRequest| async move {
            assert_eq!(request.method(), "GET");
            Json(match request.uri().path() {
                "/v1.41/version" => json!({"ApiVersion":"1.44"}),
                "/v1.41/containers/json" => json!([]),
                _ => panic!("unexpected Docker request {}", request.uri()),
            })
        });
        axum::serve(listener, router).await.unwrap();
    });
    let config = root.0.join("config/agent");
    fs::create_dir_all(&config).unwrap();
    fs::create_dir(root.0.join("data")).unwrap();
    let database = root.0.join("data/harness.sqlite");
    let profiles = Store::open(&config.join("models.json")).unwrap();
    let mut profile = profile_input(
        &format!("http://{}", provider.local_addr().unwrap()),
        "fixture-key",
        true,
    );
    profile.context_tokens = 32768;
    let profile = profiles.create_profile(profile).unwrap();
    let store = SqliteStore::open(&database).unwrap();
    store
        .update(&CancellationToken::new(), &mut |tx| {
            tx.save_session(&Session {
                id: SESSION.into(),
                title: "网站部署账本夹具".into(),
                model_profile_id: profile.id.clone(),
                model_revision: profile.revision,
                created_at: AT.into(),
                last_activity_at: AT.into(),
                last_seq: "0".into(),
                ..Default::default()
            })
        })
        .unwrap();
    drop(store);
    drop(profiles);
    seed_auth(&root);
    write_fixture(
        &root.0,
        &format!("state/website-deployments/{TASK}.json"),
        json!({
            "id":TASK, "projectId":"site-one", "name":"Name",
            "input":{"projectId":"site-one","requestId":"old-deployment"},
            "sourceId":"source-fixture", "state":"failed", "stage":"部署失败",
            "testResult":"failed", "createdAt":AT, "updatedAt":AT, "error":SECRET
        }),
    );
    let seen = Arc::new(AtomicUsize::new(0));
    let upstream = tokio::spawn({
        let seen = seen.clone();
        async move {
            let router = Router::new().fallback(move |request: HttpRequest| {
                let seen = seen.clone();
                async move {
                    let payload = axum::body::to_bytes(request.into_body(), 65536)
                        .await
                        .unwrap();
                    let body: Value = serde_json::from_slice(&payload).unwrap();
                    match seen.fetch_add(1, Ordering::SeqCst) {
                        0 => Json(proposals(vec![proposal(
                            "search",
                            "tool_search",
                            r#"{"query":"部署阶段","limit":1}"#,
                        )])),
                        1 => {
                            assert!(
                                body["tools"]
                                    .as_array()
                                    .unwrap()
                                    .iter()
                                    .any(|definition| definition["function"]["name"] == TOOL)
                            );
                            let args = json!({"id":"site-one","taskId":TASK}).to_string();
                            Json(proposals(vec![proposal("get-task", TOOL, &args)]))
                        }
                        2 => {
                            let receipts: Vec<_> = body["messages"]
                                .as_array()
                                .unwrap()
                                .iter()
                                .filter(|item| item["role"] == "tool")
                                .collect();
                            assert_eq!(receipts.len(), 2);
                            let content = receipts[1]["content"].as_str().unwrap();
                            assert!(!content.contains(SECRET));
                            let receipt: Value = serde_json::from_str(content).unwrap();
                            assert_eq!(receipt["result"]["state"], "failed");
                            assert_eq!(receipt["result"]["requestId"], "old-deployment");
                            assert_eq!(receipt["result"]["testResult"], "failed");
                            Json(response(false))
                        }
                        _ => panic!("unexpected model turn"),
                    }
                }
            });
            axum::serve(provider, router).await.unwrap();
        }
    });
    let (mut child, address) = start_with_engine(&root, &socket).await;
    let run = reqwest::Client::new()
        .post(format!("{address}/api/agent/sessions/{SESSION}/tasks"))
        .header(header::ORIGIN, &address)
        .header(header::COOKIE, "elysian_session=worker-test")
        .header(header::CONTENT_TYPE, "application/json")
        .body(
            json!({"requestId":"website-worker-fixture","content":"核对网站部署阶段"}).to_string(),
        )
        .send()
        .await
        .unwrap();
    let status = run.status();
    let raw = run.text().await.unwrap();
    assert_eq!(status, StatusCode::ACCEPTED, "{raw}");
    let accepted: Value = serde_json::from_str(&raw).unwrap();
    let db = Connection::open(database).unwrap();
    let done = wait_for_run(&db, accepted["id"].as_str().unwrap(), "succeeded").await;
    assert_eq!(done["usage"]["calls"], 2);
    assert_eq!(seen.load(Ordering::SeqCst), 3);
    stop(&mut child).await;
    upstream.abort();
    engine.abort();
}

#[tokio::test]
async fn production_chat_checks_website_approval_and_settles_owned_tasks() {
    const PROJECT: &str = "site-one";
    const CANCEL: &str = "website_deployment_cancel";
    const ROLLBACK: &str = "website_rollback";
    const CANCELLABLE: &str = "b70d8fef-4a68-4e58-a7e8-a9bb68c2bc32";
    const ROLLED_BACK: &str = "96a4d367-0eea-4741-9846-5085db18b922";
    const REQUEST: &str = "e91fa419-f5a8-48ed-8a29-da7eb0fb2b59";
    const RELEASE: &str = "fd469f31-ab92-49dc-81ba-579379b7cb42";
    let root = Fixture::new();
    let socket = root.0.join("site.sock");
    let engine = tokio::net::UnixListener::bind(&socket).unwrap();
    let engine = tokio::spawn(async move {
        let router = Router::new().fallback(|request: HttpRequest| async move {
            assert_eq!(request.method(), "GET");
            match request.uri().path() {
                "/v1.41/version" => Json(json!({"ApiVersion":"1.52"})),
                "/v1.41/containers/json" => Json(json!([])),
                path => panic!("unexpected engine request {path}"),
            }
        });
        axum::serve(engine, router).await.unwrap();
    });
    let provider = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let database = root.0.join("data/harness.sqlite");
    let config = root.0.join("config/agent");
    fs::create_dir_all(&config).unwrap();
    fs::create_dir_all(database.parent().unwrap()).unwrap();
    let profiles = Store::open(&config.join("models.json")).unwrap();
    let mut profile = profile_input(
        &format!("http://{}", provider.local_addr().unwrap()),
        "fixture-key",
        true,
    );
    profile.context_tokens = 32768;
    let profile = profiles.create_profile(profile).unwrap();
    let storage = SqliteStore::open(&database).unwrap();
    storage
        .update(&CancellationToken::new(), &mut |tx| {
            tx.save_session(&Session {
                id: SESSION.into(),
                title: "网站写入审批".into(),
                model_profile_id: profile.id.clone(),
                model_revision: profile.revision,
                created_at: AT.into(),
                last_activity_at: AT.into(),
                last_seq: "0".into(),
                ..Default::default()
            })
        })
        .unwrap();
    drop(storage);
    drop(profiles);
    seed_auth(&root);
    let digest = elysian_panel::tools::digest(
        &serde_json::to_vec(&["rollback", PROJECT, REQUEST, RELEASE]).unwrap(),
    );
    let now = time::OffsetDateTime::now_utc()
        .format(&time::format_description::well_known::Rfc3339)
        .unwrap();
    for (id, request, state, digest) in [
        (CANCELLABLE, "", "awaiting-config", ""),
        (ROLLED_BACK, REQUEST, "succeeded", digest.as_str()),
    ] {
        write_fixture(
            &root.0,
            &format!("state/website-deployments/{id}.json"),
            json!({
                "id":id, "name":"Site", "projectId":PROJECT, "state":state, "stage":"fixture",
                "input":{"projectId":PROJECT,"requestId":request}, "requestDigest":digest,
                "createdAt":now, "updatedAt":now, "testResult":"skipped",
            }),
        );
    }
    let cancellable = root
        .0
        .join(format!("state/website-deployments/{CANCELLABLE}.json"));
    let read_state = || {
        serde_json::from_slice::<Value>(&fs::read(&cancellable).unwrap()).unwrap()["state"]
            .as_str()
            .unwrap()
            .to_owned()
    };
    let scenario = Arc::new(AtomicUsize::new(0));
    let turn = Arc::new(AtomicUsize::new(0));
    let router = Router::new().fallback({
        let (scenario, turn) = (scenario.clone(), turn.clone());
        move |request: HttpRequest| {
            let which = scenario.load(Ordering::SeqCst);
            let step = turn.fetch_add(1, Ordering::SeqCst);
            async move {
                let raw = axum::body::to_bytes(request.into_body(), 65536)
                    .await
                    .unwrap();
                let body: Value = serde_json::from_slice(&raw).unwrap();
                let tool = if which < 3 { CANCEL } else { ROLLBACK };
                match step {
                    0 => Json(proposals(vec![proposal(
                        "search",
                        "tool_search",
                        &json!({"query":tool,"limit":1}).to_string(),
                    )])),
                    1 => {
                        assert!(
                            body["tools"]
                                .as_array()
                                .unwrap()
                                .iter()
                                .any(|entry| entry["function"]["name"] == tool)
                        );
                        let args = if tool == CANCEL {
                            json!({"id": if which == 0 { "different-site" } else { PROJECT },
                                "taskId": CANCELLABLE})
                        } else {
                            json!({"id":PROJECT, "requestId":REQUEST, "releaseId":RELEASE})
                        };
                        Json(proposals(vec![proposal("mutate", tool, &args.to_string())]))
                    }
                    2 => {
                        let call = body["messages"]
                            .as_array()
                            .unwrap()
                            .iter()
                            .rfind(|message| message["role"] == "tool")
                            .unwrap();
                        let receipt: Value =
                            serde_json::from_str(call["content"].as_str().unwrap()).unwrap();
                        if which == 3 {
                            assert_eq!(receipt["result"]["id"], ROLLED_BACK, "{receipt}");
                            assert_eq!(receipt["result"]["state"], "succeeded");
                        }
                        Json(response(false))
                    }
                    _ => panic!("unexpected model turn {which}/{step}"),
                }
            }
        }
    });
    let upstream = tokio::spawn(async move { axum::serve(provider, router).await.unwrap() });
    let (mut child, address) = start_with_engine(&root, &socket).await;
    let client = reqwest::Client::new();
    let db = Connection::open(&database).unwrap();
    for (index, mode, decision, events, accepted) in [
        (0, "full", None, 0, false),
        (1, "ask", Some("denied"), 0, false),
        (2, "ask", Some("approved"), 1, true),
        (3, "full", None, 1, true),
        (4, "full", None, 0, true),
    ] {
        turn.store(0, Ordering::SeqCst);
        scenario.store(index, Ordering::SeqCst);
        let reply = client
            .post(format!("{address}/api/agent/sessions/{SESSION}/tasks"))
            .header(header::ORIGIN, &address)
            .header(header::COOKIE, "elysian_session=worker-test")
            .header(header::CONTENT_TYPE, "application/json")
            .body(
                json!({"requestId":format!("website-write-{index}"),"content":"核对网站",
                "permissionMode":mode,"authorizationMode":"on-demand"})
                .to_string(),
            )
            .send()
            .await
            .unwrap();
        let status = reply.status();
        let raw = reply.text().await.unwrap();
        assert_eq!(status, StatusCode::ACCEPTED, "{raw}");
        let run: Value = serde_json::from_str(&raw).unwrap();
        let id = run["id"].as_str().unwrap();
        if let Some(decision) = decision {
            wait_for_run(&db, id, "waiting-approval").await;
            assert_eq!(read_state(), "awaiting-config");
            let response = client
                .get(format!("{address}/api/agent/approvals?runId={id}"))
                .header(header::COOKIE, "elysian_session=worker-test")
                .send()
                .await
                .unwrap()
                .error_for_status()
                .unwrap()
                .text()
                .await
                .unwrap();
            let approvals: Value = serde_json::from_str(&response).unwrap();
            let approval = &approvals[0];
            assert_eq!(approval["operation"]["capability"]["name"], CANCEL);
            assert_eq!(
                approval["operation"]["resourceClaims"],
                json!([{
                    "kind":"task-control","authority":"website","key":CANCELLABLE,"access":"write"
                }])
            );
            let approval_id = approval["id"].as_str().unwrap();
            client
                .post(format!(
                    "{address}/api/agent/approvals/{approval_id}/decision"
                ))
                .header(header::ORIGIN, &address)
                .header(header::COOKIE, "elysian_session=worker-test")
                .header(header::CONTENT_TYPE, "application/json")
                .body(json!({"decision":decision}).to_string())
                .send()
                .await
                .unwrap()
                .error_for_status()
                .unwrap();
        }
        let finished = wait_for_run(
            &db,
            id,
            if decision == Some("denied") || index == 4 {
                "failed"
            } else {
                "succeeded"
            },
        )
        .await;
        if index == 4 {
            assert_eq!(finished["error"]["code"], "request-id-reused");
        }
        let operation: Option<(String, String)> = db.query_row(
            "SELECT o.state,b.state FROM operations o JOIN execution_barriers b ON b.operation_id=o.id
                WHERE o.run_id=?1 AND o.document->>'$.capability.metadata.domain'='website'",
            [id], |row| Ok((row.get(0)?,row.get(1)?)),
        ).optional().unwrap();
        if decision == Some("denied") || index == 4 {
            assert!(operation.is_none());
        } else {
            assert_eq!(operation.unwrap(), ("completed".into(), "confirmed".into()));
        }
        let task_events: i64 = db.query_row(
            "SELECT count(*) FROM run_events WHERE run_id=?1 AND document->>'$.type'='operation/task-accepted'",
            [id], |row| row.get(0),
        ).unwrap();
        assert_eq!(task_events, events);
        assert_eq!(
            read_state(),
            if accepted {
                "cancelled"
            } else {
                "awaiting-config"
            }
        );
    }
    assert_eq!(
        fs::read_dir(root.0.join("state/website-deployments"))
            .unwrap()
            .count(),
        2
    );
    stop(&mut child).await;
    upstream.abort();
    engine.abort();
}

#[tokio::test]
async fn production_chat_approves_and_settles_database_provision() {
    const TOOL: &str = "database_provision";
    const REQUEST_ID: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
    let root = Fixture::new();
    let provider = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let engine_path = root.0.join("db.sock");
    let engine = tokio::net::UnixListener::bind(&engine_path).unwrap();
    let engine = tokio::spawn(async move {
        let router = Router::new().fallback(|request: HttpRequest| async move {
            assert_eq!(
                request.method(),
                "GET",
                "the accepted request must not be dispatched again"
            );
            match request.uri().path() {
                "/v1.41/version" => Json(json!({"ApiVersion":"1.52"})),
                "/v1.41/containers/json" => Json(json!([])),
                path => panic!("unexpected Docker request {path}"),
            }
        });
        axum::serve(engine, router).await.unwrap();
    });
    let data = root.0.join("data");
    let config = root.0.join("config/agent");
    fs::create_dir_all(&data).unwrap();
    fs::create_dir_all(&config).unwrap();
    let database = data.join("harness.sqlite");
    let profiles = Store::open(&config.join("models.json")).unwrap();
    let mut profile = profile_input(
        &format!("http://{}", provider.local_addr().unwrap()),
        "fixture-key",
        true,
    );
    profile.context_tokens = 32768;
    let profile = profiles.create_profile(profile).unwrap();
    let store = SqliteStore::open(&database).unwrap();
    store
        .update(&CancellationToken::new(), &mut |tx| {
            tx.save_session(&Session {
                id: SESSION.into(),
                title: "数据库审批夹具".into(),
                model_profile_id: profile.id.clone(),
                model_revision: profile.revision,
                created_at: AT.into(),
                last_activity_at: AT.into(),
                last_seq: "0".into(),
                ..Default::default()
            })
        })
        .unwrap();
    drop(store);
    drop(profiles);
    seed_auth(&root);
    let domain_id =
        elysian_panel::tools::digest(format!("database-provision:{REQUEST_ID}").as_bytes());
    fs::DirBuilder::new()
        .mode(0o700)
        .recursive(true)
        .create(root.0.join("state/agent-database-provisions"))
        .unwrap();
    // This fixture represents a domain task previously accepted under the same normalized request.
    let normalized = format!(
        r#"{{"engine":"Redis","version":"7","database":"tenant","requestId":"{REQUEST_ID}"}}"#
    );
    let domain_digest = elysian_panel::tools::digest(normalized.as_bytes());
    write_fixture(
        &root.0,
        &format!("state/agent-database-provisions/{domain_id}.json"),
        json!({
            "id":domain_id,"requestId":REQUEST_ID,"digest":domain_digest,"target":"Redis/7/tenant",
            "state":"succeeded","stage":"completed","updatedAt": AT,
            "result":{"engine":"Redis","database":"tenant","username":"tenant_user"}
        }),
    );
    let completed = Arc::new(AtomicUsize::new(0));
    let router = Router::new().fallback({
        let completed = completed.clone();
        move |request: HttpRequest| {
            let completed = completed.clone();
            async move {
                let payload = axum::body::to_bytes(request.into_body(), 65536)
                    .await
                    .unwrap();
                let body: Value = serde_json::from_slice(&payload).unwrap();
                let receipts = body["messages"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .filter(|message| message["role"] == "tool")
                    .collect::<Vec<_>>();
                if receipts.len() == 2 {
                    let receipt: Value =
                        serde_json::from_str(receipts[1]["content"].as_str().unwrap()).unwrap();
                    assert_eq!(receipt["result"]["state"], "succeeded", "{receipt}");
                    assert_eq!(receipt["result"]["result"]["database"], "tenant");
                    completed.fetch_add(1, Ordering::SeqCst);
                    return Json(response(false));
                }
                let visible = body["tools"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|definition| definition["function"]["name"] == TOOL);
                if visible {
                    return Json(proposals(vec![proposal("deploy", TOOL, &json!({
                        "engine":"Redis","version":"7","database":"tenant","requestId":REQUEST_ID
                    }).to_string())]));
                }
                assert!(receipts.is_empty());
                Json(proposals(vec![proposal(
                    "search",
                    "tool_search",
                    r#"{"query":"database_provision","limit":1}"#,
                )]))
            }
        }
    });
    let upstream = tokio::spawn(async move { axum::serve(provider, router).await.unwrap() });
    let (mut child, mut address) = start_with_engine(&root, &engine_path).await;
    let db = Connection::open(&database).unwrap();
    let client = reqwest::Client::new();
    for (identity, mode, choice) in [
        ("deny", "assist", Some("denied")),
        ("approve", "ask", Some("approved")),
        ("direct", "full", None),
        ("guard", "full", None),
    ] {
        if identity == "guard" {
            db.execute(
                "INSERT INTO resource_leases(id,state,document) VALUES('old-unknown','unknown',?)",
                [r#"{"claims":[{"kind":"network","authority":"local","key":"/unrelated","access":"write"}]}"#],
            ).unwrap();
        }
        let run = client.post(format!("{address}/api/agent/sessions/{SESSION}/tasks"))
            .header(header::ORIGIN,&address).header(header::COOKIE,"elysian_session=worker-test")
            .header(header::CONTENT_TYPE,"application/json")
            .body(json!({"requestId":format!("production-{identity}"),"content":"部署数据库","permissionMode":mode}).to_string())
            .send().await.unwrap();
        let status = run.status();
        let raw = run.text().await.unwrap();
        assert_eq!(status, StatusCode::ACCEPTED, "{raw}");
        let run: Value = serde_json::from_str(&raw).unwrap();
        let id = run["id"].as_str().unwrap();
        if let Some(choice) = choice {
            wait_for_run(&db, id, "waiting-approval").await;
            if choice == "approved" {
                stop(&mut child).await;
                (child, address) = start_with_engine(&root, &engine_path).await;
            }
            let reply = client
                .get(format!("{address}/api/agent/approvals?runId={id}"))
                .header(header::COOKIE, "elysian_session=worker-test")
                .send()
                .await
                .unwrap()
                .error_for_status()
                .unwrap()
                .text()
                .await
                .unwrap();
            let reply: Value = serde_json::from_str(&reply).unwrap();
            assert_eq!(reply.as_array().unwrap().len(), 1);
            let approval = &reply[0];
            assert_eq!(approval["status"], "pending");
            assert_eq!(approval["operation"]["capability"]["name"], TOOL);
            assert_eq!(approval["operation"]["resourceClaims"][0]["key"], "/tenant");
            let approval_id = approval["id"].as_str().unwrap();
            let decision_url = format!("{address}/api/agent/approvals/{approval_id}/decision");
            if choice == "approved" {
                let maintenance_id = "5".repeat(32);
                let relative = format!("state/panel-maintenance/{maintenance_id}.json");
                write_fixture(
                    &root.0,
                    &relative,
                    json!({
                        "id":maintenance_id,"kind":"update","state":"running",
                        "oldPorts":{"frontendPort":48100,"backendPort":48101},
                        "newPorts":{"frontendPort":48100,"backendPort":48101}
                    }),
                );
                let blocked = client
                    .post(&decision_url)
                    .header(header::ORIGIN, &address)
                    .header(header::COOKIE, "elysian_session=worker-test")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(r#"{"decision":"approved"}"#)
                    .send()
                    .await
                    .unwrap();
                assert_eq!(blocked.status(), StatusCode::CONFLICT);
                wait_for_run(&db, id, "waiting-approval").await;
                fs::remove_file(root.0.join(relative)).unwrap();
            }
            for _ in 0..2 {
                let response = client
                    .post(&decision_url)
                    .header(header::ORIGIN, &address)
                    .header(header::COOKIE, "elysian_session=worker-test")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(json!({"decision":choice}).to_string())
                    .send()
                    .await
                    .unwrap();
                let status = response.status();
                let raw = response.text().await.unwrap();
                assert!(status.is_success(), "{status}: {raw}");
                assert_eq!(
                    serde_json::from_str::<Value>(&raw).unwrap()["decision"],
                    choice
                );
            }
        }
        if identity == "guard" {
            let blocked = wait_for_run(&db, id, "interrupted").await;
            assert_eq!(blocked["endReason"], "resource-outcome-unknown");
            assert_eq!(blocked["usage"]["calls"], 1);
            continue;
        }
        let denied = choice == Some("denied");
        let done = wait_for_run(&db, id, if denied { "failed" } else { "succeeded" }).await;
        let facts: (i64, i64, i64) = db.query_row(
            "SELECT (SELECT count(*) FROM run_events WHERE run_id=?1 AND document->>'$.type'='operation/task-accepted'),
                    (SELECT count(*) FROM execution_barriers WHERE run_id=?1 AND state='confirmed'),
                    (SELECT count(*) FROM approvals WHERE run_id=?1 AND state='consumed')",
            [id], |row| Ok((row.get(0)?,row.get(1)?,row.get(2)?))).unwrap();
        if denied {
            assert_eq!(done["endReason"], "approval-denied");
            assert_eq!(facts, (0, 0, 0));
        } else {
            assert_eq!(facts, (1, 1, i64::from(mode == "ask")));
        }
    }
    assert_eq!(completed.load(Ordering::SeqCst), 2);
    stop(&mut child).await;
    upstream.abort();
    engine.abort();
}
