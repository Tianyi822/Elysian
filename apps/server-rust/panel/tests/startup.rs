use serde_json::{Value, json};
use std::{
    fs,
    io::{Read, Write},
    net::{Ipv4Addr, SocketAddr, TcpListener, TcpStream},
    os::unix::fs::{PermissionsExt, symlink},
    path::{Path, PathBuf},
    process::{Child, Command, Output, Stdio},
    thread::sleep,
    time::{Duration, Instant},
};

const WEBSITE_CERTIFICATE_FINGERPRINT: &str = "17:7E:1A:28:78:79:4A:6B:EC:DF:B5:9A:00:B0:24:96:C7:02:50:1D:CF:4F:24:BC:83:DF:30:8C:5B:34:A7:20";
const WEBSITE_CERTIFICATE: &str = "
-----BEGIN CERTIFICATE-----
MIIBgTCCASegAwIBAgICAlgwCgYIKoZIzj0EAwIwFDESMBAGA1UEAwwJc2l0ZS50
ZXN0MB4XDTI2MTIwMTA2MzYwM1oXDTI3MTIwMTA2MzYwM1owFDESMBAGA1UEAwwJ
c2l0ZS50ZXN0MFkwEwYHKoZIzj0CAQYIKoZIzj0DAQcDQgAEIm+AhFlWqEP5cvwj
7V7TE89klrxrMSc0vpJ0jdvlQswlcTMuZpJD4BgJwwqEpRIjatLJFjp6229U6Oj5
80R/EqNpMGcwHQYDVR0OBBYEFHSYs1DBau+w5jmhLHJ6m1XR4KvtMB8GA1UdIwQY
MBaAFHSYs1DBau+w5jmhLHJ6m1XR4KvtMA8GA1UdEwEB/wQFMAMBAf8wFAYDVR0R
BA0wC4IJc2l0ZS50ZXN0MAoGCCqGSM49BAMCA0gAMEUCIFr3wuuxLtBEClnXMHpA
4JtyFDSGfzozwwFjHvu8pVsBAiEAnyvestCAMVd4stLtqvBNZpj4qMTMz8tlBM7F
x72Nwo4=
-----END CERTIFICATE-----
";

struct Fixture(PathBuf);

impl Fixture {
    fn new() -> Self {
        let mut id = [0; 16];
        getrandom::fill(&mut id).unwrap();
        let root =
            std::env::temp_dir().join(format!("elysian-startup-{:032x}", u128::from_ne_bytes(id),));
        fs::create_dir(&root).unwrap();
        Self(root)
    }

    fn panel(&self) -> Command {
        let panel = std::env::var_os("ELYSIAN_TEST_PANEL")
            .unwrap_or_else(|| env!("CARGO_BIN_EXE_elysian").into());
        let mut command = Command::new(panel);
        command.env_clear().env("HOME", &self.0);
        command
    }

    fn output(&self, command: &str) -> Output {
        self.panel().arg(command).output().unwrap()
    }

    fn network(&self) -> PathBuf {
        self.0.join(".Elysian/config/panel-network.json")
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn installed_entry_accepts_existing_network_files_and_rejects_corruption() {
    let fixture = Fixture::new();
    let output = fixture.output("panel-ports");
    assert!(output.status.success());
    assert_eq!(output.stdout, b"48100 48101\n");
    assert!(!fixture.network().exists());

    assert!(fixture.output("panel-init").status.success());
    let file = fixture.network();
    assert_eq!(file.metadata().unwrap().permissions().mode() & 0o777, 0o600);
    let value: Value = serde_json::from_slice(&fs::read(&file).unwrap()).unwrap();
    assert_eq!(value, json!({"frontendPort":48100,"backendPort":48101}));

    fs::write(
        &file,
        br#"{"FrontendPort":7,"frontendPort":58100,"frontendPort":null,"BACKENDPORT":58101}"#,
    )
    .unwrap();
    let output = fixture.output("panel-ports");
    assert!(output.status.success());
    assert_eq!(output.stdout, b"58100 58101\n");
    for data in [
        r#"{"frontendPort":58100,"backendPort":58100}"#,
        r#"{"frontendPort":65536,"backendPort":58101}"#,
        r#"{"frontendPort":0,"backendPort":58101}"#,
        r#"{"frontendPort":-1,"backendPort":58101}"#,
        r#"{"frontendPort":58100.0,"backendPort":58101}"#,
        r#"{"frontendPort":"58100","backendPort":58101}"#,
        r#"{"frontendPort":58100,"backendPort":58101,"frontend_port":1}"#,
        r#"{"frontendPort":58100,"backendPort":58101}{}"#,
        r#"{"backendPort":58101}"#,
        "null",
    ] {
        fs::write(&file, data).unwrap();
        let output = fixture.output("panel-init");
        assert_eq!(output.status.code(), Some(1), "{data}");
        assert_eq!(fs::read_to_string(&file).unwrap(), data);
    }
}

#[test]
fn release_and_ely_version_entry_points_share_build_identity() {
    let fixture = Fixture::new();
    let release = fixture.output("release-info");
    assert!(release.status.success());
    let value: Value = serde_json::from_slice(&release.stdout).unwrap();
    assert_eq!(value["runtime"], "rust");
    assert_eq!(value["os"], std::env::consts::OS);
    let arch = match std::env::consts::ARCH {
        "aarch64" => "arm64",
        "x86_64" => "amd64",
        arch => arch,
    };
    assert_eq!(value["arch"], arch);
    let cli = fixture.0.join("ely");
    symlink(Path::new(fixture.panel().get_program()), &cli).unwrap();
    let output = Command::new(cli).arg("--version").output().unwrap();
    assert!(output.status.success());
    assert_eq!(
        String::from_utf8(output.stdout).unwrap(),
        format!(
            "Elysian CLI（ely）\n版本：{}\n构建时间：{}\n",
            value["commit"].as_str().unwrap(),
            value["buildTime"].as_str().unwrap()
        )
    );
}

#[test]
fn conflicting_modes_fail_before_initializing_state() {
    let fixture = Fixture::new();
    let output = fixture
        .panel()
        .env("ELYSIAN_DOCKER", "1")
        .env("ELYSIAN_BARE_METAL", "1")
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(1));
    assert!(!fixture.0.join(".Elysian").exists());
}

#[test]
fn password_reset_preserves_username_and_rejects_unconfirmed_input() {
    let fixture = Fixture::new();
    let config = fixture.network().parent().unwrap().to_owned();
    fs::create_dir_all(&config).unwrap();
    let file = config.join("panel-credentials.json");
    let old = json!({
        "version":1,"username":"sumire","passwordHash":"fixture",
        "passwordChangedAt":"2099-12-01T00:00:00.005Z"
    });
    fs::write(&file, old.to_string()).unwrap();
    fs::set_permissions(&file, fs::Permissions::from_mode(0o600)).unwrap();
    let ely = fixture.0.join("ely");
    symlink(Path::new(fixture.panel().get_program()), &ely).unwrap();
    let mut cli = Command::new(ely);
    cli.env_clear()
        .env("ELYSIAN_PANEL_HOME", fixture.0.join(".Elysian"))
        .env("HOME", fixture.0.join("unrelated"));
    for input in [
        &b"fixture-secret\nmismatched\n"[..],
        &b"fixture-secret\n"[..],
    ] {
        assert_eq!(
            reset_with_input(&mut fixture.panel(), input).status.code(),
            Some(1)
        );
        let record: Value = serde_json::from_slice(&fs::read(&file).unwrap()).unwrap();
        assert_eq!(record, old);
    }

    let receipt = reset_with_input(&mut cli, b"fixture-secret\r\nfixture-secret");
    assert!(receipt.status.success());
    let output = String::from_utf8(receipt.stdout).unwrap();
    assert!(output.contains("管理员：sumire"));
    assert!(!output.contains("fixture-secret"));
    let record: Value = serde_json::from_slice(&fs::read(&file).unwrap()).unwrap();
    assert_eq!(record["username"], "sumire");
    assert_eq!(record["passwordChangedAt"], "2099-12-01T00:00:00.006Z");
    assert!(
        record["passwordHash"]
            .as_str()
            .unwrap()
            .starts_with("scrypt:16384:8:1:")
    );
    let audit =
        fs::read_to_string(fixture.0.join(".Elysian/logs/panel-password-audit.jsonl")).unwrap();
    assert!(!audit.contains("fixture-secret"));
    let rows: Vec<Value> = audit
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(rows.len(), 3);
    assert_eq!(rows[0]["result"], "failure");
    assert_eq!(rows[1]["result"], "failure");
    assert_eq!(rows[2]["source"], "cli-resetpwd");
    assert_eq!(rows[2]["result"], "success");
}

fn reset_with_input(command: &mut Command, bytes: &[u8]) -> Output {
    let mut child = command
        .arg("resetpwd")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(bytes).unwrap();
    child.wait_with_output().unwrap()
}

#[test]
fn interactive_reset_hides_input_and_restores_tty_on_cancel() {
    use nix::{
        pty::openpty,
        sys::termios::{self, LocalFlags, SpecialCharacterIndices},
    };
    let fixture = Fixture::new();
    let pty = openpty(None, None).unwrap();
    let before = termios::tcgetattr(&pty.master).unwrap();
    assert!(before.local_flags.contains(LocalFlags::ECHO));
    let mut terminal = fs::File::from(pty.master);
    let mut cli = Serving(
        fixture
            .panel()
            .arg("resetpwd")
            .stdin(Stdio::from(pty.slave))
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    let deadline = Instant::now() + Duration::from_secs(4);
    while termios::tcgetattr(&terminal)
        .unwrap()
        .local_flags
        .contains(LocalFlags::ECHO)
    {
        assert!(
            Instant::now() < deadline,
            "password prompt did not disable echo"
        );
        sleep(Duration::from_millis(10));
    }
    terminal.write_all(b"secret-typed\x03").unwrap();
    wait_exit(&mut cli.0);
    assert_eq!(cli.0.try_wait().unwrap().unwrap().code(), Some(1));
    let after = termios::tcgetattr(&terminal).unwrap();
    assert_eq!(after.input_flags, before.input_flags);
    assert_eq!(after.output_flags, before.output_flags);
    assert_eq!(after.control_flags, before.control_flags);
    // The kernel can mark pending canonical input when leaving raw mode.
    assert_eq!(
        after.local_flags - LocalFlags::PENDIN,
        before.local_flags - LocalFlags::PENDIN
    );
    for index in [
        SpecialCharacterIndices::VMIN,
        SpecialCharacterIndices::VTIME,
    ] {
        assert_eq!(
            after.control_chars[index as usize],
            before.control_chars[index as usize]
        );
    }
    assert!(
        !fixture
            .0
            .join(".Elysian/config/panel-credentials.json")
            .exists()
    );
    let mut output = String::new();
    cli.0
        .stdout
        .take()
        .unwrap()
        .read_to_string(&mut output)
        .unwrap();
    assert!(output.contains("已取消"));
    assert!(!output.contains("secret-typed"));
}

#[test]
fn bare_metal_startup_serves_both_ports_and_creates_credentials_only_once() {
    if !elysian_panel::http::Assets::embedded().contains_index() {
        return;
    }
    let fixture = Fixture::new();
    let front = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let back = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let front_addr = front.local_addr().unwrap();
    let back_addr = back.local_addr().unwrap();
    let ports = json!({"frontendPort": front_addr.port(), "backendPort": back_addr.port()});
    fs::create_dir_all(fixture.network().parent().unwrap()).unwrap();
    fs::write(fixture.network(), ports.to_string()).unwrap();
    drop((front, back));

    let launch = || {
        Serving(
            fixture
                .panel()
                .env("ELYSIAN_BARE_METAL", "1")
                .env("ELYSIAN_LISTEN_HOST", "not-used-for-bare-metal")
                .env("ELYSIAN_COOKIE_SECURE", "1")
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .unwrap(),
        )
    };
    let mut first = launch();
    wait_for_health(front_addr);
    let health = |addr| {
        let response = request(addr, Some(&addr.to_string()), "GET", "/api/health", "").unwrap();
        assert!(response.starts_with("HTTP/1.1 200 "));
        serde_json::from_str::<Value>(response.split_once("\r\n\r\n").unwrap().1).unwrap()
    };
    assert_eq!(health(front_addr), health(back_addr));
    assert_eq!(health(front_addr)["ports"], ports);
    let foreign = request(front_addr, Some("panel.example"), "GET", "/api/health", "").unwrap();
    assert!(foreign.starts_with("HTTP/1.1 403 "));
    let static_page = request(front_addr, None, "GET", "/settings", "").unwrap();
    assert!(static_page.starts_with("HTTP/1.1 200 "));
    assert!(static_page.contains("<title>Elysian</title>"));

    let file = fixture.0.join(".Elysian/config/panel-credentials.json");
    let credentials = fs::read(&file).unwrap();
    let record: Value = serde_json::from_slice(&credentials).unwrap();
    assert_eq!(record["username"], "admin");
    assert_eq!(file.metadata().unwrap().permissions().mode() & 0o777, 0o600);
    let banner = first.stop();
    let password = banner
        .lines()
        .find_map(|line| line.strip_prefix("初始密码："))
        .unwrap();
    assert_eq!(password.len(), 16);

    let mut second = launch();
    wait_for_health(back_addr);
    assert_eq!(fs::read(&file).unwrap(), credentials);
    let payload = json!({"username":"admin","password":password}).to_string();
    let external_host = format!("192.0.2.20:{}", front_addr.port());
    let login = request(
        front_addr,
        Some(&external_host),
        "POST",
        "/api/auth/login",
        &payload,
    )
    .unwrap();
    assert!(login.starts_with("HTTP/1.1 200 "));
    assert!(login.lines().any(|line| {
        line.starts_with("set-cookie: elysian_session=") && line.contains("; Secure")
    }));
    assert!(!second.stop().contains("初始密码："));

    fs::write(&file, b"broken credential file").unwrap();
    let mut bad = launch();
    wait_exit(&mut bad.0);
    assert_eq!(bad.0.try_wait().unwrap().unwrap().code(), Some(1));
    assert_eq!(fs::read(&file).unwrap(), b"broken credential file");
}

struct Serving(Child);

impl Serving {
    fn stop(&mut self) -> String {
        nix::sys::signal::kill(
            nix::unistd::Pid::from_raw(self.0.id() as i32),
            nix::sys::signal::Signal::SIGTERM,
        )
        .unwrap();
        wait_exit(&mut self.0);
        assert!(self.0.try_wait().unwrap().unwrap().success());
        let mut stdout = String::new();
        self.0
            .stdout
            .take()
            .unwrap()
            .read_to_string(&mut stdout)
            .unwrap();
        stdout
    }
}

impl Drop for Serving {
    fn drop(&mut self) {
        if matches!(self.0.try_wait(), Ok(None)) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
}

fn wait_exit(child: &mut Child) {
    let deadline = Instant::now() + Duration::from_secs(12);
    while child.try_wait().unwrap().is_none() {
        assert!(Instant::now() < deadline, "panel did not exit");
        sleep(Duration::from_millis(20));
    }
}

fn wait_for_health(addr: SocketAddr) {
    let deadline = Instant::now() + Duration::from_secs(8);
    while !request(addr, None, "GET", "/api/health", "")
        .is_ok_and(|response| response.starts_with("HTTP/1.1 200 "))
    {
        assert!(Instant::now() < deadline, "panel did not start");
        sleep(Duration::from_millis(20));
    }
}

fn request(
    addr: SocketAddr,
    host: Option<&str>,
    method: &str,
    path: &str,
    body: &str,
) -> std::io::Result<String> {
    request_with_cookie(addr, host, method, path, body, None)
}

fn request_with_cookie(
    addr: SocketAddr,
    host: Option<&str>,
    method: &str,
    path: &str,
    body: &str,
    cookie: Option<&str>,
) -> std::io::Result<String> {
    let address = addr.to_string();
    let host = host.unwrap_or(&address);
    let mut connection = TcpStream::connect_timeout(&addr, Duration::from_secs(1))?;
    connection.set_read_timeout(Some(Duration::from_secs(4)))?;
    let cookie = cookie.map_or_else(String::new, |cookie| format!("Cookie: {cookie}\r\n"));
    write!(
        connection,
        "{method} {path} HTTP/1.1\r\nHost: {host}\r\nOrigin: http://{host}\r\nConnection: close\r\n{cookie}Content-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
        body.len(),
    )?;
    let mut response = String::new();
    connection.read_to_string(&mut response)?;
    Ok(response)
}

#[test]
fn installed_agent_uses_configured_pool_and_retains_batch_across_restart() {
    if !elysian_panel::http::Assets::embedded().contains_index() {
        return;
    }
    let fixture = Fixture::new();
    let engine = AgentEngine::start();
    let front = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let back = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let addr = front.local_addr().unwrap();
    let back_addr = back.local_addr().unwrap();
    let root = fixture.0.join(".Elysian");
    let config = root.join("config/agent/runtime.json");
    fs::create_dir_all(config.parent().unwrap()).unwrap();
    fs::create_dir_all(root.join("state")).unwrap();
    fs::write(
        fixture.network(),
        json!({"frontendPort":addr.port(),"backendPort":back_addr.port()}).to_string(),
    )
    .unwrap();
    fs::write(&config, br#"{"version":1,"concurrency":5}"#).unwrap();
    drop((front, back));
    let launch = || {
        Serving(
            fixture
                .panel()
                .env("ELYSIAN_BARE_METAL", "1")
                .env("ELYSIAN_DOCKER_SOCKET", &engine.path)
                .env("ELYSIAN_CADDY_SOCKET", &engine.path)
                .env("ELYSIAN_DOCKER_MOUNT_ROOT", "/srv/agent-test")
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .unwrap(),
        )
    };

    let mut invalid = launch();
    wait_exit(&mut invalid.0);
    assert_eq!(invalid.0.try_wait().unwrap().unwrap().code(), Some(1));
    assert!(!root.join("data/harness.sqlite").exists());
    fs::write(config, br#"{"version":1,"concurrency":1}"#).unwrap();

    let epoch = "2026-10-02T06:00:00.000Z";
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64;
    let fetched = time::OffsetDateTime::now_utc()
        .format(&time::format_description::well_known::Rfc3339)
        .unwrap();
    let release = |version, image| json!({"version":version,"image":image,"maintenance":"maintained","checkedAt":"2026-10-02"});
    let cached_catalog = json!({
        "catalog": {
            "java": [json!({"version":"21"}), release("21+35", "eclipse-temurin:21_35-jre")],
            "node": [release("22.15.2", "node:22.15.2")],
            "go": [release("1.25.8", "golang:1.25.8")],
            "python": [release("3.13.1", "python:3.13.1-slim")],
        },
        "fetchedAt": fetched, "stale": false, "detail": null,
    });
    let running_id = "a".repeat(64);
    let missing_id = "b".repeat(64);
    let website_registry = json!([
        {"id":"site-one","kind":"html","name":"First","containerId":running_id,"containerName":"fixture",
         "port":18080,"accessMode":"domain","domain":"site.test","deployCommand":"start",
         "certificate":{"issuer":"CN=site.test","notAfter":"2027-12-01T06:36:03Z","fingerprint256":WEBSITE_CERTIFICATE_FINGERPRINT,"ref":"fixture-private-reference"},
         "currentRelease":{"id":"release-one","containerId":"stale","containerName":"stale","command":"stale"},
         "previousRelease":{"id":"release-old","containerId":"keep"}},
        {"id":"site-two","kind":"node","name":"Second","containerId":missing_id,
         "port":18081,"accessMode":"domain","domain":"drift.test"},
        {"id":"site-three","kind":"go","name":"Direct","port":18082,"accessMode":"direct","domain":"direct.test"}
    ]);
    for (path, body) in [
        (
            "config/panel-credentials.json",
            json!({"version":1,"username":"fixture","passwordHash":"unused","passwordChangedAt":epoch}),
        ),
        (
            "state/panel-sessions.json",
            json!({"version":1,"sessions":[{"id":"batch-fixture","createdAt":now,"lastUsedAt":now,"pwdEpoch":epoch}]}),
        ),
        ("state/website-runtime-catalog.json", cached_catalog),
        ("config/websites.json", website_registry.clone()),
    ] {
        let file = root.join(path);
        fs::write(&file, body.to_string()).unwrap();
        fs::set_permissions(file, fs::Permissions::from_mode(0o600)).unwrap();
    }
    let send = |method: &str, path: &str, body: &str| {
        request_with_cookie(
            addr,
            None,
            method,
            path,
            body,
            Some("elysian_session=batch-fixture"),
        )
        .unwrap()
    };
    let parse = |response: &str| {
        serde_json::from_str::<Value>(response.split_once("\r\n\r\n").unwrap().1).unwrap()
    };
    let mut panel = launch();
    wait_for_health(addr);
    let websites = send("GET", "/api/websites", "");
    assert!(websites.starts_with("HTTP/1.1 200 "), "{websites}");
    let projects = parse(&websites);
    assert_eq!(
        projects["proxy"],
        json!({"state":"active","detail":"1 个站点的路由未下发"})
    );
    let rows = projects["projects"].as_array().unwrap();
    assert_eq!(
        rows.iter()
            .map(|row| row["id"].as_str().unwrap())
            .collect::<Vec<_>>(),
        ["site-one", "site-two", "site-three"]
    );
    assert_eq!(rows[0]["runState"], "running");
    assert_eq!(rows[0]["pid"], 4242);
    assert_eq!(rows[0]["routeApplied"], true);
    assert_eq!(
        rows[0]["certificate"],
        json!({"issuer":"CN=site.test","notAfter":"2027-12-01T06:36:03Z","fingerprint256":WEBSITE_CERTIFICATE_FINGERPRINT,"applied":true})
    );
    assert_eq!(rows[0]["currentRelease"]["containerId"], running_id);
    assert_eq!(rows[0]["currentRelease"]["containerName"], "fixture");
    assert_eq!(rows[0]["currentRelease"]["command"], "start");
    assert_eq!(rows[0]["previousRelease"]["containerId"], "keep");
    assert_eq!(rows[1]["runState"], "stopped");
    assert_eq!(rows[1]["containerId"], missing_id);
    assert!(rows[1]["pid"].is_null());
    assert_eq!(rows[1]["routeApplied"], false);
    assert_eq!(rows[2]["routeApplied"], false);
    assert!(rows[2]["certificate"].is_null());
    assert!(!websites.contains("fixture-private-reference"));
    assert!(!websites.contains("BEGIN CERTIFICATE"));

    let registry = root.join("config/websites.json");
    let mut corrupt = website_registry.clone();
    corrupt[0]["containerId"] = json!("../../invalid");
    fs::write(&registry, corrupt.to_string()).unwrap();
    let invalid = send("GET", "/api/websites", "");
    assert!(invalid.starts_with("HTTP/1.1 400 "), "{invalid}");
    assert_eq!(parse(&invalid)["error"], "容器 ID 无效");
    fs::write(&registry, website_registry.to_string()).unwrap();
    fs::set_permissions(&registry, fs::Permissions::from_mode(0o644)).unwrap();
    let untrusted = send("GET", "/api/websites", "");
    assert!(untrusted.starts_with("HTTP/1.1 500 "), "{untrusted}");
    assert_eq!(parse(&untrusted)["error"], "网站登记文件权限或内容无效");
    fs::set_permissions(registry, fs::Permissions::from_mode(0o600)).unwrap();
    let runtimes = send("GET", "/api/websites/runtimes", "");
    assert!(runtimes.starts_with("HTTP/1.1 200 "), "{runtimes}");
    assert!(runtimes.contains("\r\ncache-control: no-store\r\n"));
    let report = parse(&runtimes);
    assert_eq!(
        report["catalog"]["java"],
        json!([release("21.0.0+35", "eclipse-temurin:21_35-jre")])
    );
    assert_eq!(report["fetchedAt"], fetched);
    assert_eq!(report["stale"], false);
    let info = parse(&send("GET", "/api/agent/runtime", ""));
    assert_eq!(info["limits"]["concurrency"], 1);
    assert_eq!(info["batch"]["available"], true, "{info}");
    let body = r#"{"requestId":"restart-fixture","kind":"tool-batch","steps":[{"tool":"docker_images_list"},{"tool":"docker_policy_view"}]}"#;
    let submit = send("POST", "/api/agent/runs", body);
    assert!(
        submit.starts_with("HTTP/1.1 202 "),
        "{}",
        submit.lines().next().unwrap()
    );
    let initial = parse(&submit);
    let id = initial["id"].as_str().unwrap();
    let run = format!("/api/agent/runs/{id}");
    let deadline = Instant::now() + Duration::from_secs(8);
    loop {
        let result = parse(&send("GET", &run, ""));
        if result["status"] == "succeeded" {
            break;
        }
        assert!(
            matches!(result["status"].as_str(), Some("queued" | "running")),
            "{result}"
        );
        assert!(Instant::now() < deadline, "batch did not finish");
        sleep(Duration::from_millis(20));
    }
    let calls = parse(&send("GET", &format!("{run}/calls"), ""));
    assert_eq!(calls["items"][0]["result"], json!([]));
    assert_eq!(calls["items"][1]["result"]["mount_root"], "/srv/agent-test");
    panel.stop();

    let mut restarted = launch();
    wait_for_health(addr);
    assert_eq!(parse(&send("GET", "/api/websites/", "")), projects);
    assert_eq!(parse(&send("GET", "/api/websites/runtimes", "")), report);
    let retry = send("POST", "/api/agent/runs", body);
    assert!(retry.starts_with("HTTP/1.1 200 "));
    assert_eq!(parse(&retry)["id"], id);
    assert_eq!(parse(&retry)["status"], "succeeded");
    assert_eq!(parse(&send("GET", &format!("{run}/calls"), "")), calls);
    restarted.stop();
}

struct AgentEngine {
    path: PathBuf,
    stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
    task: Option<std::thread::JoinHandle<()>>,
}

impl AgentEngine {
    fn start() -> Self {
        use std::{
            io::{BufRead, BufReader, ErrorKind},
            os::unix::net::UnixListener,
            sync::{
                Arc,
                atomic::{AtomicBool, Ordering},
            },
        };
        let mut bytes = [0u8; 12];
        getrandom::fill(&mut bytes).unwrap();
        let name = bytes
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect::<String>();
        let dir = Path::new("/tmp").join(format!("ely-agent-engine-{name}"));
        fs::create_dir(&dir).unwrap();
        let path = dir.join("engine.sock");
        let listener = UnixListener::bind(&path).unwrap();
        listener.set_nonblocking(true).unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let ending = stop.clone();
        let task = std::thread::spawn(move || {
            while !ending.load(Ordering::Acquire) {
                match listener.accept() {
                    Ok((mut socket, _)) => {
                        // macOS can inherit O_NONBLOCK on the accepted descriptor.
                        socket.set_nonblocking(false).unwrap();
                        socket
                            .set_read_timeout(Some(Duration::from_secs(1)))
                            .unwrap();
                        let mut input = BufReader::new(&mut socket);
                        let mut line = String::new();
                        if input.read_line(&mut line).unwrap() == 0 {
                            continue;
                        }
                        let uri = line.split_ascii_whitespace().nth(1).unwrap().to_owned();
                        loop {
                            line.clear();
                            if input.read_line(&mut line).unwrap() == 0 || line == "\r\n" {
                                break;
                            }
                        }
                        let (status, body) = match uri.as_str() {
                            "/v1.41/version" => ("200 OK", json!({"ApiVersion":"1.52"})),
                            "/v1.41/containers/json?all=1" | "/v1.41/images/json" => {
                                ("200 OK", json!([]))
                            }
                            "/config/" => {
                                let route = |domain, dial| json!({"match":[{"host":[domain]}],"handle":[{"handler":"reverse_proxy","upstreams":[{"dial":dial}]}]});
                                (
                                    "200 OK",
                                    json!({"apps":{
                                        "http":{"servers":{"elysian":{"listen":[":443"],"routes":[
                                            route("site.test", "127.0.0.1:18080"),
                                            route("drift.test", "127.0.0.1:19999"),
                                            route("direct.test", "127.0.0.1:18082"),
                                        ]}}},
                                        "tls":{"certificates":{"load_pem":[{"certificate": WEBSITE_CERTIFICATE.trim()}]}}
                                    }}),
                                )
                            }
                            path if path
                                == format!("/v1.41/containers/{}/json", "a".repeat(64)) =>
                            {
                                (
                                    "200 OK",
                                    json!({"Id":"a".repeat(64),"State":{"Running":true,"Pid":4242}}),
                                )
                            }
                            path if path
                                == format!("/v1.41/containers/{}/json", "b".repeat(64)) =>
                            {
                                ("404 Not Found", json!({"message":"not found"}))
                            }
                            _ => panic!("unexpected Docker probe: {uri}"),
                        };
                        let body = body.to_string();
                        let _ = write!(
                            socket,
                            "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                            body.len()
                        );
                    }
                    Err(error) if error.kind() == ErrorKind::WouldBlock => {
                        sleep(Duration::from_millis(3))
                    }
                    Err(error) => panic!("fixture listener: {error}"),
                }
            }
        });
        Self {
            path,
            stop,
            task: Some(task),
        }
    }
}
impl Drop for AgentEngine {
    fn drop(&mut self) {
        self.stop.store(true, std::sync::atomic::Ordering::Release);
        let task = self.task.take().unwrap().join();
        let _ = fs::remove_file(&self.path);
        let _ = fs::remove_dir(self.path.parent().unwrap());
        if !std::thread::panicking() {
            task.unwrap();
        }
    }
}
