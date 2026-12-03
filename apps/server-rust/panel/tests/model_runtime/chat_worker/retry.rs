use super::*;
use elysian_panel::harness::state::chat::WorkerExit;

fn historical(db: &Connection, policy: &str, requests: i64) {
    db.execute(
        "UPDATE runs SET state='queued',document=json_set(json_remove(document,'$.startedAt'),
         '$.status','queued','$.phase','queued','$.budgetPolicy','resource-budget/v1',
         '$.recoveryPolicy',?1,'$.limits.maxModelRequests',?2,'$.limits.tokenBudget',65536,
         '$.limits.runResultBytes',65536,'$.limits.memoryBytes',16384) WHERE id=?3",
        params![policy, requests, RUN],
    )
    .unwrap();
}

#[tokio::test]
async fn historical_model_retries_follow_the_original_policy_and_budget() {
    for (policy, budget, recover, expected_requests, end) in [
        ("evidence-recovery/v1", 8, true, 3, "succeeded"),
        ("evidence-recovery/v1", 8, false, 3, "failed"),
        ("evidence-recovery/v1", 2, false, 1, "interrupted"),
        ("", 8, false, 1, "failed"),
    ] {
        let root = Fixture::new();
        let provider = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let fixture = seed(&root, &provider);
        let db = Connection::open(fixture.database()).unwrap();
        db.busy_timeout(Duration::from_secs(5)).unwrap();
        historical(&db, policy, budget);
        let requests = Arc::new(AtomicUsize::new(0));
        let router = Router::new().fallback({
            let requests = requests.clone();
            move |request: HttpRequest| {
                let requests = requests.clone();
                async move {
                    let body: Value = serde_json::from_slice(
                        &axum::body::to_bytes(request.into_body(), 65_536)
                            .await
                            .unwrap(),
                    )
                    .unwrap();
                    if body["tool_choice"] == "none" {
                        assert!(body["tools"].as_array().is_none_or(Vec::is_empty));
                        return Json(response(false)).into_response();
                    }
                    if body["tool_choice"]["function"]["name"] == "store_working_memory" {
                        assert!(recover);
                        return Json(proposals(vec![proposal(
                            "memory",
                            "store_working_memory",
                            r#"{"expectedRevision":0,"constraints":[],"todos":[],"openQuestions":[],"summary":"已完成","facts":[]}"#,
                        )]))
                        .into_response();
                    }
                    let inference = requests.fetch_add(1, Ordering::SeqCst);
                    if recover && inference == 2 {
                        return Json(response(false)).into_response();
                    }
                    (StatusCode::TOO_MANY_REQUESTS, "retry").into_response()
                }
            }
        });
        let upstream = tokio::spawn(async move { axum::serve(provider, router).await.unwrap() });
        let (mut child, _) = start(&root).await;
        let run = state(&db, end).await;
        assert_eq!(requests.load(Ordering::SeqCst), expected_requests);
        assert_eq!(run["usage"]["calls"], 0);
        assert!(run.get("wait").is_none());
        let (charged, failed): (i64, i64) = db.query_row(
            "SELECT COUNT(*), COUNT(*) FILTER(WHERE state='failed') FROM model_requests
             WHERE run_id=? AND document->>'$.purpose'='inference' AND document->>'$.estimatedTokens'>0",
            [RUN], |row| Ok((row.get(0)?, row.get(1)?)),
        ).unwrap();
        assert_eq!(charged, expected_requests as i64);
        assert_eq!(failed, charged - i64::from(recover));
        if recover {
            assert_eq!(run["recovery"]["status"], "recovered");
            assert_eq!(run["usage"]["modelRequests"], 4);
        } else {
            assert_eq!(
                run["error"]["code"],
                if budget == 2 {
                    "model-budget"
                } else {
                    "model-rate-limited"
                }
            );
            if !policy.is_empty() {
                assert_eq!(run["recovery"]["status"], "exhausted");
            }
            if budget == 2 {
                assert_eq!(run["budgetStop"]["resource"], "tokens");
                assert_eq!(run["budgetStop"]["limit"], 65536);
                assert_eq!(run["budgetStop"]["used"], run["usage"]["tokens"]);
            }
        }
        stop(&mut child).await;
        upstream.abort();
        let replica = fs::read_to_string(fixture.replica()).unwrap();
        let expected_corrections = if policy.is_empty() {
            0
        } else if budget == 2 {
            1
        } else {
            2
        };
        assert_eq!(
            replica.matches("recovery/model-correcting").count(),
            expected_corrections
        );
        assert_eq!(
            replica.matches("recovery/model-recovered").count(),
            usize::from(recover)
        );
    }
}

#[tokio::test]
async fn historical_retry_cancellation_preserves_the_failed_receipt() {
    let root = Fixture::new();
    seed_auth(&root);
    let provider = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let fixture = seed(&root, &provider);
    let db = Connection::open(fixture.database()).unwrap();
    db.busy_timeout(Duration::from_secs(5)).unwrap();
    historical(&db, "evidence-recovery/v1", 8);
    let requests = Arc::new(AtomicUsize::new(0));
    let router = Router::new().fallback({
        let requests = requests.clone();
        move || {
            requests.fetch_add(1, Ordering::SeqCst);
            async {
                (
                    StatusCode::TOO_MANY_REQUESTS,
                    [(header::RETRY_AFTER, "900")],
                    "retry",
                )
            }
        }
    });
    let upstream = tokio::spawn(async move { axum::serve(provider, router).await.unwrap() });
    let (mut child, address) = start(&root).await;
    tokio::time::timeout(WAIT, async {
        while !db
            .query_row(
                "SELECT document->>'$.recovery.status'='correcting' FROM runs WHERE id=?",
                [RUN],
                |row| row.get::<_, Option<bool>>(0),
            )
            .unwrap()
            .unwrap_or_default()
        {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
    reqwest::Client::new()
        .post(format!("{address}/api/agent/runs/{RUN}/cancel"))
        .header(header::ORIGIN, &address)
        .header(header::COOKIE, "elysian_session=worker-test")
        .header(header::CONTENT_TYPE, "application/json")
        .body("{}")
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap();
    let run = state(&db, "cancelled").await;
    assert_eq!(run["recovery"]["status"], "exhausted");
    assert!(run["report"].is_object());
    assert_eq!(run["usage"]["modelRequests"], 1);
    let (status, retry_after): (String, i64) = db.query_row(
        "SELECT state,document->>'$.error.retryAfterSeconds' FROM model_requests WHERE run_id=?",
        [RUN], |row| Ok((row.get(0)?, row.get(1)?)),
    ).unwrap();
    assert_eq!((status.as_str(), retry_after), ("failed", 900));
    stop(&mut child).await;
    assert_eq!(requests.load(Ordering::SeqCst), 1);
    upstream.abort();
}

#[test]
fn worker_loss_preserves_restart_limits_and_resets_only_after_tool_progress() {
    for (continuous, progress) in [(false, false), (true, false), (true, true)] {
        let fixture = Fixture::new();
        let snapshot = tool_execution::snapshot();
        let (store, _) = fixture.seed("http://127.0.0.1:1", json!({"snapshot":snapshot}));
        let db = Connection::open(fixture.database()).unwrap();
        db.busy_timeout(Duration::from_secs(5)).unwrap();
        if !continuous {
            db.execute("UPDATE runs SET document=json_set(document,'$.budgetPolicy','resource-budget/v1') WHERE id=?", [RUN]).unwrap();
        }
        let cancel = CancellationToken::new();
        let attempts = if progress {
            7
        } else if continuous {
            4
        } else {
            1
        };
        for attempt in 1..=attempts {
            if progress && attempt == 4 {
                db.execute(
                    "UPDATE runs SET document=json_set(document,'$.usage.calls',1) WHERE id=?",
                    [RUN],
                )
                .unwrap();
            }
            store
                .update(&cancel, &mut |tx| {
                    tx.settle_chat_worker(RUN, AT, &WorkerExit::WorkerLost)
                })
                .unwrap();
            let run: Value = serde_json::from_str(store.run(RUN).unwrap().unwrap().get()).unwrap();
            if attempt == attempts {
                assert_eq!(run["status"], "interrupted");
                assert_eq!(
                    run["endReason"],
                    if continuous {
                        "no-progress"
                    } else {
                        "worker-lost"
                    }
                );
                assert_eq!(
                    run["workerRestarts"].as_i64().unwrap_or(0),
                    if continuous { 3 } else { 0 }
                );
                assert_eq!(
                    run["workerProgress"].as_i64().unwrap_or(0),
                    i64::from(progress)
                );
                assert!(run["report"].is_object());
                break;
            }
            assert_eq!(run["status"], "queued");
            assert_eq!(
                run["workerRestarts"],
                if attempt < 4 { attempt } else { attempt - 3 }
            );
            store
                .update(&cancel, &mut |tx| {
                    assert!(tx.claim_chat(RUN, snapshot["digest"].as_str().unwrap(), AT)?);
                    Ok(())
                })
                .unwrap();
        }
        let events: i64 = db.query_row(
            "SELECT COUNT(*) FROM run_events WHERE run_id=? AND document->>'$.type'='recovery/worker-checkpoint'",
            [RUN], |row| row.get(0),
        ).unwrap();
        assert_eq!(events, attempts - 1);
    }
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn candidate_stops_after_four_real_worker_exits_without_tool_progress() {
    let root = Fixture::new();
    write_fixture(
        &root.0,
        "config/agent/runtime.json",
        json!({"version":1,"concurrency":1}),
    );
    let provider = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let fixture = seed(&root, &provider);
    let db = Connection::open(fixture.database()).unwrap();
    db.busy_timeout(Duration::from_secs(5)).unwrap();
    let pending = Arc::new(Notify::new());
    let router = Router::new().fallback({
        let pending = pending.clone();
        move || {
            let pending = pending.clone();
            async move {
                pending.notify_one();
                std::future::pending::<StatusCode>().await
            }
        }
    });
    let upstream = tokio::spawn(async move { axum::serve(provider, router).await.unwrap() });
    let (mut panel, _) = start(&root).await;
    let panel_pid = panel.id().unwrap();
    let mut terminated = std::collections::HashSet::new();
    for _ in 0..4 {
        tokio::time::timeout(WAIT, pending.notified())
            .await
            .unwrap();
        let workers: Vec<i32> = fs::read_dir("/proc")
            .unwrap()
            .filter_map(Result::ok)
            .filter_map(|entry| {
                let pid = entry.file_name().to_str()?.parse::<i32>().ok()?;
                let status = fs::read_to_string(entry.path().join("status")).ok()?;
                let parent = status.lines().find_map(|line| line.strip_prefix("PPid:"))?;
                if parent.trim().parse::<u32>().ok()? != panel_pid {
                    return None;
                }
                let command = fs::read(entry.path().join("cmdline")).ok()?;
                (command.split(|byte| *byte == 0).nth(1) == Some(b"__agent-worker")).then_some(pid)
            })
            .collect();
        assert_eq!(workers.len(), 1);
        assert!(terminated.insert(workers[0]));
        nix::sys::signal::kill(
            nix::unistd::Pid::from_raw(workers[0]),
            nix::sys::signal::Signal::SIGKILL,
        )
        .unwrap();
    }
    let run = state(&db, "interrupted").await;
    assert_eq!(run["endReason"], "no-progress");
    assert_eq!(run["workerRestarts"], 3);
    assert_eq!(run["usage"]["calls"], 0);
    let count: i64 = db
        .query_row(
            "SELECT COUNT(*) FROM model_requests WHERE run_id=? AND state IN ('cancelled','interrupted')",
            [RUN],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(count, 4);
    stop(&mut panel).await;
    upstream.abort();
}
