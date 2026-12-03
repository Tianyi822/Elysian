use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    fs,
    path::PathBuf,
    process::Command,
    sync::atomic::{AtomicU64, Ordering},
};

#[derive(Deserialize)]
struct Case {
    name: String,
    args: Vec<String>,
    files: BTreeMap<String, String>,
    #[serde(default, rename = "filesHex")]
    files_hex: BTreeMap<String, String>,
    outputs: Vec<String>,
    expected: Value,
}

struct Fixture(PathBuf);
impl Fixture {
    fn new() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let path = std::env::temp_dir().join(format!(
            "elysian-helper-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir(&path).unwrap();
        Self(path)
    }
}

fn helper() -> Command {
    Command::new(
        std::env::var_os("ELYSIAN_TEST_PLATFORM_HELPER")
            .unwrap_or_else(|| env!("CARGO_BIN_EXE_platform-helper").into()),
    )
}
impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn helper_receipts_match_frozen_go() {
    let cases: Vec<Case> = serde_json::from_str(include_str!("../../compat/helper.json")).unwrap();
    for case in cases {
        let fixture = Fixture::new();
        let root = fixture.0.to_str().unwrap();
        for (name, content) in case.files {
            fs::write(fixture.0.join(name), content).unwrap();
        }
        for (name, content) in case.files_hex {
            let bytes: Vec<_> = (0..content.len())
                .step_by(2)
                .map(|offset| u8::from_str_radix(&content[offset..offset + 2], 16).unwrap())
                .collect();
            fs::write(fixture.0.join(name), bytes).unwrap();
        }
        let output = helper()
            .args(case.args.iter().map(|arg| arg.replace("{root}", root)))
            .output()
            .unwrap();
        let files: BTreeMap<_, _> = case
            .outputs
            .iter()
            .map(|name| {
                let value = match fs::read_to_string(fixture.0.join(name)) {
                    Ok(text) => Value::String(text),
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => Value::Null,
                    Err(error) => panic!("{} output {name}: {error}", case.name),
                };
                (name, value)
            })
            .collect();
        let receipt = json!({
            "exitCode": output.status.code(),
            "stdout": String::from_utf8(output.stdout).unwrap().replace(root, "{root}"),
            "stderr": String::from_utf8(output.stderr).unwrap().replace(root, "{root}"),
            "files": files,
        });
        println!("helper-receipt {} {receipt}", case.name);
        assert_eq!(receipt, case.expected, "{}", case.name);
    }
}

#[test]
fn file_limits_permissions_and_raw_environment_are_preserved() {
    use std::os::unix::fs::PermissionsExt;
    let fixture = Fixture::new();
    let input = fixture.0.join("input");
    let output = fixture.0.join("output");
    fs::write(&input, [vec![b' '; 4 << 20], vec![b' ']].concat()).unwrap();
    let result = helper().arg("validate").arg(&input).output().unwrap();
    assert_eq!(result.status.code(), Some(1));
    assert_eq!(result.stderr, "Caddy 配置响应超过 4 MiB\n".as_bytes());
    fs::write(&input, vec![b' '; (256 << 10) + 1]).unwrap();
    let result = helper()
        .arg("env-write")
        .arg(&input)
        .arg("/run/caddy.sock")
        .arg(&output)
        .output()
        .unwrap();
    assert_eq!(result.status.code(), Some(1));
    assert!(!output.exists());
    fs::write(
        &input,
        b"# retain \xff\xfe bytes\nELYSIAN_CADDY_SOCKET=/run/old.sock\n",
    )
    .unwrap();
    assert!(
        helper()
            .arg("env-write")
            .arg(&input)
            .arg("/run/caddy.sock")
            .arg(&output)
            .status()
            .unwrap()
            .success()
    );
    assert_eq!(
        fs::read(&output).unwrap(),
        b"# retain \xff\xfe bytes\nELYSIAN_CADDY_SOCKET=/run/caddy.sock\n"
    );
    fs::remove_file(&output).unwrap();
    fs::write(&input, "{}").unwrap();
    assert!(
        helper()
            .arg("connect")
            .arg(&input)
            .arg("/run/caddy.sock")
            .arg(&output)
            .status()
            .unwrap()
            .success()
    );
    assert_eq!(
        fs::metadata(&output).unwrap().permissions().mode() & 0o777,
        0o600
    );
}

#[test]
fn socket_cleanup_rechecks_owner_and_listener() {
    use std::os::unix::{fs::symlink, net::UnixListener};
    let base = fs::canonicalize("/tmp").unwrap();
    let root = base.join(format!("elysian-socket-{}", std::process::id()));
    fs::create_dir(&root).unwrap();
    let fixture = Fixture(root);
    let socket = fixture.0.join("admin.sock");
    let listener = UnixListener::bind(&socket).unwrap();
    let active = helper()
        .arg("remove-stale-socket")
        .arg(&socket)
        .output()
        .unwrap();
    assert_eq!(active.status.code(), Some(1));
    assert!(socket.exists());
    drop(listener);
    let stale = helper()
        .arg("remove-stale-socket")
        .arg(&socket)
        .output()
        .unwrap();
    if nix::unistd::getuid().is_root() {
        assert!(
            stale.status.success(),
            "{}",
            String::from_utf8_lossy(&stale.stderr)
        );
        assert!(!socket.exists());
    } else {
        assert_eq!(stale.status.code(), Some(1));
        assert!(socket.exists());
    }
    let link = fixture.0.join("link");
    symlink(&fixture.0, &link).unwrap();
    let linked = helper()
        .arg("remove-stale-socket")
        .arg(link.join("missing.sock"))
        .output()
        .unwrap();
    assert_eq!(linked.status.code(), Some(1));
    assert_eq!(
        linked.stderr,
        "残留 socket 路径不能经过符号链接\n".as_bytes()
    );
    let file = fixture.0.join("file");
    fs::write(&file, "keep").unwrap();
    assert!(
        !helper()
            .arg("remove-stale-socket")
            .arg(&file)
            .output()
            .unwrap()
            .status
            .success()
    );
    assert_eq!(fs::read(&file).unwrap(), b"keep");
}

#[test]
fn wait_checks_semantic_json_and_total_deadline() {
    use std::{
        io::{Read, Write},
        net::TcpListener,
        thread,
        time::{Duration, Instant},
    };
    let fixture = Fixture::new();
    let expected = fixture.0.join("expected");
    let output = fixture.0.join("response");
    fs::write(&expected, r#"{"a":1,"b":2}"#).unwrap();
    for (delay, budget, accepted) in [(0, "5", true), (300, "0.05", false)] {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        listener.set_nonblocking(true).unwrap();
        let server = thread::spawn(move || {
            let deadline = Instant::now() + Duration::from_secs(6);
            while Instant::now() < deadline {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        stream
                            .set_read_timeout(Some(Duration::from_secs(1)))
                            .unwrap();
                        let mut request = Vec::new();
                        let mut byte = [0];
                        while !request.ends_with(b"\r\n\r\n") && request.len() < 8192 {
                            if stream.read(&mut byte).unwrap_or(0) == 0 {
                                return;
                            }
                            request.push(byte[0]);
                        }
                        assert!(request.starts_with(b"GET /config/ HTTP/1.1\r\n"));
                        thread::sleep(Duration::from_millis(delay));
                        let _ = stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 15\r\nConnection: close\r\n\r\n{\"b\":2,\"a\":1.0}");
                        return;
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(2))
                    }
                    Err(error) => panic!("{error}"),
                }
            }
        });
        let start = Instant::now();
        let response = helper()
            .arg("wait")
            .arg(format!("tcp:{address}"))
            .arg(&output)
            .arg(&expected)
            .args(["10", "0.1", budget])
            .output()
            .unwrap();
        assert_eq!(
            response.status.success(),
            accepted,
            "{}",
            String::from_utf8_lossy(&response.stderr)
        );
        if !accepted {
            assert!(start.elapsed() < Duration::from_secs(1));
        }
        server.join().unwrap();
    }
}

#[cfg(target_os = "linux")]
#[test]
fn wait_timeout_reaps_the_curl_process_group() {
    use std::{
        os::unix::fs::PermissionsExt,
        time::{Duration, Instant},
    };
    let fixture = Fixture::new();
    let curl = fixture.0.join("curl");
    fs::write(
        &curl,
        "#!/bin/sh\nsleep 10 &\nprintf '%s' \"$!\" > \"$ELYSIAN_FIXTURE_PID\"\nwait\n",
    )
    .unwrap();
    fs::set_permissions(&curl, fs::Permissions::from_mode(0o700)).unwrap();
    let pid = fixture.0.join("child.pid");
    let path = format!("{}:/usr/bin:/bin", fixture.0.display());
    let start = Instant::now();
    let response = helper()
        .env("PATH", path)
        .env("ELYSIAN_FIXTURE_PID", &pid)
        .arg("wait")
        .arg("tcp:localhost:2019")
        .arg(fixture.0.join("response"))
        .args(["", "1", "0", "0.2"])
        .output()
        .unwrap();
    assert_eq!(response.status.code(), Some(1));
    assert!(start.elapsed() < Duration::from_secs(1));
    let pid = fs::read_to_string(pid).unwrap();
    let process = PathBuf::from(format!("/proc/{pid}/stat"));
    let until = Instant::now() + Duration::from_secs(1);
    loop {
        match fs::read_to_string(&process) {
            Ok(text) if text.contains(") Z ") => break,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => break,
            _ if Instant::now() < until => std::thread::sleep(Duration::from_millis(5)),
            other => panic!("curl child survived timeout: {other:?}"),
        }
    }
}
