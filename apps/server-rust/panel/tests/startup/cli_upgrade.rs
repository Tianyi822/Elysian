use super::{Fixture, Serving, wait_exit};
use axum::{
    Json, Router, body::to_bytes, extract::Request, http::StatusCode, response::IntoResponse,
};
use nix::{pty::openpty, sys::termios};
use serde_json::{Value, json};
use std::{
    fs,
    io::{BufRead, BufReader, Write},
    net::{Ipv4Addr, TcpListener},
    os::unix::fs::{PermissionsExt, symlink},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::{Arc, Mutex, mpsc},
    thread,
    time::{Duration, Instant},
};
use time::{OffsetDateTime, format_description::well_known::Rfc3339};

const TARGET: &str = "0123456789abcdef0123456789abcdef01234567";
const TASK: &str = "abcd0123456789abcdef0123456789ab";

#[derive(Default)]
struct Ledger {
    accepted: Option<Value>,
    submit_count: u32,
    reports: Vec<String>,
    version_ready: bool,
    registration: bool,
    login_count: u32,
    authorize: bool,
    show_running: bool,
}

struct Server {
    base: String,
    state: Arc<Mutex<Ledger>>,
    stop: Option<tokio::sync::oneshot::Sender<()>>,
    worker: Option<thread::JoinHandle<()>>,
}

impl Server {
    fn new(fixture: &Fixture, state: Ledger) -> Self {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        listener.set_nonblocking(true).unwrap();
        let port = listener.local_addr().unwrap().port();
        let network = fixture.network();
        fs::create_dir_all(network.parent().unwrap()).unwrap();
        fs::write(
            network,
            json!({"frontendPort": if port == 48100 { 48102 } else { 48100 }, "backendPort":port})
                .to_string(),
        )
        .unwrap();
        let base = format!("http://127.0.0.1:{port}");
        let state = Arc::new(Mutex::new(state));
        let server_state = state.clone();
        let expected_origin = base.clone();
        let pointer = directory(fixture).join("upgrade.json");
        let (stop, stopped) = tokio::sync::oneshot::channel();
        let worker = thread::spawn(move || {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap()
                .block_on(async {
                    let router = Router::new().fallback(move |request: Request| {
                        reply(
                            request,
                            server_state.clone(),
                            expected_origin.clone(),
                            pointer.clone(),
                        )
                    });
                    axum::serve(tokio::net::TcpListener::from_std(listener).unwrap(), router)
                        .with_graceful_shutdown(async {
                            let _ = stopped.await;
                        })
                        .await
                        .unwrap();
                });
        });
        Self {
            base,
            state,
            stop: Some(stop),
            worker: Some(worker),
        }
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.stop.take().unwrap().send(());
        self.worker.take().unwrap().join().unwrap();
    }
}

async fn reply(
    request: Request,
    state: Arc<Mutex<Ledger>>,
    base: String,
    pointer: PathBuf,
) -> axum::response::Response {
    let (request, body) = request.into_parts();
    assert_eq!(request.headers["origin"], base);
    let body = to_bytes(body, 8 << 10).await.unwrap();
    let mut state = state.lock().unwrap();
    let path = request.uri.path();
    let query = request.uri.query().unwrap_or_default();
    let authorized = request
        .headers
        .get("cookie")
        .is_some_and(|value| value == "elysian_session=fixture-session");
    let task = |state: &Ledger| {
        json!({"id": TASK, "kind":"update", "state":if state.show_running {"running"} else {"succeeded"}, "phase":"verifying",
        "targetCommit":TARGET, "cliRegistration":{"status": if state.registration {"failed"} else {"registered"}, "error":"link permission"}})
    };
    let json = |body: Value| Json(body).into_response();
    match (request.method.as_str(), path) {
        ("GET", "/api/health") => {
            json(json!({"ok":true,"commit":if state.version_ready {TARGET} else {"previous"}}))
        }
        ("GET", "/api/auth/session") => {
            assert_eq!(query, "passive=1");
            json(json!({"authenticated": authorized && state.authorize}))
        }
        ("POST", "/api/auth/login") => {
            assert_eq!(
                serde_json::from_slice::<Value>(&body).unwrap(),
                json!({"username":"admin","password":"integration-password","client":"cli"})
            );
            state.login_count += 1;
            state.authorize = true;
            (
                [("set-cookie", "elysian_session=fixture-session; HttpOnly")],
                Json(json!({"ok":true})),
            )
                .into_response()
        }
        _ if !authorized || !state.authorize => StatusCode::UNAUTHORIZED.into_response(),
        ("GET", "/api/panel/") => json(
            json!({"available":true, "updateDelivery":"precompiled/v1", "resourcePreflightVersion":1}),
        ),
        ("GET", "/api/panel/update") => {
            let source = query
                .strip_prefix("source=")
                .unwrap()
                .strip_suffix("&channel=release")
                .unwrap();
            json(
                json!({"available":true, "source":source, "channel":"release", "currentCommit":"previous", "targetCommit":TARGET,"releaseTag":"v1.2.3"}),
            )
        }
        ("POST", "/api/panel/update/preflight") => {
            let body = serde_json::from_slice::<Value>(&body).unwrap();
            assert!(body.get("requestId").is_none());
            assert_eq!(body["targetCommit"], TARGET);
            let expiry = (OffsetDateTime::now_utc() + time::Duration::minutes(5))
                .format(&Rfc3339)
                .unwrap();
            json(
                json!({"id":"preflight", "expiresAt":expiry, "memory":{"totalBytes":536870912,"availableBytes":268435456,"requiredBytes":134217728,"swapTotalBytes":0,"swapFreeBytes":0}, "disk":{"availableBytes":2_147_483_648_u64}, "load":[0.1,0.2,0.3], "activeAgentRuns":0, "candidates":[]}),
            )
        }
        ("POST", "/api/panel/update") => {
            state.submit_count += 1;
            let input = serde_json::from_slice::<Value>(&body).unwrap();
            assert_eq!(
                input["resourcePlan"],
                json!({"preflightId":"preflight","targets":[],"stopPanel":false})
            );
            let stored: Value = serde_json::from_slice(&fs::read(pointer).unwrap()).unwrap();
            assert_eq!(stored["version"], 1);
            assert_eq!(stored["baseURL"], base);
            assert_eq!(stored["input"], input);
            state.accepted = Some(input);
            // A proxy can lose the response after the server accepts the task.
            StatusCode::BAD_GATEWAY.into_response()
        }
        ("GET", path) if path.starts_with("/api/panel/tasks/by-request/") => {
            let request_id = path.rsplit('/').next().unwrap();
            if state
                .accepted
                .as_ref()
                .is_some_and(|input| input["requestId"] == request_id)
            {
                json(task(&state))
            } else {
                StatusCode::NOT_FOUND.into_response()
            }
        }
        ("GET", path) if path == format!("/api/panel/tasks/{TASK}") => {
            state.reports.push(query.to_owned());
            if query == "offset=0" {
                json(
                    json!({"task":task(&state),"logs":"first page\n", "nextOffset":11, "hasMore":true}),
                )
            } else {
                assert_eq!(query, "offset=11");
                json(json!({"task":task(&state),"logs":"", "nextOffset":11, "hasMore":false}))
            }
        }
        ("POST", path) if path == format!("/api/panel/tasks/{TASK}/cli-registration/retry") => {
            assert!(state.registration);
            state.registration = false;
            json(task(&state))
        }
        _ => StatusCode::NOT_FOUND.into_response(),
    }
}

fn directory(fixture: &Fixture) -> PathBuf {
    fixture.0.join(".elysian/cli")
}

fn command(fixture: &Fixture) -> Command {
    let link = fixture.0.join("ely");
    if !link.exists() {
        symlink(Path::new(fixture.panel().get_program()), &link).unwrap();
    }
    let mut command = Command::new(link);
    command
        .env_clear()
        .env("HOME", &fixture.0)
        .env("ELYSIAN_PANEL_HOME", fixture.0.join(".Elysian"));
    command
}

#[test]
fn upgrade_finds_uncertain_submission_and_preserves_pointer_until_running_version_matches() {
    let fixture = Fixture::new();
    let server = Server::new(
        &fixture,
        Ledger {
            authorize: true,
            registration: true,
            ..Ledger::default()
        },
    );
    let dir = directory(&fixture);
    fs::create_dir_all(&dir).unwrap();
    fs::write(
        dir.join("session.json"),
        json!({"baseURL":server.base,"cookie":"fixture-session"}).to_string(),
    )
    .unwrap();
    let run = |args: &[&str]| {
        command(&fixture)
            .arg("upgrade")
            .args(args)
            .stdin(Stdio::null())
            .output()
            .unwrap()
    };
    assert_eq!(run(&[]).status.code(), Some(2));
    assert_eq!(run(&["--source", "other", "--yes"]).status.code(), Some(2));
    let first = run(&["--source=gitee", "-y"]);
    assert_eq!(first.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&first.stderr).contains("CLI 注册失败"));
    assert!(String::from_utf8_lossy(&first.stdout).contains("first page"));
    let pointer = dir.join("upgrade.json");
    let persisted: Value = serde_json::from_slice(&fs::read(&pointer).unwrap()).unwrap();
    assert_eq!(persisted["taskId"], TASK);
    assert_eq!(persisted["input"]["source"], "gitee");
    assert_eq!(
        pointer.metadata().unwrap().permissions().mode() & 0o777,
        0o600
    );

    let second = run(&["--yes"]);
    assert_eq!(second.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&second.stderr).contains("恢复指针已保留"));
    assert!(pointer.exists());
    {
        let mut state = server.state.lock().unwrap();
        assert!(!state.registration);
        state.version_ready = true;
    }
    let completed = run(&["--yes"]);
    assert!(completed.status.success(), "{:?}", completed);
    assert!(String::from_utf8_lossy(&completed.stdout).contains("运行版本已核对"));
    assert!(!pointer.exists());
    let ledger = server.state.lock().unwrap();
    assert_eq!(ledger.submit_count, 1);
    assert!(
        ledger
            .reports
            .starts_with(&["offset=0".into(), "offset=11".into()])
    );
}

#[test]
fn ely_pty_menu_hides_login_password_and_interrupts_monitor_without_abandoning_task() {
    let fixture = Fixture::new();
    let server = Server::new(
        &fixture,
        Ledger {
            show_running: true,
            ..Ledger::default()
        },
    );
    let pty = openpty(None, None).unwrap();
    let before = termios::tcgetattr(&pty.master).unwrap();
    let mut input = fs::File::from(pty.master);
    let mut child = Serving(
        command(&fixture)
            .stdin(Stdio::from(pty.slave))
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    let stdout = child.0.stdout.take().unwrap();
    let (written, output) = mpsc::channel();
    let reader = thread::spawn(move || {
        for line in BufReader::new(stdout).lines() {
            if written.send(line.unwrap()).is_err() {
                break;
            }
        }
    });
    let mut transcript = String::new();
    let mut expect = |needle: &str| {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let line = output
                .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                .unwrap_or_else(|_| panic!("missing {needle}: {transcript}"));
            transcript.push_str(&line);
            if line.contains(needle) {
                break;
            }
        }
    };
    expect("面板版本：previous");
    input.write_all(b"jj\r").unwrap();
    expect("Elysian / 使用帮助");
    input.write_all(b"\x1b").unwrap();
    expect("面板版本：previous");
    input.write_all(b"\x1b[A\r").unwrap();
    expect("Tab 切换");
    input.write_all(b"admin\tintegration-password\r").unwrap();
    expect("Elysian / 确认更新");
    input.write_all(b"j\r").unwrap();
    expect("正在执行");
    input.write_all(b"\x03").unwrap();
    wait_exit(&mut child.0);
    assert_eq!(child.0.try_wait().unwrap().unwrap().code(), Some(0));
    reader.join().unwrap();
    for line in output.try_iter() {
        transcript.push_str(&line);
    }
    assert!(!transcript.contains("integration-password"));
    let after = termios::tcgetattr(&input).unwrap();
    assert_eq!(
        after.local_flags - termios::LocalFlags::PENDIN,
        before.local_flags - termios::LocalFlags::PENDIN
    );
    let dir = directory(&fixture);
    let session: Value =
        serde_json::from_slice(&fs::read(dir.join("session.json")).unwrap()).unwrap();
    assert_eq!(
        session,
        json!({"baseURL":server.base,"cookie":"fixture-session"})
    );
    assert!(dir.join("upgrade.json").exists());
    assert_eq!(server.state.lock().unwrap().login_count, 1);
}
