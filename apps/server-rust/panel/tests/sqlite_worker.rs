use serde_json::{Value, json};
use std::{
    fs,
    io::Write,
    process::{Command, Stdio},
};

#[test]
fn sqlite_child_preserves_ready_probe_export_and_errors() {
    let mut bytes = [0; 16];
    getrandom::fill(&mut bytes).unwrap();
    let dir = std::env::temp_dir().join(format!(
        "elysian-worker-{}",
        elysian_panel::tools::digest(&bytes)
    ));
    fs::create_dir(&dir).unwrap();
    let file = dir.join("worker.sqlite");
    let target = dir.join("export.sqlite");
    let candidate = std::env::var_os("ELYSIAN_TEST_CANDIDATE")
        .unwrap_or_else(|| env!("CARGO_BIN_EXE_elysian-candidate").into());
    let mut worker = Command::new(candidate);
    worker
        .arg("__sqlite-worker")
        .env_clear()
        .env("ELYSIAN_SQLITE_FILE", &file);
    let missing = worker.output().unwrap();
    assert_eq!(missing.status.code(), Some(2));
    assert!(missing.stdout.is_empty());

    let mut child = worker
        .env("ELYSIAN_SQLITE_CREATE", "1")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut input = child.stdin.take().unwrap();
    writeln!(input, "invalid frame").unwrap();
    for frame in [
        json!({ "id": 1, "kind": "init" }),
        json!({ "id": 2, "kind": "export", "target": target }),
        json!({ "id": 3, "kind": "validate" }),
        json!({ "id": 4, "kind": "sql", "sql": "SELECT 1" }),
    ] {
        writeln!(input, "{frame}").unwrap();
    }
    drop(input);
    let result = child.wait_with_output().unwrap();
    assert!(result.status.success());
    let export_size = fs::metadata(&target).unwrap().len();
    let exported = rusqlite::Connection::open(&target).unwrap();
    let quick: String = exported
        .pragma_query_value(None, "quick_check", |row| row.get(0))
        .unwrap();
    drop(exported);
    fs::remove_dir_all(dir).unwrap();
    assert_eq!(quick, "ok");
    let frames = String::from_utf8(result.stdout)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap())
        .collect::<Vec<_>>();
    assert_eq!(frames.len(), 5);
    assert_eq!(frames[0], json!({ "id": 0, "type": "ready" }));
    assert_eq!(frames[1]["id"], 1);
    assert_eq!(frames[1]["ok"], true);
    assert_eq!(frames[1]["value"]["tableCount"], 0);
    assert_eq!(
        frames[2],
        json!({ "id": 2, "ok": true, "value": { "bytes": export_size } })
    );
    assert_eq!(frames[3]["value"], frames[1]["value"]);
    assert_eq!(
        frames[4],
        json!({ "id": 4, "ok": false, "error": "SQLite 操作无效" })
    );
}

use elysian_panel::sqlite_worker::process::{Options, Worker};
use std::{
    io::{BufRead, BufReader},
    path::{Path, PathBuf},
    time::Duration,
};

fn options() -> Options {
    Options {
        path: std::env::var_os("ELYSIAN_TEST_CANDIDATE")
            .unwrap_or_else(|| env!("CARGO_BIN_EXE_elysian-candidate").into())
            .into(),
        args: vec!["__sqlite-worker".into()],
        identity: None,
        handshake_timeout: Duration::from_secs(5),
    }
}
fn fixture_options() -> Options {
    Options {
        path: std::env::current_exe().unwrap(),
        args: vec![
            "--exact".into(),
            "sqlite_process_fixture".into(),
            "--nocapture".into(),
        ],
        identity: None,
        handshake_timeout: Duration::from_millis(500),
    }
}
struct Directory(PathBuf);
impl Directory {
    fn new() -> Self {
        let mut bytes = [0; 16];
        getrandom::fill(&mut bytes).unwrap();
        let path = std::env::temp_dir().join(format!(
            "elysian-sqlite-{}",
            elysian_panel::tools::digest(&bytes)
        ));
        fs::create_dir(&path).unwrap();
        Self(path)
    }
}
impl Drop for Directory {
    fn drop(&mut self) {
        fs::remove_dir_all(&self.0).unwrap();
    }
}

#[test]
fn sqlite_process_fixture() {
    let mode = std::env::var("ELYSIAN_SQLITE_FILE").unwrap_or_default();
    if !mode.starts_with("fixture:") {
        return;
    }
    let mut input = BufReader::new(std::io::stdin());
    let mut line = String::new();
    if mode == "fixture:handshake-timeout" {
        input.read_line(&mut line).unwrap();
        std::process::exit(0);
    }
    if mode == "fixture:exit-before-ready" {
        std::process::exit(19);
    }
    println!("{{\"id\":0,\"type\":\"ready\"}}");
    std::io::stdout().flush().unwrap();
    input.read_line(&mut line).unwrap();
    if mode == "fixture:exit-pending" {
        std::process::exit(19);
    }
    if mode == "fixture:timeout" {
        while input.read_line(&mut line).unwrap() != 0 {
            line.clear();
        }
        std::process::exit(0);
    }
    if mode == "fixture:reordered" || mode == "fixture:partial-eof" {
        // 第一帧只写一半，等第二项请求后补完，覆盖 select 的读取取消。
        let id = if mode == "fixture:partial-eof" { 1 } else { 2 };
        print!("{{\"id\":{id},\"ok\":true,");
        std::io::stdout().flush().unwrap();
        line.clear();
        input.read_line(&mut line).unwrap();
        if mode == "fixture:partial-eof" {
            print!("\"value\":\"first\"}}");
            std::io::stdout().flush().unwrap();
            std::process::exit(0);
        }
        println!("\"value\":\"second\"}}");
        println!("{{\"id\":900,\"ok\":true,\"value\":\"unrequested\"}}");
        println!("{{\"id\":1,\"ok\":true,\"value\":\"first\"}}");
    } else if mode == "fixture:errno" {
        println!("{{\"id\":1,\"ok\":false,\"error\":\"denied\",\"code\":\"EACCES\"}}");
    }
    std::io::stdout().flush().unwrap();
    line.clear();
    let _ = input.read_line(&mut line);
    std::process::exit(0);
}

#[tokio::test]
async fn sqlite_parent_accepts_the_final_fragment_at_eof() {
    let worker = Worker::spawn(Path::new("fixture:partial-eof"), false, fixture_options())
        .await
        .unwrap();
    let (first, second) = tokio::join!(
        worker.request("probe", None, Duration::from_secs(5)),
        worker.request("probe", None, Duration::from_secs(5))
    );
    assert_eq!(first.unwrap(), "first");
    assert_eq!(second.unwrap_err().message, "SQLite 会话已中断");
    worker.close().await;
}

#[tokio::test]
async fn sqlite_timeout_interrupts_all_pending_requests() {
    let worker = Worker::spawn(Path::new("fixture:timeout"), false, fixture_options())
        .await
        .unwrap();
    let (first, second) = tokio::join!(
        worker.request("probe", None, Duration::from_millis(100)),
        worker.request("validate", None, Duration::from_secs(5))
    );
    assert_eq!(first.unwrap_err().message, "SQLite 操作超时，连接已中断");
    assert_eq!(second.unwrap_err().message, "SQLite 会话已中断");
    worker.close().await;
}

#[tokio::test]
async fn sqlite_close_interrupts_requests_and_all_callers_wait_for_cleanup() {
    let worker = Worker::spawn(Path::new("fixture:timeout"), false, fixture_options())
        .await
        .unwrap();
    let request = worker.request("probe", None, Duration::from_secs(5));
    let close = async {
        tokio::task::yield_now().await;
        tokio::join!(worker.close(), worker.close());
    };
    let (result, ()) = tokio::join!(request, close);
    assert_eq!(result.unwrap_err().message, "SQLite 会话已中断");
}

#[tokio::test]
async fn sqlite_parent_routes_partial_and_out_of_order_responses() {
    let worker = Worker::spawn(Path::new("fixture:reordered"), false, fixture_options())
        .await
        .unwrap();
    let (first, second) = tokio::join!(
        worker.request("probe", None, Duration::from_secs(3)),
        worker.request("probe", None, Duration::from_secs(3))
    );
    assert_eq!(first.unwrap(), "first");
    assert_eq!(second.unwrap(), "second");
    worker.close().await;
    worker.close().await;
    assert_eq!(
        worker
            .request("probe", None, Duration::from_secs(1))
            .await
            .unwrap_err()
            .message,
        "SQLite 会话已关闭"
    );
}

#[tokio::test]
async fn sqlite_parent_rejects_exit_timeout_and_propagates_errno() {
    for (mode, expected) in [
        ("exit-before-ready", "SQLite 进程启动失败"),
        ("handshake-timeout", "SQLite 进程启动超时"),
    ] {
        let result = Worker::spawn(
            Path::new(&format!("fixture:{mode}")),
            false,
            fixture_options(),
        )
        .await;
        assert_eq!(result.err().unwrap().message, expected);
    }
    for (mode, expected) in [
        ("exit-pending", "SQLite 会话已中断"),
        ("timeout", "SQLite 操作超时，连接已中断"),
        ("errno", "denied"),
    ] {
        let worker = Worker::spawn(
            Path::new(&format!("fixture:{mode}")),
            false,
            fixture_options(),
        )
        .await
        .unwrap();
        let error = worker
            .request("probe", None, Duration::from_millis(100))
            .await
            .unwrap_err();
        assert_eq!(error.message, expected);
        if mode == "errno" {
            assert_eq!(error.code.as_deref(), Some("EACCES"));
        }
        worker.close().await;
    }
}

#[tokio::test]
async fn sqlite_parent_creates_validates_exports_wal_and_reopens() {
    let directory = Directory::new();
    let file = directory.0.join("data.sqlite");
    let snapshot = directory.0.join("snapshot.sqlite");
    assert!(Worker::spawn(&file, false, options()).await.is_err());
    let worker = Worker::spawn(&file, true, options()).await.unwrap();
    assert_eq!(
        worker
            .request("init", None, Duration::from_secs(5))
            .await
            .unwrap()["tableCount"],
        0
    );
    let db = rusqlite::Connection::open(&file).unwrap();
    db.execute_batch("PRAGMA journal_mode=WAL; CREATE TABLE saved(value TEXT); INSERT INTO saved VALUES ('committed');").unwrap();
    assert_eq!(
        worker
            .request("probe", None, Duration::from_secs(5))
            .await
            .unwrap()["tableCount"],
        1
    );
    assert!(
        worker
            .request("export", Some(&snapshot), Duration::from_secs(5))
            .await
            .unwrap()["bytes"]
            .as_u64()
            .unwrap()
            > 0
    );
    let exported = rusqlite::Connection::open(&snapshot).unwrap();
    assert_eq!(
        exported
            .query_row("SELECT value FROM saved", [], |row| row.get::<_, String>(0))
            .unwrap(),
        "committed"
    );
    assert_eq!(
        worker
            .request("sql", None, Duration::from_secs(1))
            .await
            .unwrap_err()
            .message,
        "SQLite 操作无效"
    );
    assert!(
        worker
            .request("validate", None, Duration::from_secs(5))
            .await
            .is_ok()
    );
    worker.close().await;
    drop(exported);
    drop(db);
    let reopened = Worker::spawn(&file, false, options()).await.unwrap();
    assert_eq!(
        reopened
            .request("probe", None, Duration::from_secs(5))
            .await
            .unwrap()["tableCount"],
        1
    );
    reopened.close().await;
}

#[tokio::test]
async fn sqlite_parent_applies_configured_identity() {
    let uid = nix::unistd::getuid().as_raw();
    let gid = nix::unistd::getgid().as_raw();
    // 以 root 运行时切换到其他用户，否则只能切回自己的身份。
    let identity = if uid == 0 { (2001, 2001) } else { (uid, gid) };
    // 夹具用系统自带的 sh 报告自己的身份。降权后的用户必须能执行夹具程序，而构建目录（如 verify-rust.sh 的
    // 私有临时目录）未必允许该用户进入，所以这里不能像其他用例那样执行本测试程序。
    let configured = Options {
        path: Path::new("/bin/sh").to_path_buf(),
        args: vec![
            "-c".into(),
            r#"printf '{"id":0,"type":"ready"}\n'
read -r request
printf '{"id":1,"ok":true,"value":{"uid":%s,"gid":%s}}\n' "$(id -u)" "$(id -g)"
read -r request
"#
            .into(),
        ],
        identity: Some(identity),
        handshake_timeout: Duration::from_millis(500),
    };
    let worker = Worker::spawn(Path::new("identity"), false, configured)
        .await
        .unwrap();
    let actual = worker
        .request("probe", None, Duration::from_secs(1))
        .await
        .unwrap();
    assert_eq!(actual, json!({"uid":identity.0,"gid":identity.1}));
    worker.close().await;
}
