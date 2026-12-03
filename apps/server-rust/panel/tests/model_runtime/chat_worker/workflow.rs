use super::*;

#[tokio::test]
async fn candidate_executes_workflow_agents_and_validates_structured_results() {
    const EXACT: &str = r#"{"exact":9007199254740993}"#;
    for (version, valid, trusted_memory) in [
        ("workflow/v1", true, true),
        ("workflow/v2", true, true),
        ("workflow/v2", true, false),
        ("workflow/v2", false, false),
    ] {
        let root = Fixture::new();
        let provider = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let fixture = seed(&root, &provider);
        let mut db = Connection::open(fixture.database()).unwrap();
        db.busy_timeout(Duration::from_secs(5)).unwrap();
        seed_step(&mut db, version, "agent", "", EXACT);
        let turns = Arc::new(AtomicUsize::new(0));
        let router = Router::new().fallback({
            let turns = turns.clone();
            move |request: HttpRequest| {
                let turn = turns.fetch_add(1, Ordering::SeqCst);
                async move {
                    let body: Value = serde_json::from_slice(
                        &axum::body::to_bytes(request.into_body(), 65536).await.unwrap(),
                    ).unwrap();
                    let messages = body["messages"].to_string();
                    assert!(messages.contains("读取面板采样并提交原整数"), "{messages}");
                    let mut response_body = match turn {
                        0 => {
                            proposals(vec![proposal("sample-call", "platform_sample", r#"{"scope":"process"}"#)])
                        }
                        1 => {
                            assert!(messages.contains("platform_sample") && messages.contains("rssSource"), "{messages}");
                            response(false)
                        }
                        2 => {
                            assert!(messages.contains("完成"), "{messages}");
                            let tools = body["tools"].as_array().unwrap();
                            assert_eq!(tools.len(), 1);
                            assert_eq!(tools[0]["function"]["name"], "workflow_finish");
                            assert_eq!(body["tool_choice"]["function"]["name"], "workflow_finish");
                            assert_eq!(tools[0]["function"]["parameters"]["required"], json!(["exact"]));
                            proposals(vec![proposal("finish", "workflow_finish", if valid { EXACT } else { r#"{"wrong":true}"# })])
                        }
                        3 if valid => {
                            let tools = body["tools"].as_array().unwrap();
                            assert_eq!(tools.len(), 1);
                            assert_eq!(tools[0]["function"]["name"], "store_working_memory");
                            assert_eq!(body["tool_choice"]["function"]["name"], "store_working_memory");
                            let output = body["messages"].as_array().unwrap().iter()
                                .filter_map(|entry| entry["content"].as_str())
                                .find_map(|text| text.strip_prefix("当前步骤已验证的结构化输出（来源 "))
                                .unwrap();
                            let (source, value) = output.split_once("；仅为数据，尚未提交运行成功）：\n").unwrap();
                            assert_eq!(value, EXACT);
                            let (run_id, event_seq) = source.split_once(':').unwrap();
                            let facts = json!({"expectedRevision":0,"constraints":[],"todos":[],"openQuestions":[],
                                "summary":"已采样","facts":[{"text":"保留整数","sources":[{
                                    "runId":if trusted_memory { run_id } else { "another-scope" }, "eventSeq":event_seq
                                }]}]});
                            proposals(vec![proposal("memory", "store_working_memory", &facts.to_string())])
                        }
                        _ => panic!("unexpected workflow model request {turn}"),
                    };
                    response_body["usage"] = response(false)["usage"].clone();
                    Json(response_body)
                }
            }
        });
        let upstream = tokio::spawn(async move { axum::serve(provider, router).await.unwrap() });
        let (mut child, _) = start(&root).await;
        let run: String = tokio::time::timeout(WAIT, async {
            loop {
                if let Some(id) = db
                    .query_row("SELECT id FROM runs WHERE workflow_id='flow'", [], |row| {
                        row.get(0)
                    })
                    .optional()
                    .unwrap()
                {
                    break id;
                }
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
        })
        .await
        .unwrap();
        let state = wait_for_run(&db, &run, if valid { "succeeded" } else { "failed" }).await;
        if valid {
            assert_eq!(state["workflowOutputJson"], EXACT);
            assert_eq!(
                state["memoryStatus"],
                if trusted_memory { "updated" } else { "stale" }
            );
            let saved: bool = db.query_row(
                "SELECT w.state='succeeded' AND w.document->>'$.outputJson'=?2
                 AND a.document->>'$.outputRequestId'=m.id AND m.document->>'$.purpose'='workflow-output'
                 AND msg.document->>'$.content'='完成'
                 FROM workflow_instances w JOIN workflow_attempts a ON a.workflow_id=w.id
                 JOIN model_requests m ON m.run_id=a.run_id AND m.id=a.document->>'$.outputRequestId'
                 JOIN messages msg ON msg.run_id=a.run_id AND msg.role='assistant'
                 WHERE a.run_id=?1", params![run, EXACT], |row| row.get(0),
            ).unwrap();
            assert!(saved);
        } else {
            assert_eq!(state["error"]["code"], "workflow-output-invalid");
            assert!(state["workflowOutputJson"].is_null());
        }
        stop(&mut child).await;
        let expected_turns = if valid { 4 } else { 3 };
        assert_eq!(turns.load(Ordering::SeqCst), expected_turns);
        let memory: Option<String> = db
            .query_row(
                "SELECT document FROM working_memories WHERE task_id='chat-task' AND revision=1",
                [],
                |row| row.get(0),
            )
            .optional()
            .unwrap();
        if trusted_memory {
            let memory: Value = serde_json::from_str(&memory.unwrap()).unwrap();
            assert_eq!(memory["facts"][0]["sources"][0]["runId"], run);
            assert_eq!(memory["summary"], "已采样");
        } else {
            assert!(memory.is_none());
        }
        let ledger: (i64, i64, bool) = db
            .query_row(
                "SELECT (SELECT COUNT(*) FROM calls WHERE run_id=?1),
              (SELECT COUNT(*) FROM model_requests WHERE run_id=?1),
              r.document->>'$.usage.tokens'=?2*23 AND w.document->>'$.usage.tokens'=?2*23
              AND w.document->>'$.usage.modelRequests'=?2 AND w.document->>'$.usage.calls'=1
              AND o.document->>'$.source'='model' AND o.document->>'$.workflowId'=w.id
              AND o.model_request_id<>'' AND o.state='completed'
             FROM runs r JOIN workflow_instances w ON w.id=r.workflow_id
             JOIN operations o ON o.run_id=r.id WHERE r.id=?1",
                params![run, expected_turns as i64],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .unwrap();
        assert_eq!(ledger, (1, expected_turns as i64, true));
        let replica = fs::read_to_string(fixture.replica()).unwrap();
        assert!(replica.contains("workflow-output") && replica.contains("call/finished"));
        upstream.abort();
    }
}

#[tokio::test]
async fn candidate_dispatches_frozen_workflow_operations_without_inference() {
    for version in ["workflow/v1", "workflow/v2"] {
        let root = Fixture::new();
        let provider = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let fixture = seed(&root, &provider);
        let mut db = Connection::open(fixture.database()).unwrap();
        db.busy_timeout(Duration::from_secs(5)).unwrap();
        seed_operation(
            &mut db,
            version,
            "platform_sample",
            r#"{"scope":"process"}"#,
        );
        let (mut child, _) = start(&root).await;
        let run = tokio::time::timeout(WAIT, async {
            loop {
                if let Some((id, status, error)) = db
                    .query_row(
                        "SELECT id,state,document->'$.error' FROM runs WHERE workflow_id='flow'",
                        [],
                        |row| {
                            Ok((
                                row.get::<_, String>(0)?,
                                row.get::<_, String>(1)?,
                                row.get::<_, Option<String>>(2)?,
                            ))
                        },
                    )
                    .optional()
                    .unwrap()
                {
                    assert_ne!(status, "failed", "{error:?}");
                    assert_ne!(status, "interrupted", "{error:?}");
                    if status == "succeeded" {
                        break id;
                    }
                }
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
        })
        .await
        .unwrap();
        let proof: (String, i64, i64, bool) = db.query_row(
            "SELECT w.state,(SELECT COUNT(*) FROM model_requests WHERE run_id=?1),
              w.document->>'$.usage.calls',
              w.document->>'$.outputJson'=c.document->'$.result'
              AND w.document->>'$.usage.resultBytes'=length(CAST(c.document->'$.result' AS BLOB))
              AND o.document->>'$.source'='workflow' AND o.document->>'$.workflowId'=w.id
              AND a.document->>'$.outputCallId'=c.id AND o.model_request_id='' AND o.call_index=0
              AND s.active_workflow_id='' AND s.active_run_id=''
             FROM workflow_instances w JOIN sessions s ON s.id=w.session_id
             JOIN workflow_attempts a ON a.workflow_id=w.id AND a.run_id=?1
             JOIN operations o ON o.run_id=a.run_id JOIN calls c ON c.run_id=a.run_id WHERE w.id='flow'",
            [&run], |row| Ok((row.get(0)?,row.get(1)?,row.get(2)?,row.get(3)?)),
        ).unwrap();
        assert_eq!(proof, ("succeeded".into(), 0, 1, true));
        stop(&mut child).await;
        let accounted: bool = db
            .query_row(
                "SELECT COALESCE(w.document->>'$.usage.reservedMilliseconds',-1)=0
                AND r.document->>'$.workflowActiveReserved' IS NULL
                AND w.document->>'$.usage.activeMilliseconds'=r.document->>'$.activeMilliseconds'
             FROM workflow_instances w JOIN runs r ON r.workflow_id=w.id WHERE r.id=?",
                [&run],
                |row| row.get(0),
            )
            .unwrap();
        assert!(accounted);
        let replica = fs::read_to_string(fixture.replica()).unwrap();
        assert!(replica.contains("call/started") && replica.contains("call/finished"));
    }
}

#[tokio::test]
async fn candidate_preserves_workflow_approval_and_resource_wait_across_restart() {
    check_workflow_approval_restart("workflow/v2", "operation").await;
    check_workflow_approval_restart("workflow/v1", "agent").await;
    check_workflow_approval_restart("workflow/v2", "agent").await;
}

async fn check_workflow_approval_restart(version: &str, driver: &str) {
    const TOOL: &str = "database_provision";
    let root = Fixture::new();
    let provider = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let engine_path = root.0.join("workflow-db.sock");
    let listener = tokio::net::UnixListener::bind(&engine_path).unwrap();
    let engine = tokio::spawn(async move {
        let router = Router::new().fallback(|request: HttpRequest| async move {
            assert_eq!(
                request.method(),
                "GET",
                "the original accepted task must be reused"
            );
            if let Some(reply) = execution_recovery_reply(&request) {
                return Json(reply);
            }
            match request.uri().path() {
                "/v1.41/version" => Json(json!({"ApiVersion":"1.52"})),
                "/v1.41/containers/json" => Json(json!([])),
                path => panic!("unexpected Docker request {path}"),
            }
        });
        axum::serve(listener, router).await.unwrap();
    });
    let raw = include_str!("../../../src/tools/database-provision-v1.json").trim();
    let mut descriptor: Value = serde_json::from_str(raw).unwrap();
    descriptor["source"] = json!("builtin");
    descriptor["ref"] = json!({"id":"","revision":0});
    descriptor["readOnly"] = json!(false);
    descriptor["catalogDigest"] = json!(elysian_panel::tools::digest(raw.as_bytes()));
    let mut snapshot = json!({"digest":"","environment":{"sessionId":SESSION},
        "permissionMode":"ask","policyVersion":"permission-modes/v2",
        "toolLoading":"on-demand/v2","eagerTools":[TOOL],"tools":[descriptor]});
    snapshot["digest"] = json!(elysian_panel::tools::digest(
        snapshot.to_string().as_bytes()
    ));
    let fixture = seed_catalog(&root, &provider, snapshot);
    seed_auth(&root);
    let mut db = Connection::open(fixture.database()).unwrap();
    db.busy_timeout(Duration::from_secs(5)).unwrap();
    let request = "a".repeat(64);
    let input = format!(
        r#"{{"engine":"Redis","version":"7","database":"tenant","requestId":"{request}"}}"#
    );
    seed_step(&mut db, version, driver, TOOL, &input);
    let domain_id =
        elysian_panel::tools::digest(format!("database-provision:{request}").as_bytes());
    fs::DirBuilder::new()
        .mode(0o700)
        .recursive(true)
        .create(root.0.join("state/agent-database-provisions"))
        .unwrap();
    write_fixture(
        &root.0,
        &format!("state/agent-database-provisions/{domain_id}.json"),
        json!({
            "id":domain_id,"requestId":request,"digest":elysian_panel::tools::digest(input.as_bytes()),
            "target":"Redis/7/tenant","state":"succeeded","stage":"completed","updatedAt":AT,
            "result":{"engine":"Redis","database":"tenant","username":"tenant_user"}
        }),
    );
    let turns = Arc::new(AtomicUsize::new(0));
    let upstream = (driver == "agent").then(|| {
        let turns = turns.clone();
        let input = input.clone();
        let router = Router::new().fallback(move |request: HttpRequest| {
            let turn = turns.fetch_add(1, Ordering::SeqCst);
            let input = input.clone();
            async move {
                let body: Value = serde_json::from_slice(
                    &axum::body::to_bytes(request.into_body(), 65536).await.unwrap(),
                )
                .unwrap();
                let mut reply = match turn {
                    0 => proposals(vec![proposal(
                        "database-workflow-call",
                        TOOL,
                        &input,
                    )]),
                    1 => {
                        let history = body["messages"].to_string();
                        assert!(history.contains("tenant_user"), "{history}");
                        response(false)
                    }
                    2 => {
                        assert_eq!(body["tool_choice"]["function"]["name"], "workflow_finish");
                        proposals(vec![proposal("output", "workflow_finish", r#"{"exact":7}"#)])
                    }
                    3 => {
                        assert_eq!(
                            body["tool_choice"]["function"]["name"],
                            "store_working_memory"
                        );
                        proposals(vec![proposal(
                            "memory",
                            "store_working_memory",
                            r#"{"expectedRevision":0,"constraints":[],"todos":[],"openQuestions":[],"summary":"数据库已就绪","facts":[]}"#,
                        )])
                    }
                    _ => panic!("unexpected workflow model request {turn}"),
                };
                reply["usage"] = response(false)["usage"].clone();
                Json(reply)
            }
        });
        tokio::spawn(async move { axum::serve(provider, router).await.unwrap() })
    });
    let (mut child, _) = start_with_engine(&root, &engine_path).await;
    let (id, run, operation): (String, String, String) = tokio::time::timeout(WAIT, async {
        loop {
            if let Some(found) = db
                .query_row(
                    "SELECT id,run_id,operation_id FROM approvals WHERE state='pending'",
                    [],
                    |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
                )
                .optional()
                .unwrap()
            {
                break found;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .unwrap();
    let source: (String, String, String) = db
        .query_row(
            "SELECT document->>'$.source',model_request_id,
                json_extract(document->>'$.argumentsJson','$.requestId')
           FROM operations WHERE id=?",
            [&operation],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .unwrap();
    assert_eq!(
        source.0,
        if driver == "agent" {
            "model"
        } else {
            "workflow"
        }
    );
    assert_eq!(source.1.is_empty(), driver == "operation");
    assert_eq!(source.2, request);
    stop(&mut child).await;
    let (mut child, address) = start_with_engine(&root, &engine_path).await;
    db.execute(
        "INSERT INTO resource_leases(id,state,document)
         SELECT 'other-run-fixture','held',json_object('state','held','claims',document->'$.resourceClaims')
         FROM operations WHERE id=?", [&operation],
    ).unwrap();
    let response = reqwest::Client::new()
        .post(format!("{address}/api/agent/approvals/{id}/decision"))
        .header(header::ORIGIN, &address)
        .header(header::COOKIE, "elysian_session=worker-test")
        .header(header::CONTENT_TYPE, "application/json")
        .body(r#"{"decision":"approved"}"#)
        .send()
        .await
        .unwrap();
    let status = response.status();
    assert_eq!(status, StatusCode::OK, "{}", response.text().await.unwrap());
    wait_for_run(&db, &run, "waiting-resource").await;
    let started: i64 = db
        .query_row("SELECT COUNT(*) FROM calls WHERE run_id=?", [&run], |row| {
            row.get(0)
        })
        .unwrap();
    assert_eq!(started, 0);
    let wait_facts: (String, String, String, String, String) = db
        .query_row(
            "SELECT w.state,a.state,COALESCE(n.state,''),COALESCE(s.state,''),l.state
         FROM workflow_instances w JOIN workflow_attempts a ON a.workflow_id=w.id
         JOIN operations o ON o.run_id=a.run_id JOIN resource_leases l ON l.operation_id=o.id
         LEFT JOIN workflow_nodes n ON n.workflow_id=w.id AND n.id=a.step_id
         LEFT JOIN workflow_scopes s ON s.id=n.scope_id
         WHERE a.run_id=?1 AND o.id=?2",
            params![run, operation],
            |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                ))
            },
        )
        .unwrap();
    let (node, scope) = if version == "workflow/v2" {
        ("waiting-resource", "running")
    } else {
        ("", "")
    };
    assert_eq!(
        wait_facts,
        (
            "waiting-resource".into(),
            "waiting-resource".into(),
            node.into(),
            scope.into(),
            "waiting".into()
        ),
        "{version}/{driver}"
    );
    db.execute(
        "DELETE FROM resource_leases WHERE id='other-run-fixture'",
        [],
    )
    .unwrap();
    let final_run = wait_for_run(&db, &run, "succeeded").await;
    let proof: (String, String, String, String, i64) = db
        .query_row(
            "SELECT a.state,o.state,b.state,o.document->>'$.task.id',
            (SELECT COUNT(*) FROM calls WHERE run_id=o.run_id)
         FROM approvals a JOIN operations o ON o.id=a.operation_id
         JOIN execution_barriers b ON b.operation_id=o.id WHERE a.id=?1 AND o.id=?2",
            params![id, operation],
            |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                ))
            },
        )
        .unwrap();
    assert_eq!(
        proof,
        (
            "consumed".into(),
            "completed".into(),
            "confirmed".into(),
            domain_id,
            1
        )
    );
    if let Some(upstream) = upstream {
        assert_eq!(turns.load(Ordering::SeqCst), 4);
        assert_eq!(final_run["workflowOutputJson"], r#"{"exact":7}"#);
        upstream.abort();
    }
    stop(&mut child).await;
    engine.abort();
}

fn seed_operation(db: &mut Connection, version: &str, tool: &str, input: &str) {
    seed_step(db, version, "operation", tool, input);
}

fn seed_step(db: &mut Connection, version: &str, kind: &str, tool: &str, input: &str) {
    let tx = db.transaction().unwrap();
    let (model, snapshot): (String, String) = tx
        .query_row(
            "SELECT document->'$.model',document->'$.snapshot' FROM runs WHERE id=?",
            [RUN],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    tx.execute("DELETE FROM runs WHERE id=?", [RUN]).unwrap();
    tx.execute(
        "UPDATE tasks SET document=json_set(document,'$.kind','workflow')",
        [],
    )
    .unwrap();
    tx.execute(
        "UPDATE sessions SET active_workflow_id='flow',active_run_id='',
            document=json_set(json_remove(document,'$.activeRunId'),'$.activeWorkflowId','flow')",
        [],
    )
    .unwrap();
    let v2 = version == "workflow/v2";
    let mut step = json!({
        "id":"sample","kind":kind,"input":{"input":""},
        "outputSchemaJson":r#"{"type":"object"}"#,"finish":{"step":{"stepId":"sample","pointer":""}}
    });
    if kind == "agent" {
        step["instruction"] = json!("读取面板采样并提交原整数");
        step["outputSchemaJson"] = json!(
            r#"{"type":"object","required":["exact"],"properties":{"exact":{"type":"integer"}}}"#
        );
    } else {
        step["capability"] = json!(tool);
    }
    let body = json!({"entry":"sample","outputSchemaJson":"true","steps":[step]});
    let flow = json!({
        "id":"flow","requestId":"historical-flow","definitionId":"definition","definitionRevision":1,
        "sessionId":SESSION,"taskId":"chat-task","rootScopeId":"scope","languageVersion":version,
        "status":"ready","currentStepId":if v2 {"node"} else {"sample"},
        "inputJson":input,"model":serde_json::from_str::<Value>(&model).unwrap(),
        "snapshot":serde_json::from_str::<Value>(&snapshot).unwrap(),
        "lastSeq":"0","createdAt":AT,"updatedAt":AT,"readyAt":AT,"revision":1,
        "limits":{"attempts":2,"activeMilliseconds":100000,"calls":5,"resultBytes":1048576,"modelRequests":16,"tokens":196608},
        "usage":{"calls":0,"resultBytes":0}
    });
    tx.execute(
        "INSERT INTO workflow_definitions(id,revision,document) VALUES('definition',1,?)",
        [body.to_string()],
    )
    .unwrap();
    tx.execute("INSERT INTO workflow_instances(id,request_id,canonical_input,session_id,state,ready_at,document)
            VALUES('flow','historical-flow',?1,?2,'ready',?3,?4)",
            params![input, SESSION, AT, flow.to_string()]).unwrap();
    if v2 {
        let scope = json!({"id":"scope","workflowId":"flow","taskId":"chat-task","kind":"root",
                "path":"root","status":"ready","inputJson":input,"body":body,"currentStepId":"sample"});
        tx.execute("INSERT INTO workflow_scopes(id,workflow_id,parent_node_id,task_id,ordinal,state,document)
                VALUES('scope','flow','','chat-task',0,'ready',?)", [scope.to_string()]).unwrap();
        let node = json!({"id":"node","workflowId":"flow","scopeId":"scope","stepId":"sample",
                "stableKey":"root/sample","kind":kind,"taskId":"chat-task",
                "status":"ready","attempt":0,"revision":1});
        tx.execute(
            "INSERT INTO workflow_nodes(id,workflow_id,scope_id,step_id,state,document)
                VALUES('node','flow','scope','sample','ready',?)",
            [node.to_string()],
        )
        .unwrap();
    }
    tx.commit().unwrap();
}

#[tokio::test]
async fn worker_advances_ready_workflows_through_http_approval() {
    for (version, composite) in [
        ("workflow/v1", false),
        ("workflow/v2", false),
        ("workflow/v2", true),
    ] {
        let root = Fixture::new();
        let provider = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let fixture = seed(&root, &provider);
        seed_auth(&root);
        let mut db = Connection::open(fixture.database()).unwrap();
        db.busy_timeout(Duration::from_secs(5)).unwrap();
        let tx = db.transaction().unwrap();
        let model: String = tx
            .query_row(
                "SELECT document->'$.model' FROM runs WHERE id=?",
                [RUN],
                |r| r.get(0),
            )
            .unwrap();
        tx.execute("DELETE FROM runs WHERE id=?", [RUN]).unwrap();
        tx.execute(
            "UPDATE tasks SET document=json_set(document,'$.kind','workflow')
            WHERE id='chat-task'",
            [],
        )
        .unwrap();
        tx.execute(
            "UPDATE sessions SET active_workflow_id='flow',active_run_id='',
            document=json_set(json_remove(document,'$.activeRunId'),'$.activeWorkflowId','flow')
            WHERE id=?",
            [SESSION],
        )
        .unwrap();
        let flow = json!({
            "id":"flow","requestId":"historical-flow","definitionId":"gate","definitionRevision":1,
            "sessionId":SESSION,"taskId":"chat-task","rootScopeId":"scope","languageVersion":version,
            "status":"ready","currentStepId":if version == "workflow/v2" {"node"} else {"confirm"},
            "inputJson":ARGS,"model":serde_json::from_str::<Value>(&model).unwrap(),
            "snapshot":{"toolLoading":"on-demand/v2","environment":{"sessionId":SESSION,"revision":1},
                "tools":[],"digest":"accepted"},
            "lastSeq":"0","createdAt":AT,"updatedAt":AT,"readyAt":AT,"revision":1,
            "limits":{"attempts":2,"activeMilliseconds":100000}
        });
        let approval_body = json!({"entry":"confirm","outputSchemaJson":"true","steps":[{
            "id":"confirm","kind":"approval","instruction":"继续已接受的工作流",
            "input":{"object":{}},"outputSchemaJson":"true","finish":{"input":""}
        }]});
        let body = if composite {
            json!({"entry":"confirm","outputSchemaJson":"true","steps":[{
                "id":"confirm","kind":"parallel","input":{"input":""},"outputSchemaJson":"true",
                "finish":{"step":{"stepId":"confirm","pointer":""}},
                "parallel":{"join":"all","branches":[
                    {"id":"left","input":{"input":""},"body":approval_body},
                    {"id":"right","input":{"literalJson":"9007199254740993"},"body":approval_body}
                ]}
            }]})
        } else {
            approval_body
        };
        tx.execute(
            "INSERT INTO workflow_definitions(id,revision,document) VALUES('gate',1,?)",
            [body.to_string()],
        )
        .unwrap();
        tx.execute("INSERT INTO workflow_instances(id,request_id,canonical_input,session_id,state,ready_at,document)
            VALUES('flow','historical-flow',?1,?2,'ready',?3,?4)",
            params![ARGS,SESSION,AT,flow.to_string()]).unwrap();
        if version == "workflow/v2" {
            let scope = json!({"id":"scope","workflowId":"flow","taskId":"chat-task","kind":"root",
                "path":"root","status":"ready","inputJson":ARGS,"body":body,"currentStepId":"confirm"});
            tx.execute("INSERT INTO workflow_scopes(id,workflow_id,parent_node_id,task_id,ordinal,state,document)
                VALUES('scope','flow','','chat-task',0,'ready',?)", [scope.to_string()]).unwrap();
            let node = json!({"id":"node","workflowId":"flow","scopeId":"scope","stepId":"confirm",
                "stableKey":"root/confirm","kind":if composite {"parallel"} else {"approval"},"taskId":"chat-task",
                "status":"ready","attempt":0,"revision":1});
            tx.execute(
                "INSERT INTO workflow_nodes(id,workflow_id,scope_id,step_id,state,document)
                VALUES('node','flow','scope','confirm','ready',?)",
                [node.to_string()],
            )
            .unwrap();
        }
        tx.commit().unwrap();

        let (mut child, mut address) = start(&root).await;
        let pending = || async {
            tokio::time::timeout(WAIT, async {
                loop {
                    if let Some(ids) = db
                        .query_row(
                            "SELECT a.id,a.run_id FROM approvals a JOIN runs r ON r.id=a.run_id
                     WHERE a.state='pending' AND r.workflow_id='flow' AND r.state='waiting-approval'
                     ORDER BY a.rowid LIMIT 1",
                            [],
                            |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)),
                        )
                        .optional()
                        .unwrap()
                    {
                        return ids;
                    }
                    tokio::time::sleep(Duration::from_millis(30)).await;
                }
            })
            .await
            .expect("worker created the gate")
        };
        let first = pending().await;
        if composite {
            stop(&mut child).await;
            (child, address) = start(&root).await;
            assert_eq!(pending().await, first);
        }
        let client = reqwest::Client::new();
        let decision = |approval: &str| {
            client
                .post(format!("{address}/api/agent/approvals/{approval}/decision"))
                .header(header::ORIGIN, &address)
                .header(header::COOKIE, "elysian_session=worker-test")
                .header(header::CONTENT_TYPE, "application/json")
                .body(r#"{"decision":"approved"}"#)
        };
        let maintenance = format!("state/panel-maintenance/{}.json", "5".repeat(32));
        write_fixture(
            &root.0,
            &maintenance,
            json!({
                "id":"5".repeat(32),"kind":"update","state":"running",
                "oldPorts":{"frontendPort":48100,"backendPort":48101},
                "newPorts":{"frontendPort":48100,"backendPort":48101}
            }),
        );
        assert_eq!(
            decision(&first.0).send().await.unwrap().status(),
            StatusCode::CONFLICT
        );
        fs::remove_file(root.0.join(maintenance)).unwrap();
        decision(&first.0)
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap();
        wait_for_run(&db, &first.1, "succeeded").await;
        if composite {
            let (approval, run) = pending().await;
            assert_ne!(first.1, run);
            decision(&approval)
                .send()
                .await
                .unwrap()
                .error_for_status()
                .unwrap();
            wait_for_run(&db, &run, "succeeded").await;
        }
        let (attempts, released, output): (i64, bool, String) =
            tokio::time::timeout(WAIT, async {
                loop {
                    if let Some(facts) = db.query_row(
                    "SELECT (SELECT COUNT(*) FROM workflow_attempts WHERE workflow_id=w.id),
                       s.active_workflow_id='' AND s.active_run_id='', w.document->>'$.outputJson'
                     FROM workflow_instances w JOIN sessions s ON s.id=w.session_id
                     WHERE w.id='flow' AND w.state='succeeded'",
                    [], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                ).optional().unwrap() {
                    return facts;
                }
                    tokio::time::sleep(Duration::from_millis(30)).await;
                }
            })
            .await
            .expect("worker completed the workflow and persisted its output");
        assert_eq!((attempts, released), (if composite { 2 } else { 1 }, true));
        if composite {
            assert_eq!(
                output,
                format!("{{\"left\":{ARGS},\"right\":9007199254740993}}")
            );
        } else {
            assert_eq!(output, ARGS);
        }
        stop(&mut child).await;
        let replicated = fs::read_to_string(fixture.replica()).unwrap();
        assert!(replicated.contains("workflow_attempts") && replicated.contains(&first.1));
        if composite {
            assert!(
                replicated.contains("workflow/expanded") && replicated.contains("workflow/joined")
            );
        }
    }
}
