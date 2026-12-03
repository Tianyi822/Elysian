use super::*;

#[tokio::test]
async fn candidate_waits_for_the_replica_and_resumes_without_replaying_the_tool() {
    let root = Fixture::new();
    seed_auth(&root);
    let provider = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let fixture = seed(&root, &provider);
    let db = Connection::open(fixture.database()).unwrap();
    db.busy_timeout(Duration::from_secs(5)).unwrap();
    db.execute_batch(
        "CREATE TRIGGER fixture_replica_unavailable BEFORE INSERT ON agent_record_watermarks
         WHEN EXISTS (SELECT 1 FROM calls WHERE state='succeeded')
         BEGIN SELECT RAISE(ABORT, 'fixture replica unavailable'); END;",
    )
    .unwrap();

    let requests = Arc::new(AtomicUsize::new(0));
    let router = Router::new().fallback({
        let requests = requests.clone();
        move |request: HttpRequest| {
            let turn = requests.fetch_add(1, Ordering::SeqCst);
            async move {
                if turn == 0 {
                    return Json(proposals(vec![proposal("sample", "platform_sample", "{}")]));
                }
                assert_eq!(turn, 1, "unexpected model retry");
                let body = axum::body::to_bytes(request.into_body(), 65_536)
                    .await
                    .unwrap();
                let body: Value = serde_json::from_slice(&body).unwrap();
                assert!(body["messages"].as_array().unwrap().iter().any(|message| {
                    message["role"] == "tool"
                        && message["content"].as_str().unwrap().contains("sampledAt")
                }));
                Json(response(false))
            }
        }
    });
    let upstream = tokio::spawn(async move { axum::serve(provider, router).await.unwrap() });
    let client = reqwest::Client::new();
    let get = |address: &str, path: &str| {
        client
            .get(format!("{address}{path}"))
            .header(header::COOKIE, "elysian_session=worker-test")
    };
    let (mut child, address) = start(&root).await;
    let waiting = state(&db, "waiting-storage").await;
    assert_eq!(waiting["phase"], "waiting-storage");
    assert_eq!(waiting["wait"]["attempts"], 1);
    assert_eq!(
        waiting["wait"]["reason"]["code"],
        "record-storage-unavailable"
    );
    assert_eq!(waiting["usage"]["calls"], 1);
    assert_eq!(requests.load(Ordering::SeqCst), 1);

    let calls = get(&address, &format!("/api/agent/runs/{RUN}/calls"))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .text()
        .await
        .unwrap();
    assert_eq!(
        serde_json::from_str::<Value>(&calls).unwrap()["items"][0]["status"],
        "succeeded"
    );
    let receipt: String = db
        .query_row("SELECT document FROM calls WHERE run_id=?", [RUN], |row| {
            row.get(0)
        })
        .unwrap();
    stop(&mut child).await;

    let (mut child, address) = start(&root).await;
    assert_eq!(state(&db, "waiting-storage").await["wait"], waiting["wait"]);
    let sessions = get(&address, "/api/agent/sessions")
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(sessions.contains(SESSION));

    db.execute_batch("DROP TRIGGER fixture_replica_unavailable")
        .unwrap();
    db.execute(
        "UPDATE runs SET document=json_set(document,'$.wait.nextAt',?1) WHERE id=?2",
        params![AT, RUN],
    )
    .unwrap();
    let done = state(&db, "succeeded").await;
    assert_eq!(done["usage"]["calls"], 1);
    assert!(done.get("wait").is_none());
    assert_eq!(requests.load(Ordering::SeqCst), 2);
    assert_eq!(
        db.query_row::<String, _, _>("SELECT document FROM calls WHERE run_id=?", [RUN], |row| {
            row.get(0)
        })
        .unwrap(),
        receipt
    );
    stop(&mut child).await;
    upstream.abort();
    let replica = fs::read_to_string(fixture.replica()).unwrap();
    assert!(replica.contains("recovery/waiting") && replica.contains("recovery/resuming"));
}
