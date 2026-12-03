use super::mcp_chat::read_response;
use super::*;

pub(super) const FIXTURE_IMAGE: &str = "docker.io/library/bash@sha256:1111111111111111111111111111111111111111111111111111111111111111";

#[tokio::test]
async fn discovered_skill_script_binds_runtime_and_workspace_to_approval() {
    exercise_skill_script(None, FIXTURE_IMAGE, false, false).await;
}

#[tokio::test]
async fn discovered_skill_network_requires_approval_in_assist_mode() {
    exercise_skill_script(None, FIXTURE_IMAGE, false, true).await;
}

#[tokio::test]
async fn configured_skill_script_uses_fixed_profile_and_standard_approval() {
    exercise_skill_script(None, FIXTURE_IMAGE, true, false).await;
}

const FIXED_PROFILE: &str = "profile-b9664a5e4cbb4a31b5194cc0061779e5";

fn bash_profile(image: &str) -> Value {
    json!({
        "id":FIXED_PROFILE,"revision":1,"createdAt":AT,"name":"Frozen Bash","enabled":true,
        "image":image,"runtime":"bash","command":["bash"],"timeoutSeconds":90,
        "cpuMillis":310,"memoryBytes":134217728,"pids":30
    })
}

#[tokio::test]
async fn configured_bash_keeps_approval_across_restart_and_rechecks_grant() {
    const NAME: &str = "task_bash_command";
    const PROFILE: &str = FIXED_PROFILE;
    const GRANT: &str = "grant-b9664a5e4cbb4a31b5194cc0061779e5";
    let root = Fixture::new();
    let mount = root.0.canonicalize().unwrap();
    let provider = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let db = Connection::open(mcp_chat::seed_mcp_session(&root, &provider)).unwrap();
    db.busy_timeout(Duration::from_secs(5)).unwrap();
    let profile = bash_profile(FIXTURE_IMAGE);
    let grant = json!({
        "id":GRANT,"revision":1,"createdAt":AT,"name":"Frozen network","enabled":true,
        "directories":null,
        "network":[{"scheme":"https","host":"registry.example.com","port":443}],
        "privateCidrs":["10.1.0.0/16"]
    });
    write_fixture(
        &root.0,
        "config/agent/execution.json",
        json!({"schema":1,"profiles":[profile],"grants":[grant]}),
    );
    let environment = json!({
        "sessionId":SESSION,"revision":1,"tools":[NAME],
        "executionProfiles":[{"id":PROFILE,"revision":1}],"grants":[{"id":GRANT,"revision":1}]
    });
    db.execute(
        "INSERT INTO environments(session_id,revision,document) VALUES(?1,1,?2)",
        params![SESSION, environment.to_string()],
    )
    .unwrap();
    let turns = Arc::new(AtomicUsize::new(0));
    let upstream = tokio::spawn({
        let turns = turns.clone();
        async move {
            let model = Router::new().fallback(move |Json(request): Json<Value>| {
                let turn = turns.fetch_add(1, Ordering::SeqCst);
                async move {
                    match turn {
                        0 => Json(proposals(vec![proposal(
                            "search",
                            "tool_search",
                            r#"{"query":"task_bash_command"}"#,
                        )])),
                        1 | 2 => {
                            let tool = request["tools"]
                                .as_array()
                                .unwrap()
                                .iter()
                                .find(|tool| tool["function"]["name"] == NAME)
                                .expect("configured Bash must appear in the fixed catalog");
                            let schema = &tool["function"]["parameters"];
                            assert_eq!(schema["required"], json!(["profileId", "command"]));
                            assert_eq!(schema["properties"]["profileId"]["enum"], json!([PROFILE]));
                            assert_eq!(schema["properties"]["grantId"]["enum"], json!(["", GRANT]));
                            Json(proposals(vec![proposal(
                                &format!("bash-{turn}"),
                                NAME,
                                &json!({"profileId":PROFILE,"grantId":GRANT,
                                    "command":"printf fixture"})
                                .to_string(),
                            )]))
                        }
                        3 => Json(response(false)),
                        _ => panic!("unexpected request {turn}"),
                    }
                }
            });
            axum::serve(provider, model).await.unwrap();
        }
    });
    let starts = Arc::new(AtomicUsize::new(0));
    let socket = root.0.join("fixed.sock");
    let engine = reject_container_creation(&socket, starts.clone());
    let (mut child, address) =
        start_candidate_with_mount(&root, &socket, false, Some(&mount)).await;
    let client = reqwest::Client::new();
    let request = |address: &str, method, path: &str| {
        client
            .request(method, format!("{address}/api/agent{path}"))
            .header(header::ORIGIN, address)
            .header(header::COOKIE, "elysian_session=worker-test")
    };
    let send = |address: &str, method, path: &str, value: Value| {
        request(address, method, path)
            .header(header::CONTENT_TYPE, "application/json")
            .body(value.to_string())
    };
    let environment_path = format!("/sessions/{SESSION}/environment");
    let old = read_response(request(&address, reqwest::Method::GET, &environment_path)).await;
    assert_eq!(old["executionProfiles"], environment["executionProfiles"]);
    let saved = read_response(send(
        &address,
        reqwest::Method::PUT,
        &environment_path,
        json!({"expectedRevision":1,"environment":environment}),
    ))
    .await;
    assert_eq!(saved["revision"], 2);
    let run = read_response(send(&address, reqwest::Method::POST,
        &format!("/sessions/{SESSION}/tasks"),
        json!({"requestId":"configured-bash","content":"Run a fixture command","permissionMode":"ask"}))).await;
    let id = run["id"].as_str().unwrap();
    let pending = |address: &str| {
        let request = request(
            address,
            reqwest::Method::GET,
            &format!("/approvals?runId={id}"),
        );
        async move {
            tokio::time::timeout(WAIT, async {
                loop {
                    let approvals = read_response(request.try_clone().unwrap()).await;
                    if let Some(approval) = approvals
                        .as_array()
                        .unwrap()
                        .iter()
                        .find(|a| a["status"] == "pending")
                    {
                        break approval.clone();
                    }
                    tokio::time::sleep(Duration::from_millis(30)).await;
                }
            })
            .await
            .unwrap()
        }
    };
    let approve = |address: &str, approval: &Value| {
        send(
            address,
            reqwest::Method::POST,
            &format!("/approvals/{}/decision", approval["id"].as_str().unwrap()),
            json!({"decision":"approved"}),
        )
    };
    let first = pending(&address).await;
    let operation = &first["operation"];
    assert!(first["access"].is_null());
    assert_eq!(operation["execution"]["profile"], profile);
    assert_eq!(operation["execution"]["grant"]["network"], grant["network"]);
    assert_eq!(
        operation["execution"]["grant"]["privateCidrs"],
        grant["privateCidrs"]
    );
    assert_eq!(
        operation["execution"]["grant"]["directories"],
        grant["directories"]
    );
    assert_eq!(operation["resourceClaims"].as_array().unwrap().len(), 1);
    assert_eq!(operation["resourceClaims"][0]["kind"], "global");
    stop(&mut child).await;
    let (mut child, address) =
        start_candidate_with_mount(&root, &socket, false, Some(&mount)).await;
    assert_eq!(pending(&address).await, first);
    read_response(approve(&address, &first)).await;
    let second = pending(&address).await;
    let original_starts = starts.load(Ordering::SeqCst);
    assert_eq!(original_starts, usize::from(cfg!(target_os = "linux")));
    read_response(send(
        &address,
        reqwest::Method::PUT,
        &format!("/grants/{GRANT}/enabled"),
        json!({"expectedRevision":1,"enabled":false}),
    ))
    .await;
    read_response(approve(&address, &second)).await;
    wait_for_run(&db, id, "succeeded").await;
    for (call, expected) in [
        ("bash-1", "execution-not-started"),
        ("bash-2", "tool-not-dispatched"),
    ] {
        let error: String = db.query_row(
            "SELECT document->>'$.error.code' FROM calls WHERE run_id=?1 AND document->>'$.modelCallId'=?2",
            params![id, call], |row| row.get(0)).unwrap();
        assert_eq!(error, expected);
    }
    assert_eq!(starts.load(Ordering::SeqCst), original_starts);
    assert_eq!(turns.load(Ordering::SeqCst), 4);
    stop(&mut child).await;
    engine.abort();
    upstream.abort();
}

#[tokio::test]
async fn bash_command_and_workspace_script_use_persistent_approval() {
    const NAME: &str = "task_bash_command";
    const WORKSPACE_WRITE: &str = "task_workspace_write";
    const WORKSPACE_SCRIPT: &str = "task_bash_script";
    const SCRIPT_BODY: &str = "printf 'workspace script fixture'\n";
    let root = Fixture::new();
    let provider = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let db = Connection::open(mcp_chat::seed_mcp_session(&root, &provider)).unwrap();
    let turns = Arc::new(AtomicUsize::new(0));
    let model = Router::new().fallback({
        let turns = turns.clone();
        move |request: HttpRequest| {
            let turn = turns.fetch_add(1, Ordering::SeqCst);
            async move {
                let raw = axum::body::to_bytes(request.into_body(), 65536)
                    .await
                    .unwrap();
                let request: Value = serde_json::from_slice(&raw).unwrap();
                match turn {
                    0 => Json(proposals(vec![proposal(
                        "search",
                        "tool_search",
                        r#"{"query":"task_bash_command"}"#,
                    )])),
                    1 => {
                        assert!(request["tools"].as_array().unwrap().iter().any(|tool| {
                            tool["function"]["name"] == NAME
                                && tool["function"]["parameters"]["required"] == json!(["command"])
                        }));
                        Json(proposals(vec![proposal(
                            "bash",
                            NAME,
                            r#"{"command":"printf fixture"}"#,
                        )]))
                    }
                    2 => Json(proposals(vec![proposal(
                        "search-write",
                        "tool_search",
                        r#"{"query":"task_workspace_write"}"#,
                    )])),
                    3 => Json(proposals(vec![proposal(
                        "write",
                        WORKSPACE_WRITE,
                        &json!({"path":"run.sh","content":SCRIPT_BODY}).to_string(),
                    )])),
                    4 => Json(proposals(vec![proposal(
                        "search-script",
                        "tool_search",
                        r#"{"query":"task_bash_script"}"#,
                    )])),
                    5 => Json(proposals(vec![proposal(
                        "run-script",
                        WORKSPACE_SCRIPT,
                        r#"{"path":"run.sh","argv":["fixture argument"]}"#,
                    )])),
                    6 => Json(response(false)),
                    _ => panic!("unexpected request {turn}"),
                }
            }
        }
    });
    let upstream = tokio::spawn(async move { axum::serve(provider, model).await.unwrap() });
    let starts = Arc::new(AtomicUsize::new(0));
    let socket = root.0.join("bash-engine.sock");
    let engine = reject_container_creation(&socket, starts.clone());
    let (mut child, address) = start_with_engine(&root, &socket).await;
    let client = reqwest::Client::new();
    let request = |method, path: &str| {
        client
            .request(method, format!("{address}{path}"))
            .header(header::ORIGIN, &address)
            .header(header::COOKIE, "elysian_session=worker-test")
    };
    let post = |path: &str, body: Value| {
        request(reqwest::Method::POST, path)
            .header(header::CONTENT_TYPE, "application/json")
            .body(body.to_string())
    };
    let run = read_response(post(
        &format!("/api/agent/sessions/{SESSION}/tasks"),
        json!({
            "requestId":"bash-chat","content":"Run a fixture command","extensionMode":"enabled",
            "permissionMode":"ask","authorizationMode":"on-demand"
        }),
    ))
    .await;
    let id = run["id"].as_str().unwrap();
    let pending = |tool: &'static str| {
        let request = request(
            reqwest::Method::GET,
            &format!("/api/agent/approvals?runId={id}"),
        );
        async move {
            tokio::time::timeout(WAIT, async {
                loop {
                    let approvals = read_response(request.try_clone().unwrap()).await;
                    if let Some(approval) = approvals.as_array().unwrap().iter().find(|approval| {
                        approval["status"] == "pending"
                            && approval["operation"]["capability"]["name"] == tool
                    }) {
                        break approval.clone();
                    }
                    tokio::time::sleep(Duration::from_millis(30)).await;
                }
            })
            .await
            .unwrap()
        }
    };
    let approval = pending(NAME).await;
    assert_eq!(starts.load(Ordering::SeqCst), 0);
    assert_eq!(approval["operation"]["capability"]["name"], NAME);
    assert_eq!(approval["operation"]["capability"]["source"], "bash");
    assert_eq!(approval["operation"]["workspaceRevision"], 0);
    assert_eq!(approval["operation"]["execution"]["scriptDigest"], "");
    assert_eq!(
        approval["operation"]["resourceClaims"],
        json!([{
            "kind":"workspace","authority":"local","key":format!("/{}", run["taskId"].as_str().unwrap()),
            "access":"write","subtree":true
        }])
    );
    let access = &approval["access"];
    assert_eq!(access["kind"], "script");
    assert_eq!(access["runtime"]["image"], FIXTURE_IMAGE);
    let decision = format!(
        "/api/agent/approvals/{}/access-decision",
        approval["id"].as_str().unwrap()
    );
    assert_eq!(
        post(
            &decision,
            json!({"requestId":"stale","expectedRevision":1,
        "expectedDigest":"stale","decision":"once"})
        )
        .send()
        .await
        .unwrap()
        .status(),
        StatusCode::CONFLICT
    );
    read_response(post(
        &decision,
        json!({"requestId":"approve","expectedRevision":access["revision"],
        "expectedDigest":access["digest"],"decision":"once"}),
    ))
    .await;
    let write = pending(WORKSPACE_WRITE).await;
    let path = format!(
        "/api/agent/approvals/{}/decision",
        write["id"].as_str().unwrap()
    );
    read_response(post(&path, json!({"decision":"approved"}))).await;
    let script = pending(WORKSPACE_SCRIPT).await;
    assert_eq!(script["operation"]["workspaceRevision"], 1);
    assert_eq!(
        script["operation"]["execution"]["scriptDigest"],
        elysian_panel::tools::digest(SCRIPT_BODY.as_bytes())
    );
    assert_eq!(script["access"]["runtime"]["image"], FIXTURE_IMAGE);
    assert_eq!(
        starts.load(Ordering::SeqCst),
        usize::from(cfg!(target_os = "linux"))
    );
    let path = format!(
        "/api/agent/approvals/{}/access-decision",
        script["id"].as_str().unwrap()
    );
    read_response(post(
        &path,
        json!({"requestId":"approve-script","expectedRevision":script["access"]["revision"],
        "expectedDigest":script["access"]["digest"],"decision":"once"}),
    ))
    .await;
    wait_for_run(&db, id, "succeeded").await;
    for name in [NAME, WORKSPACE_SCRIPT] {
        let facts: (String, String, String) = db.query_row(
            "SELECT l.state,b.state,c.document->>'$.error.code' FROM operations o
             JOIN resource_leases l ON l.operation_id=o.id JOIN execution_barriers b ON b.operation_id=o.id
             JOIN calls c ON c.id=o.document->>'$.callId' WHERE o.run_id=?1 AND o.document->>'$.capability.name'=?2",
            params![id, name], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        ).unwrap();
        assert_eq!(
            facts,
            (
                "released".into(),
                "confirmed".into(),
                "execution-not-started".into()
            )
        );
    }
    assert_eq!(
        starts.load(Ordering::SeqCst),
        2 * usize::from(cfg!(target_os = "linux"))
    );
    assert_eq!(turns.load(Ordering::SeqCst), 7);
    stop(&mut child).await;
    engine.abort();
    upstream.abort();
}

#[cfg(target_os = "linux")]
#[tokio::test]
#[ignore = "requires isolated Docker and the pinned Bash runtime"]
async fn live_approved_skill_script_publishes_receipt_and_workspace() {
    let socket = std::env::var_os("ELYSIAN_TEST_EXECUTION_SOCKET")
        .expect("需要独立测试 Docker Engine 的 Unix socket");
    let image = std::env::var("ELYSIAN_TEST_EXECUTION_IMAGE").unwrap();
    exercise_skill_script(Some(Path::new(&socket)), &image, false, false).await;
}

async fn exercise_skill_script(
    live_socket: Option<&Path>,
    image: &str,
    configured: bool,
    network: bool,
) {
    let root = Fixture::new();
    let provider = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let database = mcp_chat::seed_mcp_session(&root, &provider);
    if configured {
        write_fixture(
            &root.0,
            "config/agent/execution.json",
            json!({"schema":1,"profiles":[bash_profile(image)],"grants":[]}),
        );
        let db = Connection::open(&database).unwrap();
        db.execute(
            "INSERT INTO environments(session_id,revision,document) VALUES(?1,1,?2)",
            params![
                SESSION,
                json!({"sessionId":SESSION,"revision":1,
                "executionProfiles":[{"id":FIXED_PROFILE,"revision":1}]})
                .to_string()
            ],
        )
        .unwrap();
    }
    let source = root.0.join("skill");
    fs::create_dir_all(source.join("scripts")).unwrap();
    let body = "---\nname: fixture-script\ndescription: Skill execution fixture\n---\n\nSkill script fixture body.\n";
    let script = "printf 'workspace result' > result.txt\nprintf 'script output'\nprintf 'script diagnostic' >&2\nexit 7\n";
    fs::write(source.join("SKILL.md"), body).unwrap();
    fs::write(source.join("scripts/run.sh"), script).unwrap();

    let access_request = network.then(|| {
        json!({
            "network":[{"scheme":"https","host":"registry.example.com","port":443}],
            "privateCidrs":["10.1.0.0/16"]
        })
    });
    let turns = Arc::new(AtomicUsize::new(0));
    let model = Router::new().fallback({
        let turns = turns.clone();
        let access_request = access_request.clone();
        move |request: HttpRequest| {
            let turns = turns.clone();
            let access_request = access_request.clone();
            async move {
                let raw = axum::body::to_bytes(request.into_body(), 65536)
                    .await
                    .unwrap();
                let request: Value = serde_json::from_slice(&raw).unwrap();
                let turns = turns.fetch_add(1, Ordering::SeqCst);
                let tools = request["tools"].as_array().unwrap();
                let alias = |prefix: &str| {
                    tools
                        .iter()
                        .find_map(|tool| {
                            let name = tool["function"]["name"].as_str()?;
                            name.starts_with(prefix).then_some(name)
                        })
                        .unwrap()
                };
                match turns {
                    0 => Json(proposals(vec![proposal(
                        "search",
                        "tool_search",
                        r#"{"query":"fixture-script","limit":5}"#,
                    )])),
                    1 => Json(proposals(vec![proposal(
                        "read",
                        alias("skill_"),
                        r#"{"action":"read","path":"SKILL.md"}"#,
                    )])),
                    2 => Json(proposals(vec![proposal(
                        "script",
                        alias("script_"),
                        &if configured {
                            json!({"path":"scripts/run.sh","argv":[],"profileId":FIXED_PROFILE,"grantId":""})
                        } else {
                            let mut args = json!({"path":"scripts/run.sh","argv":[],"runtime":"bash"});
                            if let Some(access) = access_request {
                                args["access"] = access;
                            }
                            args
                        }.to_string(),
                    )])),
                    3 => Json(response(false)),
                    _ => panic!("unexpected request {turns}"),
                }
            }
        }
    });
    let upstream = tokio::spawn(async move { axum::serve(provider, model).await.unwrap() });

    let starts = Arc::new(AtomicUsize::new(0));
    let fixture_socket = root.0.join("script-engine.sock");
    let socket = live_socket.unwrap_or(&fixture_socket);
    let engine = live_socket
        .is_none()
        .then(|| reject_container_creation(socket, starts.clone()));
    let mount = configured.then(|| root.0.canonicalize().unwrap());
    let (mut child, address) =
        start_candidate_with_mount(&root, socket, false, mount.as_deref()).await;
    let db = Connection::open(database).unwrap();
    let client = reqwest::Client::new();
    let auth = |method, path: &str| {
        client
            .request(method, format!("{address}{path}"))
            .header(header::ORIGIN, &address)
            .header(header::COOKIE, "elysian_session=worker-test")
    };
    let post = |path: &str, body: Value| {
        auth(reqwest::Method::POST, path)
            .header(header::CONTENT_TYPE, "application/json")
            .body(body.to_string())
    };
    let import = post("/api/agent/skills/imports", json!({
        "requestId":"script-import", "source":{"kind":"directory","path":source.canonicalize().unwrap()}, "enabled":true
    })).send().await.unwrap().error_for_status().unwrap();
    let import_path = import.headers()[header::LOCATION]
        .to_str()
        .unwrap()
        .to_owned();
    tokio::time::timeout(WAIT, async {
        loop {
            let task = read_response(auth(reqwest::Method::GET, &import_path)).await;
            match task["state"].as_str() {
                Some("succeeded") => break,
                Some("queued" | "running") => tokio::time::sleep(Duration::from_millis(30)).await,
                _ => panic!("{task}"),
            }
        }
    })
    .await
    .unwrap();
    let run = read_response(post(&format!("/api/agent/sessions/{SESSION}/tasks"), json!({
        "requestId":"skill-script-chat","content":"Use fixture-script","extensionMode":"enabled",
        "permissionMode":if network { "assist" } else { "ask" },
        "authorizationMode":if configured { "" } else { "on-demand" }
    }))).await;
    let task = run["taskId"].as_str().unwrap();
    let run = run["id"].as_str().unwrap();
    wait_for_run(&db, run, "waiting-approval").await;
    assert_eq!(starts.load(Ordering::SeqCst), 0);
    let approvals = read_response(auth(
        reqwest::Method::GET,
        &format!("/api/agent/approvals?runId={run}"),
    ))
    .await;
    let approval = &approvals[0];
    let access = &approval["access"];
    if configured {
        assert!(access.is_null());
        assert_eq!(
            approval["operation"]["execution"]["profile"],
            bash_profile(image)
        );
        assert!(approval["operation"]["execution"].get("grant").is_none());
    } else {
        assert_eq!(access["kind"], "script");
        assert_eq!(access["runtime"]["image"], image);
        assert_eq!(access["runtime"]["requiresDownload"], false);
    }
    assert_eq!(approval["operation"]["workspaceRevision"], 0);
    assert_eq!(
        approval["operation"]["execution"]["scriptDigest"],
        elysian_panel::tools::digest(script.as_bytes())
    );
    let claims = &approval["operation"]["resourceClaims"];
    if let Some(requested) = access_request {
        let grant = &approval["operation"]["execution"]["grant"];
        for key in ["network", "privateCidrs"] {
            assert_eq!(access[key], requested[key]);
            assert_eq!(grant[key], requested[key]);
        }
        assert_eq!(claims.as_array().unwrap().len(), 1);
        assert_eq!(claims[0]["kind"], "global");
    } else {
        assert_eq!(claims[0]["subtree"], true);
    }
    let path = format!(
        "/api/agent/approvals/{}/{}",
        approval["id"].as_str().unwrap(),
        if configured {
            "decision"
        } else {
            "access-decision"
        }
    );
    if configured {
        read_response(post(&path, json!({"decision":"approved"}))).await;
    } else {
        let invalid = post(&path, json!({"requestId":"stale","expectedRevision":1,"expectedDigest":"stale","decision":"once"}))
            .send().await.unwrap();
        assert_eq!(invalid.status(), StatusCode::CONFLICT);
        assert_eq!(starts.load(Ordering::SeqCst), 0);
        read_response(post(
            &path,
            json!({"requestId":"approve","expectedRevision":access["revision"],
                "expectedDigest":access["digest"],"decision":"once"}),
        ))
        .await;
    }
    wait_for_run(&db, run, "succeeded").await;
    let (state, lease, barrier, code, receipt, revision): (
        String, String, String, String, Option<String>, Option<i64>
    ) = db.query_row(
        "SELECT o.state,l.state,b.state,c.document->>'$.error.code',
                c.document->'$.result',w.revision
         FROM operations o JOIN resource_leases l ON l.operation_id=o.id
         JOIN execution_barriers b ON b.operation_id=o.id JOIN calls c ON c.id=o.document->>'$.callId'
         LEFT JOIN workspace_versions w ON w.task_id=o.document->>'$.taskId'
         WHERE o.run_id=?1 AND o.document->>'$.capability.source'='script'",
        [run], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?, row.get(4)?, row.get(5)?)),
    ).unwrap();
    assert_eq!(
        (
            state.as_str(),
            lease.as_str(),
            barrier.as_str(),
            code.as_str()
        ),
        (
            "completed",
            "released",
            "confirmed",
            if live_socket.is_some() {
                "script-exit"
            } else {
                "execution-not-started"
            }
        )
    );
    assert_eq!(turns.load(Ordering::SeqCst), 4);
    stop(&mut child).await;
    if let Some(engine) = engine {
        assert!(receipt.is_none_or(|value| value == "null"));
        assert_eq!(revision, None);
        assert_eq!(
            starts.load(Ordering::SeqCst),
            usize::from(cfg!(target_os = "linux"))
        );
        engine.abort();
    } else {
        let receipt: Value = serde_json::from_str(&receipt.unwrap()).unwrap();
        assert_eq!(receipt["exitCode"], 7);
        assert_eq!(receipt["stdout"], "script output");
        assert_eq!(receipt["stderr"], "script diagnostic");
        assert_eq!(revision, Some(1));
        let (mut restarted, address) = start_with_engine(&root, socket).await;
        let file = read_response(
            client
                .get(format!(
                    "{address}/api/agent/tasks/{task}/workspace?path=result.txt"
                ))
                .header(header::COOKIE, "elysian_session=worker-test"),
        )
        .await;
        assert_eq!(file["version"]["revision"], 1);
        use base64::Engine as _;
        let content = base64::engine::general_purpose::STANDARD
            .decode(file["content"].as_str().unwrap())
            .unwrap();
        assert_eq!(content, b"workspace result");
        stop(&mut restarted).await;
        assert_eq!(turns.load(Ordering::SeqCst), 4);
    }
    upstream.abort();
}

pub(super) fn reject_container_creation(
    socket: &Path,
    starts: Arc<AtomicUsize>,
) -> tokio::task::JoinHandle<()> {
    let listener = tokio::net::UnixListener::bind(socket).unwrap();
    let docker = Router::new().fallback(move |request: HttpRequest| {
        let starts = starts.clone();
        async move {
            if let Some(reply) = execution_recovery_reply(&request) {
                return Json(reply).into_response();
            }
            match request.uri().path() {
                "/v1.41/version" => Json(json!({"ApiVersion":"1.52"})).into_response(),
                "/v1.41/containers/json" => Json(json!([])).into_response(),
                "/v1.41/info" => {
                    Json(json!({"OSType":"linux","Architecture":"aarch64"})).into_response()
                }
                path if path.starts_with("/v1.41/images/") && path.ends_with("/json") => {
                    Json(json!({"Os":"linux","Architecture":"arm64","RepoDigests":[FIXTURE_IMAGE]}))
                        .into_response()
                }
                "/v1.41/volumes/create" => {
                    starts.fetch_add(1, Ordering::SeqCst);
                    StatusCode::BAD_REQUEST.into_response()
                }
                path => panic!("unexpected Docker request {path}"),
            }
        }
    });
    tokio::spawn(async move { axum::serve(listener, docker).await.unwrap() })
}
