use super::*;
use base64::{Engine, engine::general_purpose::STANDARD};
use reqwest::Method;

const TASK: &str = "chat-task";
const CONTENT: &[u8] = b"\x00\xff\x80text";
const FIRST_PATH: &str = "dir/<&>\u{2028}.bin";

struct Api {
    client: reqwest::Client,
    address: String,
}

impl Api {
    fn request(&self, method: Method) -> reqwest::RequestBuilder {
        self.client
            .request(
                method,
                format!("{}/api/agent/tasks/{TASK}/workspace", self.address),
            )
            .header(header::ORIGIN, &self.address)
            .header(header::COOKIE, "elysian_session=worker-test")
    }

    fn write(&self, revision: i64, path: &str) -> reqwest::RequestBuilder {
        self.request(Method::PUT)
            .query(&[
                ("expectedRevision", revision.to_string().as_str()),
                ("path", path),
            ])
            .body(CONTENT)
    }

    async fn view(&self, path: Option<&str>) -> Value {
        let mut request = self.request(Method::GET);
        if let Some(path) = path {
            request = request.query(&[("path", path)]);
        }
        ok(request.send().await.unwrap()).await
    }
}

async fn ok(response: reqwest::Response) -> Value {
    reply(response, StatusCode::OK).await
}

async fn reply(response: reqwest::Response, expected: StatusCode) -> Value {
    let status = response.status();
    let body = response.text().await.unwrap();
    assert_eq!(status, expected, "{body}");
    serde_json::from_str(&body).unwrap()
}

async fn seed_workspace(fixture: &Fixture) -> (Fixture, Connection) {
    let provider = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let seeded = seed(fixture, &provider);
    seed_auth(fixture);
    let db = Connection::open(seeded.database()).unwrap();
    db.busy_timeout(Duration::from_secs(5)).unwrap();
    db.execute(
        "UPDATE runs SET state='succeeded',document=json_set(document,'$.status','succeeded') WHERE id=?",
        [RUN],
    ).unwrap();
    db.execute(
        "UPDATE sessions SET active_run_id='',document=json_remove(document,'$.activeRunId') WHERE id=?",
        [SESSION],
    ).unwrap();
    (seeded, db)
}

#[tokio::test]
async fn task_workspace_keeps_current_pointer_quarantine_and_durable_versions() {
    let root = Fixture::new();
    let (seeded, db) = seed_workspace(&root).await;
    let archives = seeded.0.join("agent-workspaces");
    let (mut child, address) = start(&root).await;
    let api = Api {
        address,
        client: reqwest::Client::new(),
    };
    let empty = api.view(None).await;
    assert_eq!(empty["version"]["revision"], 0);
    assert_eq!(
        empty["version"]["digest"],
        elysian_panel::tools::digest(b"")
    );

    let path = format!("{}{}", "long/".repeat(20), FIRST_PATH);
    let first = ok(api.write(0, &path).send().await.unwrap()).await;
    assert_eq!(first["revision"], 1);
    assert_eq!(first["fileCount"], 1);
    assert_eq!(
        api.view(Some(&path)).await["content"],
        STANDARD.encode(CONTENT)
    );
    assert_eq!(api.view(None).await["files"][0]["path"], path);

    db.execute(
        "INSERT INTO context_exclusions(kind,id) VALUES('workspace',?)",
        [format!("{TASK}:1")],
    )
    .unwrap();
    let (a, b) = tokio::join!(
        api.write(1, "left.bin").send(),
        api.write(1, "right.bin").send()
    );
    let (a, b) = (a.unwrap(), b.unwrap());
    let (mutated, conflict) = if a.status().is_success() {
        (a, b)
    } else {
        (b, a)
    };
    let version = ok(mutated).await;
    assert_eq!(version["baseRevision"], 1);
    assert_eq!(
        reply(conflict, StatusCode::CONFLICT).await["code"],
        "workspace-revision-conflict"
    );
    assert_eq!(api.view(None).await["quarantined"], true);

    let current = version["revision"].as_i64().unwrap();
    db.execute(
        "UPDATE sessions SET active_run_id=? WHERE id=?",
        params![RUN, SESSION],
    )
    .unwrap();
    let busy = api.write(current, "busy").send().await.unwrap();
    assert_eq!(
        reply(busy, StatusCode::CONFLICT).await["code"],
        "session-busy"
    );
    db.execute("UPDATE sessions SET active_run_id='' WHERE id=?", [SESSION])
        .unwrap();

    db.execute_batch(
        "CREATE TRIGGER reject_workspace_update BEFORE UPDATE ON workspace_versions
                      BEGIN SELECT RAISE(ABORT,'injected'); END",
    )
    .unwrap();
    let rejected = api.write(current, "rejected").send().await.unwrap();
    assert!(rejected.status().is_server_error());
    assert_eq!(api.view(None).await["version"], version);
    db.execute_batch("DROP TRIGGER reject_workspace_update")
        .unwrap();
    stop(&mut child).await;

    let (mut child, address) = start(&root).await;
    let api = Api {
        address,
        client: api.client,
    };
    assert_eq!(api.view(None).await["version"], version);
    let deleted = ok(api
        .request(Method::DELETE)
        .query(&[
            ("expectedRevision", current.to_string().as_str()),
            ("path", &path),
        ])
        .send()
        .await
        .unwrap())
    .await;
    assert!(deleted["revision"].as_i64().unwrap() > current + 1);
    assert_eq!(deleted["fileCount"], 1);
    assert_eq!(api.view(None).await["quarantined"], true);
    let response = api
        .request(Method::GET)
        .query(&[("path", path)])
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
    assert!(archives.join(format!("{TASK}.1.tar")).is_file());

    let current_archive = archives.join(format!("{TASK}.{}.tar", deleted["revision"]));
    let mut corrupt = fs::OpenOptions::new()
        .append(true)
        .open(current_archive)
        .unwrap();
    corrupt.write_all(&[1; 512]).unwrap();
    let response = api.request(Method::GET).send().await.unwrap();
    assert_eq!(
        reply(response, StatusCode::BAD_REQUEST).await["code"],
        "workspace_invalid_archive"
    );
    stop(&mut child).await;
}

#[tokio::test]
#[ignore = "requires a test binary built from the frozen Go workspace package"]
async fn frozen_go_workspace_interop() {
    let go = std::env::var_os("ELYSIAN_GO_WORKSPACE").expect("frozen Go workspace test binary");
    let root = Fixture::new();
    let (seeded, db) = seed_workspace(&root).await;
    let archives = seeded.0.join("agent-workspaces");
    let call = |step| {
        let result = std::process::Command::new(&go)
            .arg("-test.run=^TestRustWorkspaceInterop$")
            .env(
                "ELYSIAN_WORKSPACE_ROOT",
                archives
                    .parent()
                    .unwrap()
                    .canonicalize()
                    .unwrap()
                    .join("agent-workspaces"),
            )
            .env("ELYSIAN_WORKSPACE_STEP", step)
            .output()
            .unwrap();
        assert!(
            result.status.success(),
            "{}",
            String::from_utf8_lossy(&result.stdout)
        );
    };
    call("seed");
    let version = fs::read_to_string(archives.join("go-version.json")).unwrap();
    fs::remove_file(archives.join("go-version.json")).unwrap();
    db.execute(
        "INSERT INTO workspace_versions(task_id,revision,document) VALUES(?,1,?)",
        params![TASK, version],
    )
    .unwrap();
    let (mut child, address) = start(&root).await;
    let api = Api {
        address,
        client: reqwest::Client::new(),
    };
    assert_eq!(
        api.view(Some(FIRST_PATH)).await["content"],
        STANDARD.encode(CONTENT)
    );
    let long_path = format!("{}write.bin", "dir/".repeat(29));
    let version = ok(api.write(1, &long_path).send().await.unwrap()).await;
    assert_eq!(version["revision"], 2);
    stop(&mut child).await;
    call("verify");
}

#[tokio::test]
async fn agent_workspace_tools_follow_approval_and_publish_successive_revisions() {
    let root = Fixture::new();
    let provider = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let config = root.0.join("config/agent");
    fs::create_dir_all(&config).unwrap();
    let seeded = Fixture(root.0.join("data"));
    let profiles = Store::open(&config.join("models.json")).unwrap();
    let mut profile = profile_input(
        &format!("http://{}", provider.local_addr().unwrap()),
        "workspace-fixture-key",
        true,
    );
    profile.context_tokens = 32768;
    let profile = profiles.create_profile(profile).unwrap();
    let storage = SqliteStore::open(&seeded.database()).unwrap();
    storage
        .update(&CancellationToken::new(), &mut |tx| {
            tx.save_session(&Session {
                id: SESSION.into(),
                title: "任务工作区".into(),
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
    seed_auth(&root);
    let db = Connection::open(seeded.database()).unwrap();
    db.busy_timeout(Duration::from_secs(5)).unwrap();
    let turns = Arc::new(AtomicUsize::new(0));
    let router = Router::new().fallback({
        let turns = turns.clone();
        move |Json(request): Json<Value>| {
            let turns = turns.clone();
            async move {
                let step = turns.fetch_add(1, Ordering::SeqCst);
                let calls = |name: &str, args: Value| {
                    assert!(
                        request["tools"]
                            .as_array()
                            .unwrap()
                            .iter()
                            .any(|tool| tool["function"]["name"] == name),
                        "Missing {name} at step {step}"
                    );
                    proposals(vec![proposal(
                        &format!("call-{step}"),
                        name,
                        &args.to_string(),
                    )])
                };
                Json(match step {
                    0 => calls("tool_search", json!({"query":"workspace","limit":5})),
                    1 => calls(
                        "tool_search",
                        json!({"query":"task_workspace_write","limit":1}),
                    ),
                    2 => calls(
                        "task_workspace_write",
                        json!({"path":"source.txt","content":"兼容"}),
                    ),
                    3 => calls(
                        "task_workspace_copy",
                        json!({"path":"source.txt","target":"copy.txt"}),
                    ),
                    4 => calls(
                        "task_workspace_move",
                        json!({"path":"copy.txt","target":"moved.txt"}),
                    ),
                    5 => calls("task_workspace_delete", json!({"path":"source.txt"})),
                    6 => calls("task_workspace_list", json!({})),
                    7 => calls("task_workspace_read", json!({"path":"moved.txt"})),
                    _ => response(false),
                })
            }
        }
    });
    let upstream = tokio::spawn(async move { axum::serve(provider, router).await.unwrap() });
    let (mut child, address) = start(&root).await;
    let client = reqwest::Client::new();
    let send = |method, suffix: &str| {
        client
            .request(method, format!("{address}/api/agent{suffix}"))
            .header(header::ORIGIN, &address)
            .header(header::COOKIE, "elysian_session=worker-test")
    };
    let accepted = reply(send(Method::POST, &format!("/sessions/{SESSION}/tasks"))
        .header(header::CONTENT_TYPE, "application/json")
        .body(json!({"requestId":"workspace-agent-round","content":"核对任务文件","permissionMode":"ask","authorizationMode":"on-demand"}).to_string())
        .send().await.unwrap(), StatusCode::ACCEPTED).await;
    let run = accepted["id"].as_str().unwrap();
    let task = accepted["taskId"].as_str().unwrap();
    let mut decisions = Vec::new();
    let file =
        json!({"bytes":6,"digest":elysian_panel::tools::digest("兼容".as_bytes()),"text":"兼容"});
    let previews = [
        json!([{"path":"source.txt","after":file}]),
        json!([{"path":"copy.txt","after":file}]),
        json!([{"path":"copy.txt","before":file},{"path":"moved.txt","after":file}]),
        json!([{"path":"source.txt","before":file}]),
    ];
    for (base, tool) in ["write", "copy", "move", "delete"].into_iter().enumerate() {
        let approval = tokio::time::timeout(WAIT, async {
            loop {
                let result = ok(send(Method::GET, &format!("/approvals?runId={run}"))
                    .send()
                    .await
                    .unwrap())
                .await;
                if let Some(approval) = result
                    .as_array()
                    .unwrap()
                    .iter()
                    .find(|v| v["status"] == "pending")
                {
                    break approval.clone();
                }
                tokio::time::sleep(Duration::from_millis(30)).await;
            }
        })
        .await
        .unwrap();
        assert_eq!(
            approval["operation"]["capability"]["name"],
            format!("task_workspace_{tool}")
        );
        assert_eq!(approval["operation"]["workspaceRevision"], base);
        assert_eq!(approval["operation"]["fileChanges"], previews[base]);
        let current = ok(send(Method::GET, &format!("/tasks/{task}/workspace"))
            .send()
            .await
            .unwrap())
        .await;
        assert_eq!(current["version"]["revision"], base);
        let id = approval["id"].as_str().unwrap();
        let approved = ok(send(Method::POST, &format!("/approvals/{id}/decision"))
            .header(header::CONTENT_TYPE, "application/json")
            .body(r#"{"decision":"approved"}"#)
            .send()
            .await
            .unwrap())
        .await;
        decisions.push(approved["id"].clone());
    }
    let _finished = wait_for_run(&db, run, "succeeded").await;
    let list = ok(send(Method::GET, &format!("/tasks/{task}/workspace"))
        .send()
        .await
        .unwrap())
    .await;
    assert_eq!(list["version"]["revision"], 4);
    assert_eq!(list["version"]["baseRevision"], 3);
    assert_eq!(list["files"][0]["path"], "moved.txt");
    assert_eq!(list["files"].as_array().unwrap().len(), 1);
    let (successes, barriers, result): (i64, i64, String) = db.query_row(
        "SELECT (SELECT count(*) FROM calls WHERE run_id=?1 AND state='succeeded' AND document->>'$.tool' LIKE 'task_workspace_%'),
                (SELECT count(*) FROM execution_barriers WHERE run_id=?1 AND state='confirmed'),
                (SELECT document->'$.result' FROM calls WHERE run_id=?1 AND document->>'$.tool'='task_workspace_read')",
        [run], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
    ).unwrap();
    assert_eq!((successes, barriers, decisions.len()), (6, 4, 4));
    let result: Value = serde_json::from_str(&result).unwrap();
    assert_eq!(result["text"], "兼容");
    assert_eq!(result["revision"], 4);
    stop(&mut child).await;
    upstream.abort();
}
