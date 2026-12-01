use super::{Fixture, call, get, post};
use axum::http::{StatusCode, header};
use elysian_agent_worker::process::Options;
use elysian_panel::{
    docker::{Docker, Mode, Policy},
    harness::{
        batch::pool::BatchPool,
        model::Store,
        sessionstore::{ReadView, SessionStore, sqlite::SqliteStore},
    },
    http::Entry,
    startup::DockerBatchTools,
};
use serde_json::{Value, json, value::to_raw_value};
use std::{sync::Arc, time::Duration};

#[tokio::test]
async fn chat_routes_accept_retry_continue_and_cancel_without_losing_evidence() {
    const COOKIE: &str = "elysian_session=web-id";
    let fixture = Fixture::new();
    let path = fixture.0.join("data/harness.sqlite");
    let store = Arc::new(SqliteStore::open(&path).unwrap());
    let models = Store::open(&fixture.0.join("config/agent/models.json")).unwrap();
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
        store.clone(),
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
    let panel = fixture
        .signed_panel()
        .with_model_profiles(models)
        .with_agent(pool.service());
    let without_resolver = panel.router(Entry::Public);
    let router = panel
        .with_chat_snapshot(Arc::new(|session, _, _, _| {
            Ok(to_raw_value(&json!({
                "recoveryPolicy":"evidence-recovery/v2",
                "environment":{"sessionId":session.id},
                "digest":"fixture-frozen-catalog",
            }))
            .unwrap())
        }))
        .router(Entry::Public);
    let payload = |body: &[u8]| serde_json::from_slice::<Value>(body).unwrap();
    let (status, _, body) = call(&router, post("/api/agent/model-profiles", json!({
        "provider":"openai-compatible","apiFormat":"responses","baseUrl":"https://models.example/v1",
        "model":"fixture","contextTokens":8192,"outputTokens":1024,"active":true,"credential":"fixture-key",
        "capabilities":{"text":true,"tools":true,"source":"fixture"}
    }), COOKIE)).await;
    assert_eq!(status, StatusCode::CREATED);
    let profile = payload(&body);
    let (status, _, body) = call(
        &router,
        post(
            "/api/agent/sessions",
            json!({"title":"fixture","modelProfileId":profile["id"],"modelRevision":1}),
            COOKIE,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    let session = payload(&body);
    let id = session["id"].as_str().unwrap();
    let tasks = format!("/api/agent/sessions/{id}/tasks");
    let input = json!({"requestId":"chat-first","content":"第一轮"});
    let (status, _, body) = call(&without_resolver, post(&tasks, input.clone(), COOKIE)).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(payload(&body)["code"], "tools-unavailable");
    assert_eq!(store.queued_count().unwrap(), 0);
    let (status, _, body) = call(
        &router,
        post(&tasks, json!({
            "requestId":"chat-first","content":"第一轮","attachments":[{"id":"file","unknown":true}],
        }), COOKIE),
    ).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(payload(&body)["code"], "invalid-request");

    let (status, headers, body) = call(&router, post(&tasks, input.clone(), COOKIE)).await;
    assert_eq!(
        status,
        StatusCode::ACCEPTED,
        "{}",
        String::from_utf8_lossy(&body)
    );
    let first = payload(&body);
    let first_url = headers[header::LOCATION].to_str().unwrap();
    assert_eq!(headers["x-agent-run-number"], "1");
    assert_eq!(first["status"], "queued");
    assert!(first.get("task").is_none());
    assert_eq!(
        call(&without_resolver, post(&tasks, input.clone(), COOKIE))
            .await
            .0,
        StatusCode::OK
    );
    let (status, _, body) = call(
        &router,
        post(
            &tasks,
            json!({"requestId":"chat-first","content":"changed"}),
            COOKIE,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(payload(&body)["code"], "request-conflict");
    let follow_url = format!(
        "/api/agent/tasks/{}/runs",
        first["taskId"].as_str().unwrap()
    );
    let follow = json!({"requestId":"chat-second","content":"第二轮"});
    let (status, _, body) = call(&router, post(&follow_url, follow.clone(), COOKIE)).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(payload(&body)["code"], "session-busy");

    let cancel_path = format!("{first_url}/cancel");
    for _ in 0..2 {
        let (status, _, body) = call(&router, post(&cancel_path, json!({}), COOKIE)).await;
        assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
        let cancelled = payload(&body);
        assert_eq!(cancelled["status"], "cancelled");
        assert_eq!(cancelled["report"]["reason"], "用户已停止本轮任务");
    }
    let history = store.session_messages(id, 0, 20).unwrap();
    assert_eq!(history.items.len(), 2);
    let assistant = payload(history.items[1].get().as_bytes());
    assert_eq!(assistant["role"], "assistant");
    assert_eq!(assistant["origin"], "runtime");
    assert_eq!(assistant["runStatus"], "cancelled");
    assert!(store.session(id).unwrap().unwrap().active_run_id.is_empty());
    let (status, headers, body) = call(&router, post(&follow_url, follow, COOKIE)).await;
    assert_eq!(
        status,
        StatusCode::ACCEPTED,
        "{}",
        String::from_utf8_lossy(&body)
    );
    assert_eq!(headers["x-agent-run-number"], "2");
    let second = payload(&body);
    assert_eq!(second["taskId"], first["taskId"]);
    assert_eq!(
        store.session(id).unwrap().unwrap().active_run_id,
        second["id"]
    );

    let first_id = first["id"].as_str().unwrap();
    let (_, _, body) = call(&router, get(&format!("{first_url}/events"), COOKIE)).await;
    let events = payload(&body);
    let kinds: Vec<_> = events["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|event| event["type"].as_str().unwrap())
        .collect();
    assert_eq!(
        kinds,
        ["run/queued", "run/cancel-requested", "run/cancelled"]
    );
    let second_id = second["id"].as_str().unwrap();
    let db = waiting_run(&path, second_id);
    let (status, _, body) = call(
        &router,
        post(
            &format!("/api/agent/runs/{second_id}/cancel"),
            json!({}),
            COOKIE,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
    assert_eq!(payload(&body)["status"], "cancelled");
    let states: (String, String, String, String, String, String) = db
        .query_row(
            "SELECT (SELECT state FROM user_inputs WHERE id='question'),
                (SELECT state FROM calls WHERE id='question-call'),
                (SELECT state FROM approvals WHERE id='review'),
                (SELECT state FROM resource_leases WHERE id='wait'),
                (SELECT state FROM resource_leases WHERE id='unconfirmed'),
                (SELECT state FROM execution_barriers WHERE id='barrier')",
            [],
            |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                    row.get(5)?,
                ))
            },
        )
        .unwrap();
    assert_eq!(
        states,
        (
            "cancelled".into(),
            "cancelled".into(),
            "revoked".into(),
            "released".into(),
            "unknown".into(),
            "unknown".into(),
        )
    );
    assert!(store.session(id).unwrap().unwrap().active_run_id.is_empty());

    let (status, _, body) = call(
        &router,
        post(
            &tasks,
            json!({"requestId":"chat-third","content":"请先确认"}),
            COOKIE,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED);
    let third = payload(&body);
    let third_id = third["id"].as_str().unwrap();
    let question = json!([{"id":"choice","header":"确认","question":"继续吗？","options":[
        {"id":"yes","label":"继续","description":""}
    ]}])
    .to_string();
    db.execute(
        "UPDATE runs SET state='waiting-input',document=json_set(document,'$.status','waiting-input') WHERE id=?",
        [third_id],
    ).unwrap();
    db.execute(
        "INSERT INTO calls(id,run_id,step_index,state,document) VALUES
         ('answer-call',?1,0,'waiting-input',json_object('id','answer-call','runId',?1,
            'status','waiting-input','tool','request_user_input','reservedResultBytes',262144))",
        [third_id],
    )
    .unwrap();
    db.execute(
        "INSERT INTO user_inputs(id,run_id,model_request_id,model_call_id,state,document) VALUES
         ('answer-question',?1,'answer-reply','answer-model-call','pending',json_object('id','answer-question',
            'runId',?1,'callId','answer-call','status','pending','modelRequestId','answer-reply','questions',json(?2)))",
        [third_id, &question],
    ).unwrap();
    let answer_url = format!("/api/agent/runs/{third_id}/user-inputs/answer-question/answer");
    let answer =
        |option: &str| json!({"requestId":"chat-answer","answers":{"choice":{"optionId":option}}});
    let (status, _, body) = call(&router, post(&answer_url, answer("invalid"), COOKIE)).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(payload(&body)["code"], "invalid-user-input-answer");
    let failed_call: String = db
        .query_row(
            "SELECT state FROM calls WHERE id='answer-call'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(failed_call, "waiting-input");
    for _ in 0..2 {
        let (status, _, body) = call(&router, post(&answer_url, answer("yes"), COOKIE)).await;
        assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
        let result = payload(&body);
        assert_eq!(result["userInput"]["answerRequestId"], "chat-answer");
        assert_eq!(result["userInput"]["status"], "answered");
        assert_eq!(result["run"]["status"], "queued");
        assert_eq!(
            result["run"]["resume"],
            json!({"responseId":"answer-reply","callIndex":1})
        );
        assert_eq!(result["run"]["lastSeq"], "2");
    }
    let (status, _, body) = call(&router, post(&answer_url, answer("invalid"), COOKIE)).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(payload(&body)["code"], "user-input-conflict");
    let stored_call: String = db
        .query_row(
            "SELECT document FROM calls WHERE id='answer-call'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    let call_fact = payload(stored_call.as_bytes());
    assert_eq!(call_fact["status"], "succeeded");
    assert!(call_fact.get("reservedResultBytes").is_none());
    assert_eq!(call_fact["result"]["answers"]["choice"]["optionId"], "yes");
    let model_fact = payload(call_fact["modelContent"].as_str().unwrap().as_bytes());
    assert_eq!(model_fact["result"], call_fact["result"]);

    let receipt = store.committed_watermark().unwrap();
    store
        .await_replicated(receipt, &tokio_util::sync::CancellationToken::new())
        .await
        .unwrap();
    assert!(store.run(first_id).unwrap().is_some());
    pool.close().await.unwrap();
}

fn waiting_run(path: &std::path::Path, run: &str) -> rusqlite::Connection {
    let mut db = rusqlite::Connection::open(path).unwrap();
    db.busy_timeout(Duration::from_secs(5)).unwrap();
    db.pragma_update(None, "foreign_keys", true).unwrap();
    let tx = db.transaction().unwrap();
    for sql in [
        "UPDATE runs SET state='waiting-input',document=json_set(document,'$.status','waiting-input') WHERE id=?1",
        "INSERT INTO calls(id,run_id,step_index,state,document) VALUES
         ('question-call',?1,0,'waiting-input',json_object('id','question-call','runId',?1,'status','waiting-input','tool','request_user_input'))",
        "INSERT INTO user_inputs(id,run_id,model_request_id,model_call_id,state,document) VALUES
         ('question',?1,'reply','model-call','pending',json_object('id','question','runId',?1,'callId','question-call','status','pending'))",
        "INSERT INTO operations(id,run_id,model_request_id,call_index,state,document) VALUES
         ('operation',?1,'reply',1,'unknown',json_object('id','operation','runId',?1,'status','unknown'))",
        "INSERT INTO execution_barriers(id,operation_id,run_id,state,document) VALUES
         ('barrier','operation',?1,'unknown',json_object('id','barrier','operationId','operation','runId',?1,'state','unknown'))",
        "INSERT INTO approvals(id,operation_id,run_id,state,expires_at,document) VALUES
         ('review',NULL,?1,'pending','2030-01-01T00:00:00Z',json_object('id','review','runId',?1,'status','pending'))",
        "INSERT INTO resource_leases(id,run_id,operation_id,state,document) VALUES
         ('wait',?1,'','waiting',json_object('id','wait','runId',?1,'state','waiting')),
         ('unconfirmed',?1,'operation','unknown',json_object('id','unconfirmed','runId',?1,'state','unknown'))",
    ] {
        tx.execute(sql, [run]).unwrap();
    }
    tx.commit().unwrap();
    db
}
