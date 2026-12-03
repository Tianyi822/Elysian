use super::*;

const INPUT: &str = "采样并说明读数";
const PLAN: &str = "核实真实读数";
const GOAL: &str = "原始任务目标";

#[tokio::test]
async fn candidate_compacts_confirmed_history_and_recovers_the_checkpoint() {
    for (extra_tokens, valid, restart, rate_limited) in [
        (0, true, false, false),
        (1850, false, false, false),
        (1850, true, true, false),
        (3300, true, false, false),
        (3300, true, false, true),
    ] {
        let root = Fixture::new();
        let provider = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let fixture = seed_catalog(&root, &provider, local_tool_snapshot());
        let db = Connection::open(fixture.database()).unwrap();
        db.busy_timeout(Duration::from_secs(5)).unwrap();
        db.execute(
            "UPDATE tasks SET document=json_set(document,'$.goal',?1) WHERE id='chat-task'",
            [GOAL],
        )
        .unwrap();
        db.execute(
            "UPDATE runs SET document=json_set(document,'$.limits.memoryBytes',16384) WHERE id=?",
            [RUN],
        )
        .unwrap();
        let calls = Arc::new(AtomicUsize::new(0));
        let checkpoints = Arc::new(AtomicUsize::new(0));
        let resumed = Arc::new(tokio::sync::Notify::new());
        let router = Router::new().fallback({
            let calls = calls.clone();
            let checkpoints = checkpoints.clone();
            let resumed = resumed.clone();
            let database = fixture.database();
            move |request: HttpRequest| {
                let turn = calls.fetch_add(1, Ordering::SeqCst);
                let checkpoints = checkpoints.clone();
                let resumed = resumed.clone();
                let database = database.clone();
                async move {
                    let body: Value = serde_json::from_slice(&axum::body::to_bytes(request.into_body(), 65_536).await.unwrap()).unwrap();
                    let messages = body["messages"].to_string();
                    assert!(messages.contains(GOAL) && messages.contains(INPUT));
                    let choice = &body["tool_choice"]["function"]["name"];
                    if turn == 0 {
                        assert_ne!(choice, "store_working_memory");
                        let estimate: i64 = Connection::open(database).unwrap().query_row(
                            "SELECT document->>'$.estimatedTokens' FROM model_requests WHERE run_id=? AND request_index=0",
                            [RUN], |row| row.get(0)).unwrap();
                        // The first request supplies the fixed cost for this exact catalog.
                        let filler = if extra_tokens == 0 { 0 } else { usize::try_from(((4200 - estimate).max(0) + extra_tokens) * 2).unwrap() };
                        let plan = json!({"steps":[{"id":"verify","title":PLAN,"status":"completed"}]});
                        let mut reply = proposals(vec![proposal("plan", "update_plan", &plan.to_string())]);
                        reply["choices"][0]["message"]["content"] = format!("原始模型观察{}", "x".repeat(filler)).into();
                        return Json(reply).into_response();
                    }
                    if choice == "store_working_memory" {
                        let checkpoint = checkpoints.fetch_add(1, Ordering::SeqCst);
                        assert_eq!(body["tools"].as_array().unwrap().len(), 1);
                        assert!(!messages.contains("image_url"));
                        assert!(messages.contains("原始模型观察") && messages.contains(PLAN));
                        let group = body["messages"].as_array().unwrap();
                        let assistant = group.iter().position(|msg| msg["role"] == "assistant" && msg["tool_calls"].is_array()).unwrap();
                        assert_eq!(group[assistant + 1]["tool_call_id"], group[assistant]["tool_calls"][0]["id"]);
                        if rate_limited && checkpoint == 0 {
                            return (StatusCode::TOO_MANY_REQUESTS, [(header::RETRY_AFTER, "900")], "retry").into_response();
                        }
                        assert_eq!(checkpoint, usize::from(rate_limited));
                        let source = if valid { RUN } else { "another-task" };
                        let memory = json!({"expectedRevision":0,"constraints":[], "todos":[], "openQuestions":[],
                            "summary":"已核实的简短记忆","facts":[{"text":"用户输入已记录","sources":[{"runId":source,"eventSeq":"1"}]}]});
                        return Json(proposals(vec![proposal("memory", "store_working_memory", &memory.to_string())])).into_response();
                    }
                    assert!(messages.contains(PLAN));
                    let saved = extra_tokens != 0 && valid;
                    assert_eq!(messages.contains("已核实的简短记忆"), saved);
                    assert_eq!(messages.contains("原始模型观察"), !saved);
                    if restart && turn == 2 {
                        resumed.notify_one();
                        return std::future::pending::<HttpResponse>().await;
                    }
                    Json(response(false)).into_response()
                }
            }
        });
        let upstream = tokio::spawn(async move { axum::serve(provider, router).await.unwrap() });
        let (mut child, _) = start(&root).await;
        if restart {
            tokio::time::timeout(WAIT, resumed.notified())
                .await
                .unwrap();
            child.kill().await.unwrap();
            (child, _) = start(&root).await;
        }
        let wait = if rate_limited {
            let waiting = state(&db, "waiting-model").await;
            assert_eq!(waiting["wait"]["reason"]["retryAfterSeconds"], 900);
            assert_eq!(waiting["wait"]["attempts"], 1);
            stop(&mut child).await;
            db.execute(
                "UPDATE runs SET document=json_set(document,'$.wait.nextAt',?1) WHERE id=?2",
                params![AT, RUN],
            )
            .unwrap();
            (child, _) = start(&root).await;
            Some(waiting["wait"]["requestId"].as_str().unwrap().to_owned())
        } else {
            None
        };
        let done = state(&db, "succeeded").await;
        assert_eq!(done["usage"]["calls"], 1);
        assert_eq!(done["plan"]["steps"][0]["title"], PLAN);
        assert_eq!(
            checkpoints.load(Ordering::SeqCst),
            usize::from(extra_tokens != 0) + usize::from(rate_limited)
        );
        if let Some(retry) = wait {
            let (logical, attempt, inference): (String, i64, String) = db.query_row(
                "SELECT c.document->>'$.logicalId', c.document->>'$.attempt', i.document->>'$.logicalId'
                 FROM model_requests c JOIN model_requests i ON i.run_id=c.run_id AND i.request_index=c.request_index+1
                 WHERE c.run_id=? AND c.document->>'$.purpose'='checkpoint' AND c.state='succeeded'", [RUN],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            ).unwrap();
            assert_eq!((logical.as_str(), attempt), (retry.as_str(), 2));
            assert_ne!(inference, retry);
        }
        let memory_count: i64 = db
            .query_row(
                "SELECT COUNT(*) FROM working_memories WHERE task_id='chat-task'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(memory_count, i64::from(extra_tokens != 0 && valid));
        if memory_count == 1 {
            let (coverage, call_event, checkpoint_event): (String, i64, String) = db.query_row(
                "SELECT w.document->>'$.coverage.eventSeq',
                    (SELECT seq FROM run_events WHERE run_id=?1 AND document->>'$.type'='plan/update'),
                    e.document->>'$.data.coverage.eventSeq' FROM working_memories w JOIN run_events e ON e.run_id=?1
                 WHERE w.task_id='chat-task' AND e.document->>'$.type'='memory/updated'", [RUN],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            ).unwrap();
            assert_eq!(coverage, call_event.to_string());
            assert_eq!(coverage, checkpoint_event);
        }
        stop(&mut child).await;
        let replica = fs::read_to_string(fixture.replica()).unwrap();
        assert_eq!(replica.contains("memory/updated"), memory_count == 1);
        upstream.abort();
    }
}
