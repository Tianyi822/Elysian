use super::*;
use reqwest::{Method, StatusCode};

#[tokio::test]
async fn configured_file_run_resumes_with_frozen_enum_and_standard_approval() {
    const GRANT: &str = "grant-b9664a5e4cbb4a31b5194cc0061779e5";
    const TEXT: &str = "frozen grant fixture";
    let fixture = Fixture::new();
    let mount = fixture.0.canonicalize().unwrap();
    let business = mount.join("business");
    fs::create_dir(&business).unwrap();
    let grant = json!({"id":GRANT,"revision":1,"createdAt":AT,"enabled":true,
        "name":"Old business directory","directories":[{"path":business,"access":"rw"}],
        "network":[],"privateCidrs":[]});
    let descriptor = elysian_panel::tools::file_descriptors()
        .into_iter()
        .find_map(|raw| {
            let descriptor: Value = serde_json::from_str(raw.get()).unwrap();
            (descriptor["name"] == "file_write").then_some(descriptor)
        })
        .unwrap();
    let mut parameters = descriptor["parameters"].clone();
    parameters["properties"]["root"]["enum"] = json!([business]);
    let legacy_digest = elysian_panel::tools::digest(format!(
        "{{\"name\":{},\"description\":{},\"parameters\":{},\"metadata\":{}}}",
        descriptor["name"], descriptor["description"], parameters,
        r#"{"domain":"files","action":"write","effect":"write","exposure":"agent","resourceType":"filesystem","resourceKeyArgument":"root","backend":"domain","version":"1","readOnly":false}"#,
    ).as_bytes());
    let mut capability = descriptor;
    capability["source"] = "builtin".into();
    capability["ref"] = json!({"id":"","revision":0});
    capability["parameters"] = parameters;
    capability["catalogDigest"] = legacy_digest.into();
    capability["readOnly"] = false.into();
    let mut snapshot = json!({"digest":"","environment":{"sessionId":SESSION,
      "grants":[{"id":GRANT,"revision":1}]},"toolLoading":"on-demand/v2",
      "eagerTools":["file_write"],"permissionMode":"ask","policyVersion":"permission-modes/v2",
      "grants":[grant],"tools":[capability]});
    snapshot["digest"] = elysian_panel::tools::digest(snapshot.to_string().as_bytes()).into();
    let provider = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let data = seed_catalog(&fixture, &provider, snapshot);
    write_fixture(
        &fixture.0,
        "config/agent/execution.json",
        json!({"schema":1,"profiles":[],"grants":[grant]}),
    );
    seed_auth(&fixture);
    let db = Connection::open(data.database()).unwrap();
    db.busy_timeout(Duration::from_secs(5)).unwrap();
    let calls = Arc::new(AtomicUsize::new(0));
    let server = Router::new().fallback({
        let business = business.clone();
        move |Json(input): Json<Value>| {
            let step = calls.fetch_add(1, Ordering::SeqCst);
            let business = business.clone();
            async move {
                if step != 0 {
                    return Json(response(false));
                }
                let tool = input["tools"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .find(|tool| tool["function"]["name"] == "file_write")
                    .unwrap();
                assert_eq!(
                    tool["function"]["parameters"]["properties"]["root"]["enum"],
                    json!([business])
                );
                Json(proposals(vec![proposal(
                    "configured-write",
                    "file_write",
                    &json!({
                        "root":business,"path":"result.txt","expected":"missing","content":TEXT
                    })
                    .to_string(),
                )]))
            }
        }
    });
    let upstream = tokio::spawn(async move { axum::serve(provider, server).await.unwrap() });
    let (mut child, address) = start_candidate_with_mount(
        &fixture,
        &mount.join("missing-docker.sock"),
        false,
        Some(&mount),
    )
    .await;
    let client = reqwest::Client::new();
    let send = |method, path: &str| {
        client
            .request(method, format!("{address}/api/agent{path}"))
            .header(header::ORIGIN, &address)
            .header(header::CONTENT_TYPE, "application/json")
            .header(header::COOKIE, "elysian_session=worker-test")
    };
    wait_for_run(&db, RUN, "waiting-approval").await;
    let approvals: Value = serde_json::from_str(
        &send(Method::GET, &format!("/approvals?runId={RUN}"))
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap()
            .text()
            .await
            .unwrap(),
    )
    .unwrap();
    let approval = &approvals[0];
    assert_eq!(approval["operation"]["policy"], "approval-required");
    assert!(approval["operation"]["access"].is_null());
    assert!(approval["operation"]["fileRoot"].is_null());
    assert_eq!(
        approval["operation"]["fileChanges"],
        json!([{
            "path":business.join("result.txt"),
            "after":{"bytes":TEXT.len(),"digest":elysian_panel::tools::digest(TEXT.as_bytes()),"text":TEXT}
        }])
    );
    assert!(!business.join("result.txt").exists());
    let id = approval["id"].as_str().unwrap();
    let accepted = send(Method::POST, &format!("/approvals/{id}/decision"))
        .body(r#"{"decision":"approved"}"#)
        .send()
        .await
        .unwrap();
    let status = accepted.status();
    let body = accepted.text().await.unwrap();
    assert_eq!(status, StatusCode::OK, "{body}");
    wait_for_run(&db, RUN, "succeeded").await;
    assert_eq!(
        fs::read_to_string(business.join("result.txt")).unwrap(),
        TEXT
    );
    let confirmed: i64 = db
        .query_row(
            "SELECT count(*) FROM execution_barriers WHERE run_id=?1 AND state='confirmed'",
            [RUN],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(confirmed, 1);
    stop(&mut child).await;
    upstream.abort();
}

#[cfg(target_os = "macos")]
#[tokio::test]
async fn host_file_approval_binds_directory_identity_and_verified_read() {
    const GRANTED: &str = "/private/tmp";
    const BODY: &str = "host file fixture";
    let root = Fixture::new();
    let rooted = root.0.canonicalize().unwrap();
    let relative = rooted.strip_prefix(GRANTED).unwrap();
    let source = relative.join("source.txt");
    let target = relative.join("target.txt");
    let version = elysian_panel::tools::digest(BODY.as_bytes());
    fs::write(rooted.join("source.txt"), BODY).unwrap();

    let provider = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let config = root.0.join("config/agent");
    fs::create_dir_all(&config).unwrap();
    let seeded = Fixture(root.0.join("data"));
    let profiles = Store::open(&config.join("models.json")).unwrap();
    let mut profile = profile_input(
        &format!("http://{}", provider.local_addr().unwrap()),
        "host-files-test",
        true,
    );
    profile.context_tokens = 32768;
    let profile = profiles.create_profile(profile).unwrap();
    let storage = SqliteStore::open(&seeded.database()).unwrap();
    storage
        .update(&CancellationToken::new(), &mut |tx| {
            tx.save_session(&Session {
                id: SESSION.into(),
                title: "文件审批".into(),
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
    let old_environment = json!({"sessionId":SESSION,"revision":1,
        "tools":["file_read","file_copy"],"grants":[{"id":"old-grant","revision":1}],
        "executionProfiles":[{"id":"old-profile","revision":2}]});
    db.execute(
        "INSERT INTO environments(session_id,revision,document) VALUES(?1,1,?2)",
        params![SESSION, old_environment.to_string()],
    )
    .unwrap();
    let model_calls = Arc::new(AtomicUsize::new(0));
    let steps = Arc::new([
        ("tool_search", json!({"query":"file_read","limit":1})),
        ("file_read", json!({"root":GRANTED,"path":source})),
        ("tool_search", json!({"query":"file_copy","limit":1})),
        (
            "file_copy",
            json!({"root":GRANTED,"path":source,"target":target,"expected":version}),
        ),
    ]);
    let router = Router::new().fallback({
        let model_calls = model_calls.clone();
        move |Json(input): Json<Value>| {
            let step = model_calls.fetch_add(1, Ordering::SeqCst);
            let steps = steps.clone();
            async move {
                let Some((name, arguments)) = steps.get(step) else {
                    return Json(response(false));
                };
                assert!(
                    input["tools"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .any(|tool| { tool["function"]["name"] == *name }),
                    "{name} is missing at step {step}"
                );
                Json(proposals(vec![proposal(
                    &format!("file-{step}"),
                    name,
                    &arguments.to_string(),
                )]))
            }
        }
    });
    let upstream = tokio::spawn(async move { axum::serve(provider, router).await.unwrap() });
    let (mut child, address) = start_candidate_with_mount(
        &root,
        &root.0.join("missing-docker.sock"),
        false,
        Some(Path::new("/private")),
    )
    .await;
    let client = reqwest::Client::new();
    let send = |method, path: &str| {
        client
            .request(method, format!("{address}/api/agent{path}"))
            .header(header::ORIGIN, &address)
            .header(header::CONTENT_TYPE, "application/json")
            .header(header::COOKIE, "elysian_session=worker-test")
    };
    let start = send(Method::POST, &format!("/sessions/{SESSION}/tasks"))
        .body(
            json!({"requestId":"host-file-approval","content":"读取并复制测试文件",
            "permissionMode":"ask","authorizationMode":"on-demand"})
            .to_string(),
        )
        .send()
        .await
        .unwrap();
    assert_eq!(start.status(), StatusCode::ACCEPTED);
    let admitted: Value = serde_json::from_str(&start.text().await.unwrap()).unwrap();
    let run = admitted["id"].as_str().unwrap().to_owned();
    let environment: String = db
        .query_row(
            "SELECT document->'$.snapshot.environment' FROM runs WHERE id=?1",
            [&run],
            |row| row.get(0),
        )
        .unwrap();
    let environment: Value = serde_json::from_str(&environment).unwrap();
    assert_eq!(environment["revision"], 1);
    assert!(environment["grants"].is_null());
    assert!(environment["executionProfiles"].is_null());
    let retained: String = db
        .query_row(
            "SELECT document FROM environments WHERE session_id=?1 AND revision=1",
            [SESSION],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(
        serde_json::from_str::<Value>(&retained).unwrap(),
        old_environment
    );
    wait_for_run(&db, &run, "waiting-approval").await;
    let body = send(Method::GET, &format!("/approvals?runId={run}"))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .text()
        .await
        .unwrap();
    let approvals: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(approvals.as_array().unwrap().len(), 1);
    let pending = &approvals[0];
    assert_eq!(pending["status"], "pending");
    assert_eq!(pending["operation"]["capability"]["name"], "file_copy");
    assert_eq!(
        pending["access"]["directories"],
        json!([{"path":GRANTED,"access":"rw"}])
    );
    assert_eq!(pending["operation"]["resourceClaims"][0]["key"], GRANTED);
    assert_eq!(pending["operation"]["fileRoot"]["path"], GRANTED);
    assert_eq!(pending["operation"]["fileRoot"]["writable"], true);
    assert!(pending["operation"]["fileRoot"]["inode"].as_u64().unwrap() > 0);
    assert!(!rooted.join("target.txt").exists());
    assert_eq!(
        pending["operation"]["fileChanges"],
        json!([{
            "path":rooted.join("target.txt"),
            "after":{"bytes":BODY.len(),"digest":version,"text":BODY}
        }])
    );
    let read: String = db.query_row(
        "SELECT document FROM operations WHERE run_id=?1 AND document->>'$.capability.name'='file_read'",
        [&run], |row| row.get(0),
    ).unwrap();
    let read: Value = serde_json::from_str(&read).unwrap();
    assert_eq!(read["decisionSource"], "trusted-read-only");
    assert_eq!(read["authorization"]["decision"], "once");
    assert_eq!(
        read["access"]["directories"],
        json!([{"path":GRANTED,"access":"ro"}])
    );
    assert_eq!(read["fileRoot"]["writable"], false);
    let id = pending["id"].as_str().unwrap();
    let path = format!("/approvals/{id}/access-decision");
    let mut decision = json!({"requestId":"host-decision","expectedRevision":1,
        "expectedDigest":"stale","decision":"once"});
    assert_eq!(
        send(Method::POST, &path)
            .body(decision.to_string())
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::CONFLICT
    );
    decision["expectedDigest"] = pending["access"]["digest"].clone();
    let accepted = send(Method::POST, &path)
        .body(decision.to_string())
        .send()
        .await
        .unwrap();
    let status = accepted.status();
    let body = accepted.text().await.unwrap();
    assert_eq!(status, StatusCode::OK, "{body}");
    wait_for_run(&db, &run, "succeeded").await;
    assert_eq!(fs::read_to_string(rooted.join("target.txt")).unwrap(), BODY);
    let confirmed: i64 = db
        .query_row(
            "SELECT count(*) FROM execution_barriers WHERE run_id=?1 AND state='confirmed'",
            [&run],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(confirmed, 1);
    stop(&mut child).await;
    upstream.abort();
}
