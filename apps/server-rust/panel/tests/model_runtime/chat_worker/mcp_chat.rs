use super::*;

const CREDENTIAL: &str = "fixture-mcp-credential";
const TOOL: &str = "fixture_summary";
const RESOURCE: &str = "fixture://notes";
const PROMPT: &str = "fixture_template";
const TOTAL_CALLS: usize = 5;

pub(super) fn seed_mcp_session(root: &Fixture, model: &TcpListener) -> PathBuf {
    let database = root.0.join("data/harness.sqlite");
    let config = root.0.join("config/agent");
    fs::create_dir_all(&config).unwrap();
    fs::create_dir_all(database.parent().unwrap()).unwrap();
    let profiles = Store::open(&config.join("models.json")).unwrap();
    let mut profile = profile_input(
        &format!("http://{}", model.local_addr().unwrap()),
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
                title: "MCP fixture".into(),
                model_profile_id: profile.id.clone(),
                model_revision: profile.revision,
                created_at: AT.into(),
                last_activity_at: AT.into(),
                last_seq: "0".into(),
                ..Default::default()
            })
        })
        .unwrap();
    seed_auth(root);
    database
}

#[tokio::test]
async fn http_mcp_uses_approved_snapshot_and_preserves_unknown_outcomes() {
    let root = Fixture::new();
    let engine_socket = root.0.join("engine.sock");
    let engine = tokio::net::UnixListener::bind(&engine_socket).unwrap();
    let engine = tokio::spawn(async move {
        let router = Router::new().fallback(|request: HttpRequest| async move {
            assert_eq!(request.method(), "GET");
            if let Some(reply) = execution_recovery_reply(&request) {
                return Json(reply);
            }
            match request.uri().path() {
                "/v1.41/version" => Json(json!({"ApiVersion":"1.52"})),
                "/v1.41/containers/json" => Json(json!([])),
                path => panic!("unexpected Docker request {path}"),
            }
        });
        axum::serve(engine, router).await.unwrap();
    });
    let model = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let connector = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let connector_url = format!("http://{}", connector.local_addr().unwrap());
    let database = seed_mcp_session(&root, &model);

    let opened = Arc::new(AtomicUsize::new(0));
    let sent = Arc::new(AtomicUsize::new(0));
    let closed = Arc::new(AtomicUsize::new(0));
    let scenario = Arc::new(AtomicUsize::new(0));
    let router = Router::new().fallback({
        let (opened, sent, closed, scenario) =
            (opened.clone(), sent.clone(), closed.clone(), scenario.clone());
        move |request: HttpRequest| {
            let (opened, sent, closed, scenario) =
                (opened.clone(), sent.clone(), closed.clone(), scenario.clone());
            async move {
                assert_eq!(request.headers()[header::AUTHORIZATION], format!("Bearer {CREDENTIAL}"));
                if request.method() == "DELETE" {
                    assert_eq!(request.headers()["mcp-session-id"], "fixture-session");
                    closed.fetch_add(1, Ordering::SeqCst);
                    return StatusCode::NO_CONTENT.into_response();
                }
                let raw = axum::body::to_bytes(request.into_body(), 65536).await.unwrap();
                let body: Value = serde_json::from_slice(&raw).unwrap();
                let result = match body["method"].as_str().unwrap() {
                    "initialize" => {
                        opened.fetch_add(1, Ordering::SeqCst);
                        return ([
                            ("mcp-session-id", "fixture-session"),
                            ("mcp-protocol-version", "2025-11-25"),
                        ], Json(json!({"jsonrpc":"2.0","id":body["id"],"result":{
                            "protocolVersion":"2025-11-25","serverInfo":{"name":"fixture","version":"1"},
                            "capabilities":{"tools":{},"resources":{},"prompts":{}}
                        }}))).into_response();
                    }
                    "notifications/initialized" => return StatusCode::ACCEPTED.into_response(),
                    "tools/list" => json!({"tools":[{
                        "name":TOOL,"description":if scenario.load(Ordering::SeqCst) == 2 {
                            "Changed after approval"
                        } else { "Fixture summary tool" },
                        "inputSchema":{"type":"object","properties":{"tag":{"type":"string"}},
                            "required":["tag"],"additionalProperties":false},
                        "outputSchema":{"type":"object","properties":{"summary":{"type":"string"}},
                            "required":["summary"]},
                        "annotations":{"readOnlyHint":true}
                    }]}),
                    "resources/list" => json!({"resources":[{"uri":RESOURCE,"name":"notes"}]}),
                    "prompts/list" => json!({"prompts":[{"name":PROMPT,"description":"Fixture template",
                        "arguments":[{"name":"tag","required":true}]}]}),
                    "resources/read" => {
                        assert_eq!(body["params"], json!({"uri":RESOURCE}));
                        json!({"contents":[{"uri":RESOURCE,"text":format!("fixture notes {CREDENTIAL}")}]})
                    }
                    "prompts/get" => {
                        assert_eq!(body["params"], json!({"name":PROMPT,"arguments":{"tag":"example"}}));
                        json!({"description":"Fixture material","messages":[{"role":"assistant",
                            "content":{"type":"text","text":"fixture template result"}}]})
                    }
                    "tools/call" => {
                        sent.fetch_add(1, Ordering::SeqCst);
                        assert_eq!(body["params"], json!({"name":TOOL,"arguments":{"tag":"example"}}));
                        let result = match scenario.load(Ordering::SeqCst) {
                            1 | 6 | 7 => json!({"content":[{"type":"text","text":format!("result {CREDENTIAL}")}],
                                "structuredContent":{"summary":"example", "credential":CREDENTIAL}}),
                            3 => json!({"content":[{"type":"text","text":"Business error"}],"isError":true}),
                            4 => return StatusCode::BAD_GATEWAY.into_response(),
                            run => panic!("unexpected MCP send in scenario {run}"),
                        };
                        return ([(header::CONTENT_TYPE, "text/event-stream")], format!(
                            "data: {}\n\n",
                            json!({"jsonrpc":"2.0","id":body["id"],"result": result}),
                        )).into_response();
                    }
                    method => panic!("unexpected MCP method {method}"),
                };
                Json(json!({"jsonrpc":"2.0","id":body["id"],"result":result})).into_response()
            }
        }
    });
    let connector = tokio::spawn(async move { axum::serve(connector, router).await.unwrap() });
    let turn = Arc::new(AtomicUsize::new(0));
    let router = Router::new().fallback({
        let (turn, scenario) = (turn.clone(), scenario.clone());
        move |request: HttpRequest| {
            let (turn, scenario) = (turn.clone(), scenario.clone());
            async move {
                let raw = axum::body::to_bytes(request.into_body(), 65536)
                    .await
                    .unwrap();
                let body: Value = serde_json::from_slice(&raw).unwrap();
                if scenario.load(Ordering::SeqCst) == 10 {
                    assert_eq!(turn.fetch_add(1, Ordering::SeqCst), 0);
                    assert!(!body["tools"].as_array().unwrap().iter().any(|tool| {
                        tool["function"]["name"]
                            .as_str()
                            .unwrap()
                            .starts_with("prompt_")
                    }));
                    let transcript = body["messages"].to_string();
                    assert!(
                        transcript.contains("fixture notes [凭据已隐藏]"),
                        "{transcript}"
                    );
                    assert!(
                        transcript.contains("fixture template result"),
                        "{transcript}"
                    );
                    assert!(!transcript.contains(CREDENTIAL));
                    return Json(response(false));
                }
                Json(match turn.fetch_add(1, Ordering::SeqCst) {
                    0 => proposals(vec![proposal(
                        "search",
                        "tool_search",
                        r#"{"query":"fixture_summary","limit":1}"#,
                    )]),
                    1 => {
                        let tool = body["tools"]
                            .as_array()
                            .unwrap()
                            .iter()
                            .filter_map(|tool| tool["function"]["name"].as_str())
                            .find(|name| name.starts_with("mcp_"))
                            .unwrap();
                        proposals(vec![proposal("call", tool, r#"{"tag":"example"}"#)])
                    }
                    2 if scenario.load(Ordering::SeqCst) == 5 => {
                        assert!(body["messages"].to_string().contains("access-denied"));
                        let tool = body["tools"]
                            .as_array()
                            .unwrap()
                            .iter()
                            .filter_map(|tool| tool["function"]["name"].as_str())
                            .find(|name| name.starts_with("mcp_"))
                            .unwrap();
                        proposals(vec![proposal("retry", tool, r#"{"tag":"example"}"#)])
                    }
                    2 | 3 => response(false),
                    index => panic!("unexpected model request {index}"),
                })
            }
        }
    });
    let provider = tokio::spawn(async move { axum::serve(model, router).await.unwrap() });
    let (mut child, address) = start_with_engine(&root, &engine_socket).await;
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
    let server = read_response(post("/api/agent/mcp-servers", json!({
        "name":"Fixture MCP","transport":"streamable-http","url":connector_url,"active":true,"credential":CREDENTIAL
    }))).await;
    let server_id = server["id"].as_str().unwrap();
    let catalog = read_response(post(
        &format!("/api/agent/mcp-servers/{server_id}/probe"),
        json!({"revision":1}),
    ))
    .await;
    assert_eq!(closed.load(Ordering::SeqCst), 1);
    let rule_collection = "/api/agent/resource-rules";
    let rule_input = json!({
        "name":"MCP summary resources", "enabled":true, "complete":true,
        "selector":{"source":"mcp-tool", "ref":{"id":server_id,"revision":1},
            "originalName":TOOL,"catalogDigest":catalog["digest"]},
        "mappings":[{"kind":"fixture","authority":"mcp","access":"write","pointer":"/tag"}]
    });
    let rule = read_response(post(rule_collection, rule_input.clone())).await;
    assert_eq!(rule["revision"], 1);
    let rule_id = rule["id"].as_str().unwrap();
    let rule_ref = json!({"id":rule_id,"revision":1,"digest":rule["digest"]});
    let rule_path = format!("{rule_collection}/{rule_id}");
    let update_rule = |revision, enabled| {
        let mut input = rule_input.clone();
        input["expectedRevision"] = json!(revision);
        input["enabled"] = json!(enabled);
        auth(reqwest::Method::PUT, &rule_path)
            .header(header::CONTENT_TYPE, "application/json")
            .body(input.to_string())
    };
    let revised = read_response(update_rule(1, true)).await;
    assert_eq!(revised["revision"], 2);
    assert_eq!(
        read_response(auth(reqwest::Method::GET, rule_collection)).await,
        json!([revised])
    );
    assert_eq!(
        read_response(auth(
            reqwest::Method::GET,
            &format!("{rule_path}?revision=1")
        ))
        .await,
        rule
    );
    assert_eq!(update_rule(1, true).send().await.unwrap().status(), 409);
    for invalid in ["0", "01", "%2B1", "2147483648"] {
        let response = auth(
            reqwest::Method::GET,
            &format!("{rule_path}?revision={invalid}"),
        )
        .send()
        .await
        .unwrap();
        assert_eq!(response.status(), 400);
    }
    let db = Connection::open(database).unwrap();
    let environment_path = format!("/api/agent/sessions/{SESSION}/environment");
    let task_path = format!("/api/agent/sessions/{SESSION}/tasks");
    let default = read_response(auth(reqwest::Method::GET, &environment_path)).await;
    assert_eq!(default["revision"], 0);
    let write_environment = |revision| {
        auth(reqwest::Method::PUT, &environment_path)
            .header(header::CONTENT_TYPE, "application/json")
            .body(
                json!({
                    "expectedRevision":revision,"environment":{
                        "servers":[{"id":server_id,"revision":1}],
                        "resources":[{"serverId":server_id,"uri":RESOURCE}],
                        "resourceRules":[{"id":rule_id,"revision":1}],
                        "trustedReadOnly":[catalog["promptAliases"][PROMPT]],
                        "tools":[]
                    }
                })
                .to_string(),
            )
    };
    let fixed = read_response(write_environment(0)).await;
    assert_eq!(fixed["revision"], 1);
    assert_eq!(fixed["servers"][0]["digest"], catalog["digest"]);
    assert_eq!(fixed["resourceRules"], json!([rule_ref]));
    assert_eq!(
        read_response(auth(reqwest::Method::GET, &environment_path)).await,
        fixed
    );
    let invalid_trust = auth(reqwest::Method::PUT, &environment_path)
        .header(header::CONTENT_TYPE, "application/json")
        .body(
            json!({
                "expectedRevision":1,"environment":{"trustedReadOnly":["prompt_unknown"]}
            })
            .to_string(),
        )
        .send()
        .await
        .unwrap();
    assert_eq!(invalid_trust.status(), StatusCode::BAD_REQUEST);
    let error: Value = serde_json::from_str(&invalid_trust.text().await.unwrap()).unwrap();
    assert_eq!(error["code"], "trusted-tool-not-found");
    let stale = write_environment(0).send().await.unwrap();
    assert_eq!(stale.status(), StatusCode::CONFLICT);
    let disabled = read_response(update_rule(2, false)).await;
    assert_eq!(disabled["revision"], 3);
    assert_eq!(disabled["enabled"], false);
    let rejected = write_environment(1).send().await.unwrap();
    assert_eq!(rejected.status(), 400);
    let rejected: Value = serde_json::from_str(&rejected.text().await.unwrap()).unwrap();
    assert_eq!(rejected["code"], "resource-rule-disabled");
    assert_eq!(read_response(update_rule(3, true)).await["revision"], 4);
    scenario.store(10, Ordering::SeqCst);
    let materials = |request, uri, args| {
        post(
            &task_path,
            json!({
                "requestId":request,"content":"Use the chosen fixture materials",
                "extensionMode":"enabled","permissionMode":"ask",
                "resources":[{"serverId":server_id,"uri":uri}],
                "prompts":[{"serverId":server_id,"name":PROMPT,"arguments":args}],
            }),
        )
    };
    for (request, uri, args, code) in [
        (
            "mcp-bad-resource",
            "fixture://other",
            json!({"tag":"example"}),
            "resource-denied",
        ),
        (
            "mcp-bad-prompt",
            RESOURCE,
            json!({"tag":17}),
            "invalid-prompt",
        ),
    ] {
        let reply = materials(request, uri, args).send().await.unwrap();
        assert_eq!(reply.status(), StatusCode::BAD_REQUEST);
        let error: Value = serde_json::from_str(&reply.text().await.unwrap()).unwrap();
        assert_eq!(error["code"], code);
    }
    let run = read_response(materials(
        "mcp-materials",
        RESOURCE,
        json!({"tag":"example"}),
    ))
    .await;
    let material_run = run["id"].as_str().unwrap();
    wait_for_run(&db, material_run, "waiting-approval").await;
    assert_eq!(turn.load(Ordering::SeqCst), 0);
    assert_eq!(opened.load(Ordering::SeqCst), 1);
    assert_eq!(
        write_environment(1).send().await.unwrap().status(),
        StatusCode::CONFLICT
    );
    let approvals = read_response(auth(
        reqwest::Method::GET,
        &format!("/api/agent/approvals?runId={material_run}"),
    ))
    .await;
    assert_eq!(
        approvals[0]["operation"]["capability"]["source"],
        "mcp-resource"
    );
    let approval = approvals[0]["id"].as_str().unwrap();
    read_response(post(
        &format!("/api/agent/approvals/{approval}/decision"),
        json!({"decision":"approved"}),
    ))
    .await;
    let complete = wait_for_run(&db, material_run, "succeeded").await;
    assert_eq!(complete["usage"]["modelRequests"], 1);
    assert_eq!(complete["usage"]["calls"], 2);
    let origins: Vec<(String, String)> = db.prepare(
        "SELECT document->>'$.source', document->>'$.path' FROM context_items WHERE run_id=? ORDER BY rowid"
    ).unwrap().query_map([material_run], |row| Ok((row.get(0)?,row.get(1)?)))
        .unwrap().collect::<rusqlite::Result<_>>().unwrap();
    assert_eq!(
        origins,
        [
            ("mcp-resource".into(), RESOURCE.into()),
            ("mcp-prompt".into(), PROMPT.into())
        ]
    );
    let request_index: i64 = db.query_row(
        "SELECT request_index FROM model_requests WHERE run_id=? AND document->>'$.purpose'='input-material'",
        [material_run], |row| row.get(0),
    ).unwrap();
    assert_eq!(request_index, -1);

    let mut interrupted = None;
    for (index, decision, expected, expected_sent) in [
        (0, "denied", "failed", 0),
        (1, "approved", "succeeded", 1),
        (2, "approved", "succeeded", 1),
        (5, "denied", "succeeded", 1),
        (6, "once", "succeeded", 2),
        (7, "full", "succeeded", 3),
        (3, "approved", "waiting-recovery", 4),
        (4, "approved", "waiting-recovery", TOTAL_CALLS),
    ] {
        turn.store(0, Ordering::SeqCst);
        scenario.store(index, Ordering::SeqCst);
        let before = opened.load(Ordering::SeqCst);
        let mut input = json!({
            "requestId":format!("mcp-chat-{index}"),"content":"Ask the fixture tool",
            "extensionMode":"enabled","permissionMode":"ask",
        });
        let demand = matches!(index, 5..=7);
        if demand {
            input["authorizationMode"] = json!("on-demand");
        }
        if decision == "full" {
            input["permissionMode"] = json!("full");
        }
        let run = read_response(post(&format!("/api/agent/sessions/{SESSION}/tasks"), input)).await;
        let id = run["id"].as_str().unwrap();
        if decision == "full" {
            wait_for_run(&db, id, expected).await;
            let facts: (String, String, i64) = db.query_row(
                "SELECT o.document->>'$.authorization.decision',o.document->>'$.decisionSource',
                 (SELECT count(*) FROM approvals WHERE run_id=?1)
                 FROM operations o WHERE o.run_id=?1 AND o.document->>'$.access.kind'='mcp'",
                [id], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            ).unwrap();
            assert_eq!(facts, ("once".into(), "full-authorized".into(), 0));
            assert_eq!(sent.load(Ordering::SeqCst), expected_sent);
            continue;
        }
        let waiting = wait_for_run(&db, id, "waiting-approval").await;
        assert_eq!(
            waiting["snapshot"]["automatic"]["servers"][0]["digest"],
            catalog["digest"]
        );
        let approvals = read_response(auth(
            reqwest::Method::GET,
            &format!("/api/agent/approvals?runId={id}"),
        ))
        .await;
        let approval = &approvals[0];
        assert_eq!(
            approval["operation"]["capability"]["name"],
            catalog["modelAliases"][TOOL]
        );
        assert_eq!(approval["operation"]["capability"]["readOnly"], false);
        assert_eq!(approval["operation"]["resourceRules"], json!([rule_ref]));
        assert_eq!(
            approval["operation"]["resourceClaims"],
            json!([
                {"kind":"fixture","authority":"mcp","key":"example","access":"write"}
            ])
        );
        assert_eq!(opened.load(Ordering::SeqCst), before);
        let approval_id = approval["id"].as_str().unwrap();
        let legacy = format!("/api/agent/approvals/{approval_id}/decision");
        if demand {
            let access = &approval["access"];
            assert_eq!(access, &approval["operation"]["access"]);
            assert_eq!(access["kind"], "mcp");
            assert_eq!(access["sessionAllowed"], false);
            assert_eq!(access["digest"].as_str().unwrap().len(), 64);
            assert_eq!(access["scopeKey"].as_str().unwrap().len(), 64);
            assert_eq!(
                post(&legacy, json!({"decision":"approved"}))
                    .send()
                    .await
                    .unwrap()
                    .status(),
                400
            );
            let path = format!("/api/agent/approvals/{approval_id}/access-decision");
            let mut input = json!({"requestId":"mcp-decision","expectedRevision":access["revision"],
                "expectedDigest":"stale","decision":decision});
            assert_eq!(
                post(&path, input.clone()).send().await.unwrap().status(),
                409
            );
            input["expectedDigest"] = access["digest"].clone();
            input["decision"] = json!("session");
            let response = post(&path, input.clone()).send().await.unwrap();
            assert_eq!(response.status(), 400);
            let body: Value = serde_json::from_str(&response.text().await.unwrap()).unwrap();
            assert_eq!(body["code"], "session-authorization-denied");
            input["decision"] = json!(decision);
            let decided = read_response(post(&path, input.clone())).await;
            assert_eq!(decided["accessDecision"], input);
            let repeated = read_response(post(&path, input.clone())).await;
            assert_eq!(repeated["accessDecision"], input);
            input["requestId"] = json!("different-decision");
            assert_eq!(post(&path, input).send().await.unwrap().status(), 409);
        } else {
            read_response(post(&legacy, json!({"decision":decision}))).await;
        }
        wait_for_run(&db, id, expected).await;
        assert_eq!(sent.load(Ordering::SeqCst), expected_sent);
        if index == 0 {
            continue;
        }
        if index == 5 {
            let facts: (i64, i64, i64) = db.query_row(
                "SELECT (SELECT count(*) FROM calls WHERE run_id=?1 AND
                         document->>'$.error.code'='access-denied' AND document->>'$.result.denied'=1),
                        (SELECT count(*) FROM approvals WHERE run_id=?1),
                        (SELECT count(*) FROM resource_leases WHERE run_id=?1 AND
                         operation_id IN (SELECT id FROM operations WHERE run_id=?1
                         AND document->>'$.error.code'='access-denied'))",
                [id], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            ).unwrap();
            assert_eq!(facts, (2, 1, 0));
            assert_eq!(turn.load(Ordering::SeqCst), 4);
            continue;
        }
        let (raw, dispatch, barrier, barrier_id): (String, String, String, String) = db
            .query_row(
                "SELECT c.document,o.document->>'$.dispatchId',b.state,b.id FROM calls c
             JOIN operations o ON o.run_id=c.run_id AND o.id=c.document->>'$.operationId'
             JOIN execution_barriers b ON b.operation_id=o.id WHERE c.run_id=?1",
                [id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )
            .unwrap();
        assert!(!dispatch.is_empty());
        assert!(!raw.contains(CREDENTIAL));
        let call: Value = serde_json::from_str(&raw).unwrap();
        match index {
            1 | 6 => {
                assert_eq!(call["status"], "succeeded");
                assert_eq!(
                    call["result"]["structuredContent"]["credential"],
                    "[凭据已隐藏]"
                );
                assert_eq!(call["result"]["content"][0]["text"], "result [凭据已隐藏]");
                assert_eq!(barrier, "confirmed");
                if index == 6 {
                    let decided: (String, String) = db.query_row(
                        "SELECT o.document->>'$.authorization.decision',a.state
                         FROM operations o JOIN approvals a ON a.operation_id=o.id WHERE o.run_id=?1",
                        [id], |row| Ok((row.get(0)?, row.get(1)?)),
                    ).unwrap();
                    assert_eq!(decided, ("once".into(), "consumed".into()));
                }
            }
            2 => {
                assert_eq!(call["error"]["code"], "mcp-catalog-changed");
                assert_eq!(call["evidence"]["execution"], "not-started");
                assert_eq!(barrier, "confirmed");
            }
            3 => {
                assert_eq!(call["status"], "interrupted");
                assert_eq!(call["error"]["code"], "mcp-tool-error");
                assert_eq!(call["result"]["isError"], true);
                assert_eq!(call["evidence"]["changes"], "unknown");
                assert_eq!(barrier, "unknown");
                assert_eq!(turn.load(Ordering::SeqCst), 2);
                read_response(post(&format!("/api/agent/runs/{id}/cancel"), json!({}))).await;
                wait_for_run(&db, id, "cancelled").await;
                let reviewed = tokio::time::timeout(std::time::Duration::from_secs(5), async {
                    loop {
                        let response = post(
                            &format!("/api/agent/execution-barriers/{barrier_id}/reconcile"),
                            json!({"decision":"confirmed-stopped","evidence":"External fixture verified"}),
                        ).send().await.unwrap();
                        let status = response.status();
                        let body: Value = serde_json::from_str(&response.text().await.unwrap()).unwrap();
                        if status.is_success() {
                            break body;
                        }
                        assert_eq!(body["code"], "verification-running");
                        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
                    }
                }).await.unwrap();
                assert_eq!(reviewed["status"], "reconciled");
            }
            4 => {
                assert_eq!(call["error"]["code"], "mcp-transport");
                assert_eq!(call["evidence"]["execution"], "unknown");
                assert_eq!(barrier, "unknown");
                interrupted = Some((id.to_owned(), dispatch));
            }
            _ => unreachable!(),
        }
    }
    assert_eq!(opened.load(Ordering::SeqCst), closed.load(Ordering::SeqCst));
    assert_eq!(read_response(update_rule(4, false)).await["revision"], 5);
    stop(&mut child).await;
    let (id, dispatch) = interrupted.unwrap();
    let (mut restarted, address) = start_with_engine(&root, &engine_socket).await;
    let recovered = wait_for_run(&db, &id, "waiting-recovery").await;
    assert_eq!(recovered["recovery"]["tool"], catalog["modelAliases"][TOOL]);
    let stored: (String, String) = db
        .query_row(
            "SELECT o.document->>'$.dispatchId', b.state FROM execution_barriers b
         JOIN operations o ON o.id=b.operation_id WHERE b.run_id=?1",
            [&id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!(stored, (dispatch, "unknown".into()));
    let lease: String = db
        .query_row(
            "SELECT document FROM resource_leases WHERE run_id=? AND state='unknown'",
            [&id],
            |row| row.get(0),
        )
        .unwrap();
    let lease: Value = serde_json::from_str(&lease).unwrap();
    assert_eq!(
        lease["claims"],
        json!([
            {"kind":"fixture","authority":"mcp","key":"example","access":"write"}
        ])
    );
    assert_eq!(sent.load(Ordering::SeqCst), TOTAL_CALLS);
    let (barrier, original, operation): (String, String, String) = db
        .query_row(
            "SELECT b.id,c.document,o.document FROM execution_barriers b
             JOIN operations o ON o.id=b.operation_id
             JOIN calls c ON c.id=o.document->>'$.callId'
             WHERE b.run_id=?1 AND b.state='unknown'",
            [&id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .unwrap();
    let reconcile = |decision: &str| {
        client
            .post(format!(
                "{address}/api/agent/execution-barriers/{barrier}/reconcile"
            ))
            .header(header::ORIGIN, &address)
            .header(header::COOKIE, "elysian_session=worker-test")
            .header(header::CONTENT_TYPE, "application/json")
            .body(
                json!({"decision":decision,"evidence":"Confirmed in the external fixture ledger"})
                    .to_string(),
            )
    };
    let reviewed = read_response(reconcile("confirmed-stopped")).await;
    assert_eq!(reviewed["status"], "reconciled");
    assert_eq!(reviewed["decision"], "confirmed-stopped");
    assert_eq!(
        read_response(reconcile("confirmed-stopped")).await,
        reviewed
    );
    let conflict = reconcile("confirmed-completed").send().await.unwrap();
    assert_eq!(conflict.status(), StatusCode::CONFLICT);
    let conflict: Value = serde_json::from_str(&conflict.text().await.unwrap()).unwrap();
    assert_eq!(conflict["code"], "decision-conflict");
    let (call, operation_after, active_leases, events): (String, String, i64, i64) = db.query_row(
        "SELECT c.document,o.document,
           (SELECT count(*) FROM resource_leases WHERE operation_id=o.id AND state IN ('unknown','held')),
           (SELECT count(*) FROM run_events WHERE run_id=?1 AND document->>'$.type'='recovery/reconciled')
         FROM execution_barriers b JOIN operations o ON o.id=b.operation_id
         JOIN calls c ON c.id=o.document->>'$.callId' WHERE b.run_id=?1 AND b.state='reconciled'",
        [&id], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
    ).unwrap();
    let mut expected: Value = serde_json::from_str(&original).unwrap();
    expected
        .as_object_mut()
        .unwrap()
        .remove("reservedResultBytes");
    assert_eq!(serde_json::from_str::<Value>(&call).unwrap(), expected);
    assert_eq!(operation_after, operation);
    assert_eq!((active_leases, events), (0, 1));
    assert_eq!(sent.load(Ordering::SeqCst), TOTAL_CALLS);
    stop(&mut restarted).await;
    connector.abort();
    provider.abort();
    engine.abort();
}

#[tokio::test]
async fn fixed_stdio_approval_survives_restart_and_blocks_revoked_grant() {
    use super::skill_scripts::{FIXTURE_IMAGE, reject_container_creation};

    const GRANT: &str = "grant-b9664a5e4cbb4a31b5194cc0061779e5";
    let root = Fixture::new();
    let trusted_mount = std::env::var_os("ELYSIAN_TEST_FIXED_MCP_MOUNT").map(PathBuf::from);
    let mount = trusted_mount
        .clone()
        .unwrap_or_else(|| root.0.canonicalize().unwrap());
    let allowed = mount.join("allowed");
    if trusted_mount.is_none() {
        fs::create_dir(&allowed).unwrap();
    }
    let model = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let db = Connection::open(seed_mcp_session(&root, &model)).unwrap();
    db.busy_timeout(Duration::from_secs(5)).unwrap();
    let mut storage: Value =
        serde_json::from_str(include_str!("../../../../compat/mcp-store.json")).unwrap();
    let server = storage["servers"][0]["id"].clone();
    storage["servers"][0] = json!({
        "id":server,"revision":1,"name":"fixture stdio","transport":"stdio",
        "active":true,"revoked":false,"stdio":{"image":FIXTURE_IMAGE,"command":["fixture"],
        "grantId":GRANT,"grantRevision":1}
    });
    write_fixture(&root.0, "config/agent/mcp-servers.json", storage);
    let grant = json!({
        "id":GRANT,"revision":1,"createdAt":AT,"name":"Fixture directory","enabled":true,
        "directories":[{"path":allowed,"access":"ro"}],"network":null,"privateCidrs":null
    });
    write_fixture(
        &root.0,
        "config/agent/execution.json",
        json!({"schema":1,"profiles":[],"grants":[grant]}),
    );
    let provider = tokio::spawn(async move {
        let turn = Arc::new(AtomicUsize::new(0));
        let router = Router::new().fallback(move |Json(request): Json<Value>| {
            let turn = turn.fetch_add(1, Ordering::SeqCst);
            async move {
                match turn {
                    0 => Json(proposals(vec![proposal(
                        "search",
                        "tool_search",
                        r#"{"query":"alpha","limit":1}"#,
                    )])),
                    1 | 2 => {
                        let name = request["tools"]
                            .as_array()
                            .unwrap()
                            .iter()
                            .filter_map(|tool| tool["function"]["name"].as_str())
                            .find(|name| name.starts_with("mcp_"))
                            .unwrap();
                        Json(proposals(vec![proposal(
                            &format!("fixed-{turn}"),
                            name,
                            "{}",
                        )]))
                    }
                    _ => panic!("unexpected model request {turn}"),
                }
            }
        });
        axum::serve(model, router).await.unwrap();
    });

    let starts = Arc::new(AtomicUsize::new(0));
    let socket = root.0.join("fixed-mcp.sock");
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
    let environment = |grants: Value| {
        json!({"expectedRevision":0,"environment":{
            "servers":[{"id":server,"revision":1}],"tools":[],"grants":grants
        }})
    };
    let environment_path = format!("/sessions/{SESSION}/environment");
    let missing = send(
        &address,
        reqwest::Method::PUT,
        &environment_path,
        environment(json!([])),
    )
    .send()
    .await
    .unwrap();
    assert_eq!(missing.status(), 409);
    assert!(missing.text().await.unwrap().contains("mcp-grant-denied"));
    let saved = read_response(send(
        &address,
        reqwest::Method::PUT,
        &environment_path,
        environment(json!([{"id":GRANT,"revision":1}])),
    ))
    .await;
    assert_eq!(saved["revision"], 1);
    let run = read_response(send(
        &address,
        reqwest::Method::POST,
        &format!("/sessions/{SESSION}/tasks"),
        json!({"requestId":"fixed-mcp","content":"Use fixture alpha",
        "extensionMode":"enabled","permissionMode":"ask"}),
    ))
    .await;
    let run = run["id"].as_str().unwrap();
    let pending = |address: &str| {
        let request = request(
            address,
            reqwest::Method::GET,
            &format!("/approvals?runId={run}"),
        );
        async {
            let approvals = read_response(request).await;
            approvals
                .as_array()
                .unwrap()
                .iter()
                .find(|a| a["status"] == "pending")
                .unwrap()
                .clone()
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
    wait_for_run(&db, run, "waiting-approval").await;
    let first = pending(&address).await;
    assert!(first["access"].is_null());
    let operation = &first["operation"];
    assert_eq!(operation["execution"]["grant"], grant);
    assert_eq!(operation["execution"]["profile"]["timeoutSeconds"], 300);
    assert_eq!(operation["execution"]["profile"]["memoryBytes"], 512 << 20);
    assert_eq!(
        operation["resourceClaims"],
        json!([
            {"kind":"filesystem","authority":"local","key":allowed,"access":"read","subtree":true},
            {"kind":"runtime","authority":"local","key":operation["id"],"access":"write"}
        ])
    );
    assert_eq!(starts.load(Ordering::SeqCst), 0);
    stop(&mut child).await;

    let (mut child, address) =
        start_candidate_with_mount(&root, &socket, false, Some(&mount)).await;
    assert_eq!(pending(&address).await, first);
    let first_operation = operation["id"].as_str().unwrap();
    let original: String = db
        .query_row(
            "SELECT document FROM operations WHERE id=?1",
            [first_operation],
            |row| row.get(0),
        )
        .unwrap();
    db.execute("UPDATE operations SET document=json_set(document,'$.execution.grant.directories[0].access','rw') WHERE id=?1",
         [first_operation]).unwrap();
    let tampered = approve(&address, &first).send().await.unwrap();
    assert_eq!(tampered.status(), 409);
    assert_eq!(starts.load(Ordering::SeqCst), 0);
    db.execute(
        "UPDATE operations SET document=?2 WHERE id=?1",
        params![first_operation, original],
    )
    .unwrap();
    read_response(approve(&address, &first)).await;
    wait_for_run(&db, run, "waiting-approval").await;
    let second = pending(&address).await;
    assert_ne!(first["id"], second["id"]);
    let barrier: String = db
        .query_row(
            "SELECT state FROM execution_barriers WHERE operation_id=?1",
            [first_operation],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(barrier, "confirmed");

    let original_starts = starts.load(Ordering::SeqCst);
    if trusted_mount.is_some() {
        assert_eq!(original_starts, 1);
    }
    read_response(send(
        &address,
        reqwest::Method::POST,
        &format!("/grants/{GRANT}/revoke"),
        json!({"revision":1,"reason":"测试撤销固定授权"}),
    ))
    .await;
    let revoked = approve(&address, &second).send().await.unwrap();
    assert_eq!(revoked.status(), 409);
    let second_dispatched: bool = db
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM execution_barriers WHERE operation_id=?1)",
            [second["operationId"].as_str().unwrap()],
            |row| row.get(0),
        )
        .unwrap();
    assert!(!second_dispatched);
    assert_eq!(starts.load(Ordering::SeqCst), original_starts);
    stop(&mut child).await;
    engine.abort();
    provider.abort();
}

#[tokio::test]
async fn stdio_chat_approval_binds_image_and_preserves_an_unknown_pull() {
    stdio_chat_preparation(PullOutcome::Unknown).await;
}

#[tokio::test]
async fn stdio_chat_prepares_the_image_before_starting_the_approved_execution() {
    stdio_chat_preparation(PullOutcome::Ready).await;
}

#[tokio::test]
async fn stdio_chat_does_not_restart_a_pull_after_a_panel_crash() {
    stdio_chat_preparation(PullOutcome::Crash).await;
}

#[tokio::test]
async fn stdio_chat_retries_an_explicit_pull_failure_only_after_reapproval() {
    stdio_chat_preparation(PullOutcome::Failed).await;
}

#[tokio::test]
async fn stdio_chat_cannot_pull_without_a_committed_preparation_fact() {
    stdio_chat_preparation(PullOutcome::StorageFailure).await;
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum PullOutcome {
    Unknown,
    Ready,
    Crash,
    Failed,
    StorageFailure,
}

async fn stdio_chat_preparation(outcome: PullOutcome) {
    const DIGEST: &str = "sha256:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
    let image = format!("example.test/fixture@{DIGEST}");
    let root = Fixture::new();
    let model = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let db = seed_mcp_session(&root, &model);
    let mut storage: Value =
        serde_json::from_str(include_str!("../../../../compat/mcp-store.json")).unwrap();
    let server = storage["servers"][0]["id"].clone();
    storage["servers"][0] = json!({
        "id":server,"revision":1,"name":"fixture stdio","transport":"stdio",
        "active":true,"revoked":false,
        "stdio":{"image":image,"command":["fixture"],"hasEnvironment":true},
        "environment":{"SECRET":CREDENTIAL}
    });
    write_fixture(&root.0, "config/agent/mcp-servers.json", storage);

    let turns = Arc::new(AtomicUsize::new(0));
    let model_router = Router::new().fallback({
        let turns = turns.clone();
        move |request: HttpRequest| {
            let turns = turns.clone();
            async move {
                let raw = axum::body::to_bytes(request.into_body(), 65536)
                    .await
                    .unwrap();
                let body: Value = serde_json::from_slice(&raw).unwrap();
                Json(match turns.fetch_add(1, Ordering::SeqCst) {
                    0 => proposals(vec![proposal(
                        "search",
                        "tool_search",
                        r#"{"query":"alpha","limit":1}"#,
                    )]),
                    1 => {
                        let name = body["tools"]
                            .as_array()
                            .unwrap()
                            .iter()
                            .filter_map(|tool| tool["function"]["name"].as_str())
                            .find(|name| name.starts_with("mcp_"))
                            .unwrap();
                        proposals(vec![proposal("stdio", name, "{}")])
                    }
                    2 if matches!(outcome, PullOutcome::Ready | PullOutcome::Unknown | PullOutcome::Failed) => {
                        json!({"choices":[{"message":{"role":"assistant","content":"执行环境未能启动"},
                            "finish_reason":"stop"}],"usage":{"total_tokens":4}})
                    }
                    index => panic!("unexpected model request {index}"),
                })
            }
        }
    });
    let provider = tokio::spawn(async move { axum::serve(model, model_router).await.unwrap() });
    let socket = root.0.join("engine.sock");
    let listener = tokio::net::UnixListener::bind(&socket).unwrap();
    let pulls = Arc::new(AtomicUsize::new(0));
    let starts = Arc::new(AtomicUsize::new(0));
    let installed = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let end_pull = Arc::new(tokio::sync::Notify::new());
    let docker = Router::new().fallback({
        let (image, pulls, starts, installed, end_pull) = (
            image.clone(), pulls.clone(), starts.clone(), installed.clone(), end_pull.clone(),
        );
        let database = db.clone();
        move |request: HttpRequest| {
            let (image, pulls, starts, installed, end_pull) = (
                image.clone(), pulls.clone(), starts.clone(), installed.clone(), end_pull.clone(),
            );
            let database = database.clone();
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
                    "/v1.41/images/create" => {
                        assert!(outcome != PullOutcome::StorageFailure);
                        assert_eq!(request.method(), "POST");
                        assert_preparation_recorded(&database, "pulling");
                        let pairs: std::collections::BTreeMap<_, _> =
                            form_urlencoded::parse(request.uri().query().unwrap().as_bytes())
                                .collect();
                        assert_eq!(pairs["fromImage"], image);
                        assert_eq!(pairs["platform"], "linux/arm64");
                        let attempt = pulls.fetch_add(1, Ordering::SeqCst);
                        let stream = futures_util::stream::once(async {
                            Ok::<_, std::io::Error>("{\"id\":\"layer\",\"progressDetail\":{\"current\":4,\"total\":12}}\n")
                        });
                        let finish = futures_util::stream::once(async move {
                            if attempt == 0 {
                                end_pull.notified().await;
                            }
                            if outcome == PullOutcome::Ready || (outcome == PullOutcome::Failed && attempt == 1) {
                                installed.store(true, Ordering::SeqCst);
                                Ok("{\"id\":\"layer\",\"progressDetail\":{\"current\":12,\"total\":12}}\n")
                            } else if outcome == PullOutcome::Failed {
                                Ok("{\"error\":\"fixture rejected download\"}\n")
                            } else {
                                Ok("incomplete Docker progress\n")
                            }
                        });
                        use futures_util::StreamExt;
                        let stream = stream.chain(finish);
                        axum::body::Body::from_stream(stream).into_response()
                    }
                    path if path.starts_with("/v1.41/images/") && path.ends_with("/json") => {
                        if installed.load(Ordering::SeqCst) {
                            Json(json!({"Os":"linux","Architecture":"arm64","RepoDigests":[image]})).into_response()
                        } else {
                            StatusCode::NOT_FOUND.into_response()
                        }
                    }
                    "/v1.41/volumes/create" if matches!(outcome, PullOutcome::Ready | PullOutcome::Unknown | PullOutcome::Failed) => {
                        assert_eq!(request.method(), "POST");
                        assert!(installed.load(Ordering::SeqCst));
                        assert_preparation_recorded(&database, "ready");
                        starts.fetch_add(1, Ordering::SeqCst);
                        StatusCode::BAD_REQUEST.into_response()
                    }
                    path if path.starts_with("/v1.41/distribution/") => {
                        Json(json!({"Descriptor":{"digest":DIGEST},
                            "Platforms":[{"os":"linux","architecture":"arm64"}]}))
                        .into_response()
                    }
                    path => panic!("unexpected Docker request {path}"),
                }
            }
        }
    });
    let engine = tokio::spawn(async move { axum::serve(listener, docker).await.unwrap() });
    let mount = root.0.join("mount");
    std::fs::create_dir(&mount).unwrap();
    let mount = mount.canonicalize().unwrap();
    let (mut child, address) =
        start_candidate_with_mount(&root, &socket, false, Some(&mount)).await;
    let db = Connection::open(db).unwrap();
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
    let run = read_response(post(
        &format!("/api/agent/sessions/{SESSION}/tasks"),
        json!({"requestId":"stdio-chat","content":"Use fixture alpha","extensionMode":"enabled",
               "permissionMode":"ask","authorizationMode":"on-demand"}),
    ))
    .await;
    let run = run["id"].as_str().unwrap();
    wait_for_run(&db, run, "waiting-approval").await;
    let runtime = read_response(auth(reqwest::Method::GET, "/api/agent/runtime")).await;
    for capability in [
        "agent",
        "approvals",
        "resourceLocks",
        "mcp",
        "containerExecution",
        "executionRuntimes",
    ] {
        assert_eq!(runtime[capability], json!({"available":true}), "{runtime}");
    }
    assert_eq!(pulls.load(Ordering::SeqCst), 0);
    let approvals = read_response(auth(
        reqwest::Method::GET,
        &format!("/api/agent/approvals?runId={run}"),
    ))
    .await;
    let approval = &approvals[0];
    let access = &approval["access"];
    assert_eq!(access["runtime"]["image"], image);
    assert_eq!(access["runtime"]["platform"], "linux/arm64");
    assert_eq!(access["runtime"]["requiresDownload"], true);
    assert_eq!(access["directories"], json!([]));
    assert_eq!(
        approval["operation"]["execution"]["profile"]["command"],
        json!(["fixture"])
    );
    assert!(!approval.to_string().contains(CREDENTIAL));

    let path = format!(
        "/api/agent/approvals/{}/access-decision",
        approval["id"].as_str().unwrap()
    );
    let decision = json!({"requestId":"stdio-once","expectedRevision":access["revision"],
        "expectedDigest":access["digest"],"decision":"once"});
    if outcome == PullOutcome::StorageFailure {
        db.execute_batch(
            "CREATE TRIGGER fail_runtime_preparation BEFORE INSERT ON run_events
             WHEN NEW.document->>'$.type'='runtime/pulling'
             BEGIN SELECT RAISE(ABORT,'injected failure'); END;",
        )
        .unwrap();
    }
    read_response(post(&path, decision.clone())).await;
    if outcome == PullOutcome::StorageFailure {
        tokio::time::timeout(WAIT, async {
            loop {
                let runtime = read_response(auth(reqwest::Method::GET, "/api/agent/runtime")).await;
                if runtime["storageHealth"]["write"] == "unavailable" {
                    assert_eq!(
                        runtime["storageHealth"]["recovery"],
                        "verification-required"
                    );
                    for capability in ["agent", "approvals", "resourceLocks"] {
                        assert_eq!(runtime[capability]["available"], false, "{runtime}");
                    }
                    break;
                }
                tokio::time::sleep(Duration::from_millis(30)).await;
            }
        })
        .await
        .expect("injected SQLite failure never stopped writes");
        let entry: (String, Option<String>) = db
            .query_row(
                "SELECT o.state,o.document->>'$.preparation.state' FROM operations o
             WHERE o.run_id=?1 AND o.document->>'$.access.runtime.image'=?2",
                rusqlite::params![run, image],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(entry, ("planned".into(), None));
        assert_eq!(turns.load(Ordering::SeqCst), 2);
        assert_eq!(pulls.load(Ordering::SeqCst), 0);
        assert_eq!(starts.load(Ordering::SeqCst), 0);
        stop(&mut child).await;
        engine.abort();
        provider.abort();
        return;
    }
    let visible = tokio::time::timeout(WAIT, async {
        loop {
            let approvals = read_response(auth(
                reqwest::Method::GET,
                &format!("/api/agent/approvals?runId={run}"),
            ))
            .await;
            let operation = &approvals[0]["operation"];
            if operation["preparation"]["current"] == 4 {
                assert_eq!(approvals[0]["status"], "approved");
                assert_eq!(operation["preparation"]["state"], "pulling");
                assert_eq!(operation["preparation"]["total"], 12);
                let phase: String = db
                    .query_row(
                        "SELECT document->>'$.phase' FROM runs WHERE id=?1 AND state='running'",
                        [run],
                        |row| row.get(0),
                    )
                    .unwrap();
                assert_eq!(phase, "preparing-runtime");
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(30)).await;
        }
    })
    .await;
    if visible.is_err() {
        let preparation: (String, Option<String>) = db
            .query_row(
                "SELECT state,document->'$.preparation' FROM operations
             WHERE run_id=?1 AND document->>'$.access.runtime.image'=?2",
                rusqlite::params![run, image],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        panic!(
            "pull progress never became visible: Docker pulls={}, starts={}, stored preparation={preparation:?}",
            pulls.load(Ordering::SeqCst),
            starts.load(Ordering::SeqCst)
        );
    }
    if outcome == PullOutcome::Crash {
        child.kill().await.unwrap();
        let (mut restarted, _) = start_with_engine(&root, &socket).await;
        wait_for_run(&db, run, "waiting-approval").await;
        let renewed = renewed_preparation(&db, run, approval, "unknown");
        assert_eq!(renewed["access"]["revision"], 2);
        assert_eq!(pulls.load(Ordering::SeqCst), 1);
        assert_eq!(turns.load(Ordering::SeqCst), 2);
        stop(&mut restarted).await;
        engine.abort();
        provider.abort();
        return;
    }
    let decide = |approval: &Value, request_id: &str| {
        post(
            &format!(
                "/api/agent/approvals/{}/access-decision",
                approval["id"].as_str().unwrap()
            ),
            json!({"requestId":request_id,"expectedRevision":approval["access"]["revision"],
            "expectedDigest":approval["access"]["digest"],"decision":"once"}),
        )
    };
    end_pull.notify_one();
    if outcome == PullOutcome::Unknown {
        wait_for_run(&db, run, "waiting-approval").await;
        let next = renewed_preparation(&db, run, approval, "unknown");
        let duplicate = read_response(post(&path, decision)).await;
        assert_eq!(duplicate["status"], "revoked");
        read_response(decide(&next, "stdio-verify-missing")).await;
        tokio::time::timeout(WAIT, async {
            loop {
                let count: i64 = db.query_row(
                    "SELECT count(*) FROM approvals WHERE run_id=? AND state='pending' AND id<>?",
                    rusqlite::params![run, next["id"].as_str().unwrap()], |row| row.get(0),
                ).unwrap();
                if count == 1 {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(30)).await;
            }
        })
        .await
        .expect("verification did not request a new decision for the missing image");
        assert_eq!(pulls.load(Ordering::SeqCst), 1);
        assert_eq!(starts.load(Ordering::SeqCst), 0);
        let final_approval = renewed_preparation(&db, run, &next, "unknown");
        assert_eq!(final_approval["access"]["revision"], 3);
        installed.store(true, Ordering::SeqCst);
        read_response(decide(&final_approval, "stdio-verify-ready")).await;
    } else if outcome == PullOutcome::Failed {
        wait_for_run(&db, run, "waiting-approval").await;
        let next = renewed_preparation(&db, run, approval, "failed");
        assert_eq!(pulls.load(Ordering::SeqCst), 1);
        assert_eq!(starts.load(Ordering::SeqCst), 0);
        read_response(decide(&next, "stdio-retry-failed")).await;
        let retried = tokio::time::timeout(WAIT, async {
            while !installed.load(Ordering::SeqCst) {
                tokio::time::sleep(Duration::from_millis(30)).await;
            }
        })
        .await;
        if retried.is_err() {
            let preparation: Option<String> = db
                .query_row(
                    "SELECT document->'$.preparation' FROM operations
                     WHERE run_id=?1 AND document->>'$.access.runtime.image'=?2",
                    rusqlite::params![run, image],
                    |row| row.get(0),
                )
                .unwrap();
            panic!(
                "reapproved download never completed: Docker pulls={}, stored preparation={preparation:?}",
                pulls.load(Ordering::SeqCst)
            );
        }
    }
    wait_for_run(&db, run, "succeeded").await;
    let states: (String, String, String, String) = db
        .query_row(
            "SELECT o.state,l.state,b.state,o.document->>'$.preparation.state'
             FROM operations o JOIN resource_leases l ON l.operation_id=o.id
             JOIN execution_barriers b ON b.operation_id=o.id
             WHERE o.run_id=?1 AND o.document->>'$.access.runtime.image'=?2",
            rusqlite::params![run, image],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )
        .unwrap();
    assert_eq!(
        states,
        (
            "completed".into(),
            "released".into(),
            "confirmed".into(),
            "ready".into()
        )
    );
    assert_eq!(turns.load(Ordering::SeqCst), 3);
    assert_eq!(
        pulls.load(Ordering::SeqCst),
        if outcome == PullOutcome::Failed { 2 } else { 1 }
    );
    // The deployed panel is an ELF supervisor on Linux. On macOS the engine
    // stops at its executable check before contacting Docker for execution.
    assert_eq!(
        starts.load(Ordering::SeqCst),
        usize::from(cfg!(target_os = "linux"))
    );
    stop(&mut child).await;
    engine.abort();
    provider.abort();
}

fn renewed_preparation(db: &Connection, run: &str, old: &Value, state: &str) -> Value {
    let (raw, calls, barriers): (String, i64, i64) = db
        .query_row(
            "SELECT a.document,
            (SELECT count(*) FROM calls WHERE document->>'$.operationId'=a.operation_id),
            (SELECT count(*) FROM execution_barriers WHERE operation_id=a.operation_id)
         FROM approvals a WHERE a.run_id=?1 AND a.state='pending'",
            [run],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .unwrap();
    assert_eq!((calls, barriers), (0, 0));
    let new: Value = serde_json::from_str(&raw).unwrap();
    assert_eq!(new["operationId"], old["operationId"]);
    assert_ne!(new["id"], old["id"]);
    assert_ne!(new["access"]["digest"], old["access"]["digest"]);
    assert_eq!(new["operation"]["preparation"]["state"], state);
    assert!(new["operation"].get("authorization").is_none());
    assert_eq!(
        new["operation"]["modelRequestId"],
        old["operation"]["modelRequestId"]
    );
    new
}

fn assert_preparation_recorded(database: &Path, state: &str) {
    let db = Connection::open(database).unwrap();
    let confirmed: bool = db
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM operations o JOIN runs r ON r.id=o.run_id
         JOIN agent_record_outbox b ON b.owner_kind='session' AND b.owner_id=r.session_id
            AND b.fact_type='operations' AND b.fact_key=o.id AND b.document=o.document
         JOIN agent_record_watermarks w ON w.owner_kind=b.owner_kind AND w.owner_id=b.owner_id
            AND w.last_seq>=b.seq
         WHERE o.state=(CASE WHEN ?1='ready' THEN 'dispatched' ELSE 'planned' END)
           AND o.document->>'$.preparation.state'=?1)",
            [state],
            |row| row.get(0),
        )
        .unwrap();
    assert!(confirmed, "missing replicated {state} preparation");
}

pub(super) async fn read_response(request: reqwest::RequestBuilder) -> Value {
    let response = request.send().await.unwrap();
    let status = response.status();
    let body = response.text().await.unwrap();
    assert!(status.is_success(), "{status}: {body}");
    serde_json::from_str(&body).unwrap()
}
