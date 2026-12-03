use super::*;

#[tokio::test]
async fn candidate_blocks_executed_methods_and_keeps_failure_facts_after_summary_restart() {
    const TOOL: &str = "docker_images_list";
    let root = Fixture::new();
    let provider = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let engine_path = root.0.join("docker.sock");
    let socket = tokio::net::UnixListener::bind(&engine_path).unwrap();
    let inventory: Value =
        serde_json::from_str(include_str!("../../../../compat/go-inventory.json")).unwrap();
    let tool = inventory["tools"]
        .as_array()
        .unwrap()
        .iter()
        .find(|rule| rule["name"] == TOOL)
        .unwrap();
    let mut snapshot = tool_execution::snapshot();
    snapshot["tools"].as_array_mut().unwrap().push(json!({
        "name":TOOL,"description":"列出镜像摘要，最多 200 条；超限时标记截断",
        "source":"builtin","ref":{"id":"","revision":0},"readOnly":true,
        "catalogDigest":tool["agentDigest"],
        "parameters":{"additionalProperties":false,"properties":{},"type":"object"},
        "metadata":{"domain":"docker","action":TOOL,"effect":"read","exposure":"agent",
            "backend":"domain","version":"1","readOnly":true,"default":true}
    }));
    snapshot["eagerTools"] = json!([TOOL, "platform_sample"]);
    snapshot["digest"] = "".into();
    snapshot["digest"] = elysian_panel::tools::digest(snapshot.to_string().as_bytes()).into();
    let fixture = seed_catalog_with_context(&root, &provider, snapshot, 32768);
    let db = Connection::open(fixture.database()).unwrap();
    db.busy_timeout(Duration::from_secs(5)).unwrap();
    let dispatched = Arc::new(AtomicUsize::new(0));
    let engine = tokio::spawn(
        axum::serve(
            socket,
            Router::new().fallback({
                let dispatched = dispatched.clone();
                move |request: HttpRequest| {
                    let dispatched = dispatched.clone();
                    async move {
                        if let Some(reply) = execution_recovery_reply(&request) {
                            return Json(reply).into_response();
                        }
                        match request.uri().path() {
                            "/v1.41/version" => Json(json!({"ApiVersion":"1.52"})).into_response(),
                            "/v1.41/containers/json" => Json(json!([])).into_response(),
                            "/v1.41/images/json" => {
                                dispatched.fetch_add(1, Ordering::SeqCst);
                                (
                                    StatusCode::BAD_REQUEST,
                                    Json(json!({"message":"fixture rejected image list"})),
                                )
                                    .into_response()
                            }
                            path => panic!("unexpected request to fixture engine: {path}"),
                        }
                    }
                }
            }),
        )
        .into_future(),
    );
    let inference = Arc::new(AtomicUsize::new(0));
    let summaries = Arc::new(AtomicUsize::new(0));
    let summary_started = Arc::new(Notify::new());
    let upstream = tokio::spawn(
        axum::serve(
            provider,
            Router::new().fallback({
                let inference = inference.clone();
                let dispatched = dispatched.clone();
                let summaries = summaries.clone();
                let summary_started = summary_started.clone();
                move |Json(body): Json<Value>| {
                    let (inference, dispatched, summaries, summary_started) = (
                        inference.clone(),
                        dispatched.clone(),
                        summaries.clone(),
                        summary_started.clone(),
                    );
                    async move {
                        if !body["tools"].is_array() {
                            assert_eq!(summaries.fetch_add(1, Ordering::SeqCst), 0);
                            let messages = body["messages"].to_string();
                            assert!(messages.contains("3 项失败"));
                            assert!(messages.contains(TOOL));
                            assert!(
                                body["max_tokens"]
                                    .as_i64()
                                    .is_some_and(|value| value <= 2048)
                            );
                            summary_started.notify_one();
                            return std::future::pending::<HttpResponse>().await;
                        }
                        let index = inference.fetch_add(1, Ordering::SeqCst);
                        assert!(index < 6);
                        let mut calls = vec![proposal(&format!("image-list-{index}"), TOOL, "{}")];
                        if index >= 3 {
                            assert_eq!(dispatched.load(Ordering::SeqCst), 3);
                            let messages = body["messages"].to_string();
                            assert!(
                                messages.contains("禁止按原参数重复")
                                    || messages.contains("该方法按相同参数已连续失败")
                            );
                            calls.push(proposal(
                                "blocked-sibling",
                                "platform_sample",
                                r#"{"scope":"process"}"#,
                            ));
                        }
                        Json(proposals(calls)).into_response()
                    }
                }
            }),
        )
        .into_future(),
    );
    let (mut child, _) = start_with_engine(&root, &engine_path).await;
    tokio::time::timeout(WAIT, summary_started.notified())
        .await
        .unwrap();
    let committed: String = db
        .query_row("SELECT document FROM runs WHERE id=?", [RUN], |row| {
            row.get(0)
        })
        .unwrap();
    let committed: Value = serde_json::from_str(&committed).unwrap();
    assert_eq!(committed["pendingFailure"]["report"]["failed"], 3);
    assert_eq!(committed["diagnosis"]["rounds"], 3);
    assert_eq!(committed["diagnosis"]["methods"][0]["tool"], TOOL);
    child.kill().await.unwrap();
    (child, _) = start_with_engine(&root, &engine_path).await;
    let failed = state(&db, "interrupted").await;
    assert_eq!(failed["endReason"], "no-progress");
    assert_eq!(failed["report"]["failed"], 3);
    assert_eq!(failed["usage"]["calls"], 3);
    assert!(failed["pendingFailure"].is_null());
    assert!(failed["report"]["analysis"].is_null());
    assert_eq!(inference.load(Ordering::SeqCst), 6);
    assert_eq!(dispatched.load(Ordering::SeqCst), 3);
    assert_eq!(summaries.load(Ordering::SeqCst), 1);
    let records: (i64, i64) = db.query_row(
        "SELECT (SELECT COUNT(*) FROM model_requests WHERE run_id=?1 AND document->>'$.error.code'='method-blocked'),
             (SELECT COUNT(*) FROM model_requests WHERE run_id=?1 AND state='interrupted'
              AND document->>'$.purpose'='failure-summary')", [RUN],
        |row| Ok((row.get(0)?, row.get(1)?))
    ).unwrap();
    assert_eq!(records, (3, 1));
    stop(&mut child).await;
    upstream.abort();
    engine.abort();
}
