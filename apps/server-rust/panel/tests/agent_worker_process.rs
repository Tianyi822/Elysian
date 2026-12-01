use elysian_agent_worker::{
    process::{AgentFailure, AgentOperation, AgentReply, Options, Worker, WorkerError},
    protocol::{ModelResponse, Step, ToolCall},
};
use serde_json::value::RawValue;
use std::{sync::Arc, time::Duration};
use tokio::{
    sync::{Notify, Semaphore},
    time::timeout,
};
use tokio_util::sync::CancellationToken;

fn real_options() -> Options {
    if let Some(path) = std::env::var_os("ELYSIAN_TEST_GO_AGENT_WORKER") {
        return Options {
            path: path.into(),
            args: vec![],
            handshake_timeout: Duration::from_secs(5),
        };
    }
    Options {
        path: std::env::var_os("ELYSIAN_TEST_CANDIDATE")
            .unwrap_or_else(|| env!("CARGO_BIN_EXE_elysian-candidate").into())
            .into(),
        args: vec!["__agent-worker".into()],
        handshake_timeout: Duration::from_secs(5),
    }
}

fn fixture_options(script: &str) -> Options {
    let prefix = r#"
        IFS= read -r hello
        generation=${hello#*\"generation\":\"}
        generation=${generation%%\"*}
        printf '{"version":1,"generation":"%s","type":"ready"}\n' "$generation"
        IFS= read -r start
        request=${start#*\"requestId\":\"}
        request=${request%%\"*}
        run=${start#*\"runId\":\"}
        run=${run%%\"*}
        base=$(printf '"version":1,"generation":"%s","runId":"%s","requestId":"%s"' "$generation" "$run" "$request")
    "#;
    Options {
        path: "/bin/sh".into(),
        args: vec!["-ec".into(), format!("{prefix}\n{script}")],
        handshake_timeout: Duration::from_secs(5),
    }
}

fn step(args: &str) -> Step {
    Step {
        tool: "fixture".into(),
        args: Some(RawValue::from_string(args.into()).unwrap()),
    }
}

async fn empty_batch(worker: &Worker, cancel: &CancellationToken) -> Result<(), WorkerError> {
    worker
        .run_batch(cancel, "empty", &[], |_, _, _| async {
            panic!("空批次不得派发")
        })
        .await
}

#[tokio::test]
async fn agent_worker_batch_matches_go_arguments_and_reports_business_failure() {
    let cancel = CancellationToken::new();
    let worker = Worker::spawn(&cancel, real_options()).await.unwrap();
    let steps = [step(r#"{ "z": 9007199254740993, "a": -0 }"#), step("{}")];
    let result = worker
        .run_batch(&cancel, "batch", &steps, |_, index, step| async move {
            assert_eq!(step.tool, "fixture");
            if index == 0 {
                assert_eq!(step.args.unwrap().get(), r#"{"a":-0,"z":9007199254740993}"#);
                Ok(Some(
                    RawValue::from_string("{\n\"result\": 9007199254740993\n}".into()).unwrap(),
                ))
            } else {
                Err("本地业务错误".into())
            }
        })
        .await;
    assert_eq!(
        result,
        Err(WorkerError::Tool {
            index: 1,
            tool: "fixture".into(),
            message: "本地业务错误".into()
        })
    );
    empty_batch(&worker, &cancel).await.unwrap();
    worker.close().await;
}

#[tokio::test]
async fn agent_worker_validates_model_projections_before_exposing_tool_requests() {
    let cancel = CancellationToken::new();
    let worker = Worker::spawn(&cancel, real_options()).await.unwrap();
    let result = worker
        .run_agent(&cancel, "duplicate-calls", 2, |_, operation| async move {
            assert!(matches!(operation, AgentOperation::Model));
            let call = ToolCall {
                id: "same-call".into(),
                name: "fixture".into(),
                args: None,
            };
            Ok(AgentReply::Model(ModelResponse {
                id: "response".into(),
                tool_calls: vec![call.clone(), call],
                final_result: false,
                start_index: 0,
            }))
        })
        .await;
    assert_eq!(
        result,
        Err(WorkerError::Agent("模型工具调用编号无效或重复".into()))
    );
    empty_batch(&worker, &cancel).await.unwrap();
    worker.close().await;
}

#[tokio::test]
async fn agent_worker_rejects_an_invalid_or_stalled_handshake() {
    let cancel = CancellationToken::new();
    for (script, expected) in [
        (
            r#"printf '{"version":1,"generation":"wrong","type":"ready"}\n'; cat >/dev/null"#,
            "激活代不匹配",
        ),
        ("cat >/dev/null", "握手超时"),
    ] {
        let options = Options {
            path: "/bin/sh".into(),
            args: vec!["-ec".into(), script.into()],
            handshake_timeout: Duration::from_millis(500),
        };
        let result = timeout(Duration::from_secs(3), Worker::spawn(&cancel, options))
            .await
            .expect("握手失败后必须回收");
        assert!(
            matches!(result, Err(WorkerError::Interrupted(message)) if message.contains(expected))
        );
    }
}

#[tokio::test]
async fn agent_worker_drives_restored_model_loop_and_distinguishes_approval() {
    for version in [1, 2] {
        let cancel = CancellationToken::new();
        let worker = Worker::spawn(&cancel, real_options()).await.unwrap();
        let events = Arc::new(std::sync::Mutex::new(Vec::new()));
        let ledger = events.clone();
        worker
            .run_agent(&cancel, "resume", version, move |_, operation| {
                let events = events.clone();
                async move {
                    let mut events = events.lock().unwrap();
                    match operation {
                        AgentOperation::Model if events.is_empty() => {
                            events.push("model");
                            Ok(AgentReply::Model(ModelResponse {
                                id: "previous-response".into(),
                                start_index: 1,
                                final_result: false,
                                tool_calls: ["already-recorded", "current-call"]
                                    .into_iter()
                                    .map(|id| ToolCall {
                                        id: id.into(),
                                        name: "fixture".into(),
                                        args: step("{}").args,
                                    })
                                    .collect(),
                            }))
                        }
                        AgentOperation::Tool {
                            response_id,
                            index,
                            call_id,
                            step,
                        } => {
                            assert_eq!(response_id, "previous-response");
                            assert_eq!(index, 1);
                            assert_eq!(call_id, "current-call");
                            assert_eq!(step.args.unwrap().get(), "{}");
                            events.push("tool");
                            Ok(AgentReply::Confirmed)
                        }
                        AgentOperation::Model => {
                            events.push("model");
                            Ok(AgentReply::Model(ModelResponse {
                                id: "final-response".into(),
                                start_index: 0,
                                final_result: true,
                                tool_calls: vec![],
                            }))
                        }
                        AgentOperation::Finalize { response_id } => {
                            assert_eq!(response_id, "final-response");
                            events.push("finalize");
                            Ok(AgentReply::Confirmed)
                        }
                    }
                }
            })
            .await
            .unwrap();
        assert_eq!(
            *ledger.lock().unwrap(),
            ["model", "tool", "model", "finalize"]
        );
        let outcome = worker
            .run_agent(&cancel, "approval", version, |_, _| async {
                Err(AgentFailure::WaitingApproval)
            })
            .await;
        assert_eq!(outcome, Err(WorkerError::WaitingApproval));
        empty_batch(&worker, &cancel).await.unwrap();
        worker.close().await;
    }
}

#[tokio::test]
async fn agent_worker_rejects_changed_identity_arguments_and_unearned_success() {
    let cancel = CancellationToken::new();
    for script in [
        r#"printf '{%s,"type":"tool/call","index":0,"tool":"fixture","args":{"a":2}}\n' "$base"; cat >/dev/null"#,
        r#"printf '{%s,"type":"tool/call","index":0,"tool":"fixture","args":{ "a":1}}\n' "$base"; cat >/dev/null"#,
        r#"printf '{%s,"type":"tool/call","index":0,"tool":"fixture","args":{"a":1}}\n' "${base%\"$request\"}\"other\""; cat >/dev/null"#,
        r#"printf '{%s,"type":"run/finished","status":"succeeded"}\n' "$base"; cat >/dev/null"#,
    ] {
        let worker = Worker::spawn(&cancel, fixture_options(script))
            .await
            .unwrap();
        let call = worker
            .run_batch(&cancel, "match", &[step(r#"{"a":1}"#)], |_, _, _| async {
                panic!("未通过核对的调用不得触发父侧操作")
            })
            .await;
        assert!(matches!(call, Err(WorkerError::Interrupted(_))), "{call:?}");
        timeout(Duration::from_secs(3), worker.done())
            .await
            .unwrap();
        assert!(matches!(
            empty_batch(&worker, &cancel).await,
            Err(WorkerError::Interrupted(_))
        ));
    }
}

#[tokio::test]
async fn agent_worker_cancellation_waits_for_callback_and_reuses_the_child() {
    let cancel = CancellationToken::new();
    let worker = Worker::spawn(&cancel, real_options()).await.unwrap();
    let started = Arc::new(Notify::new());
    let cancelled = Arc::new(Notify::new());
    let release = Arc::new(Semaphore::new(0));
    let invoked = started.clone();
    let notified = cancelled.clone();
    let gate = release.clone();
    let steps = [step("{}")];
    let run = worker.run_batch(&cancel, "pending", &steps, move |token, _, _| {
        let started = invoked.clone();
        let cancelled = notified.clone();
        let release = gate.clone();
        async move {
            started.notify_one();
            token.cancelled().await;
            cancelled.notify_one();
            release.acquire().await.unwrap().forget();
            Ok(None)
        }
    });
    let controls = async {
        started.notified().await;
        assert_eq!(
            empty_batch(&worker, &CancellationToken::new()).await,
            Err(WorkerError::Busy)
        );
        cancel.cancel();
        cancelled.notified().await;
        assert_eq!(
            empty_batch(&worker, &CancellationToken::new()).await,
            Err(WorkerError::Busy)
        );
        release.add_permits(1);
    };
    let (result, ()) = timeout(Duration::from_secs(8), async {
        tokio::join!(run, controls)
    })
    .await
    .unwrap();
    assert_eq!(result, Err(WorkerError::Cancelled));
    empty_batch(&worker, &CancellationToken::new())
        .await
        .unwrap();
    let ((), ()) = tokio::join!(worker.close(), worker.close());
}

#[tokio::test]
async fn agent_worker_exit_does_not_drop_the_inflight_parent_operation() {
    let cancel = CancellationToken::new();
    let worker = Worker::spawn(
        &cancel,
        fixture_options(
            r#"
        printf '{%s,"type":"tool/call","index":0,"tool":"fixture","args":{}}\n' "$base"
        IFS= read -r unused
        printf 'exiting\n' >&2
        exit 17
    "#,
        ),
    )
    .await
    .unwrap();
    let started = Arc::new(Notify::new());
    let finished = Arc::new(Notify::new());
    let release = Arc::new(Semaphore::new(0));
    let invoked = started.clone();
    let persisted = finished.clone();
    let gate = release.clone();
    let steps = [step("{}")];
    let run = worker.run_batch(&cancel, "exit", &steps, move |token, _, _| {
        let invoked = invoked.clone();
        let persisted = persisted.clone();
        let gate = gate.clone();
        async move {
            invoked.notify_one();
            token.cancelled().await;
            gate.acquire().await.unwrap().forget();
            persisted.notify_one();
            Ok(None)
        }
    });
    let controls = async {
        started.notified().await;
        cancel.cancel();
    };
    let (result, ()) = timeout(Duration::from_secs(8), async {
        tokio::join!(run, controls)
    })
    .await
    .unwrap();
    assert!(
        matches!(result, Err(WorkerError::Interrupted(_))),
        "{result:?}"
    );
    worker.done().await;
    assert_eq!(worker.stderr_prefix(), b"exiting\n");
    release.add_permits(1);
    timeout(Duration::from_secs(3), finished.notified())
        .await
        .unwrap();
}

#[tokio::test]
async fn agent_worker_reaps_a_child_which_ignores_cancel_and_bounds_stderr() {
    let cancel = CancellationToken::new();
    let worker = Worker::spawn(
        &cancel,
        fixture_options(
            r#"
        printf 'leader=%s\n' "$$" >&2
        head -c 131072 /dev/zero >&2
        printf '{%s,"type":"tool/call","index":0,"tool":"fixture","args":{}}\n' "$base"
        IFS= read -r unused
        sleep 60 &
        wait
    "#,
        ),
    )
    .await
    .unwrap();
    let request_cancel = cancel.clone();
    let outcome = timeout(
        Duration::from_secs(8),
        worker.run_batch(&cancel, "stuck", &[step("{}")], move |_, _, _| {
            request_cancel.cancel();
            async { Ok(None) }
        }),
    )
    .await
    .unwrap();
    assert!(matches!(outcome, Err(WorkerError::Interrupted(message)) if message.contains("5 秒")));
    worker.done().await;
    let diagnostics = worker.stderr_prefix();
    assert_eq!(diagnostics.len(), 4096);
    let leader = std::str::from_utf8(diagnostics.split(|b| *b == b'\n').next().unwrap()).unwrap();
    let pid = leader.strip_prefix("leader=").unwrap().parse().unwrap();
    assert_eq!(
        nix::sys::signal::kill(nix::unistd::Pid::from_raw(pid), None),
        Err(nix::errno::Errno::ESRCH)
    );
}
