use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    fs,
    io::{Read, Write},
    net::{Ipv4Addr, SocketAddr, TcpListener, TcpStream},
    os::unix::fs::{PermissionsExt, symlink},
    path::{Path, PathBuf},
    process::{Child, Command, Output, Stdio},
    sync::{Arc, Mutex},
    thread::sleep,
    time::{Duration, Instant},
};

#[path = "startup/cli_upgrade.rs"]
mod cli_upgrade;
#[path = "startup/website_live.rs"]
mod website_live;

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
        Self(root.canonicalize().unwrap())
    }

    fn panel(&self) -> Command {
        let panel = std::env::var_os("ELYSIAN_TEST_PANEL")
            .unwrap_or_else(|| env!("CARGO_BIN_EXE_elysian").into());
        let mut command = Command::new(panel);
        command.env_clear().env("HOME", &self.0);
        command
    }

    fn host_engine_fixture(&self, front: SocketAddr, back: SocketAddr) -> Command {
        let mut command = if cfg!(target_os = "linux") {
            let candidate = std::env::var_os("ELYSIAN_TEST_CANDIDATE")
                .unwrap_or_else(|| env!("CARGO_BIN_EXE_elysian-candidate").into());
            let mut command = Command::new(candidate);
            command.env_clear().env("HOME", &self.0);
            command
                .arg(self.0.join(".Elysian"))
                .args([front.port().to_string(), back.port().to_string()]);
            command
        } else {
            self.panel()
        };
        command.env("ELYSIAN_BARE_METAL", "1");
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
    assert_eq!(
        value.get("releaseTag").and_then(Value::as_str),
        option_env!("ELYSIAN_RELEASE_TAG").filter(|tag| !tag.is_empty())
    );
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
fn ely_help_resolves_offline_and_rejects_bad_topics() {
    let fixture = Fixture::new();
    let link = fixture.0.join("ely");
    symlink(Path::new(fixture.panel().get_program()), &link).unwrap();
    let invoke = |arguments: &[&str]| {
        Command::new(&link)
            .env_clear()
            .stdin(Stdio::null())
            .args(arguments)
            .output()
            .unwrap()
    };
    let help = invoke(&["help", "uninstall"]);
    assert!(help.status.success());
    assert!(String::from_utf8_lossy(&help.stdout).contains("--keep-data"));
    assert_eq!(help.stdout, invoke(&["uninstall", "--help"]).stdout);
    let reset_help = invoke(&["help", "resetpwd"]);
    for args in [
        &["resetpwd", "--help=true"][..],
        &["resetpwd", "-h=0", "-help", "--"][..],
    ] {
        let output = invoke(args);
        assert!(output.status.success());
        assert_eq!(reset_help.stdout, output.stdout);
    }
    let invalid = invoke(&["resetpwd", "--help=no", "--help"]);
    assert_eq!(invalid.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&invalid.stderr).contains("invalid boolean value"));
    let positional = invoke(&["resetpwd", "--help", "--", "extra"]);
    assert_eq!(positional.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&positional.stderr).contains("命令不接受额外位置参数"));
    let unknown = invoke(&["help", "unknown"]);
    assert_eq!(unknown.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&unknown.stderr).contains("未知帮助主题"));
    assert_eq!(invoke(&[]).status.code(), Some(1));
}

#[test]
fn maintenance_install_check_rejects_old_unfinished_records_before_host_checks() {
    let fixture = Fixture::new();
    let id = "0123456789abcdef0123456789abcdef";
    let dir = fixture.0.join(".Elysian/state/panel-maintenance");
    fs::create_dir_all(&dir).unwrap();
    let ports = json!({"frontendPort":48100,"backendPort":48101});
    let record = json!({
        "id": id, "kind":"update", "state":"recovery-failed", "oldPorts":ports, "newPorts":ports
    });
    fs::write(dir.join(format!("{id}.json")), record.to_string()).unwrap();
    for args in [&[][..], &["--before-platform-dependencies"][..]] {
        let result = fixture
            .panel()
            .arg("maintenance-install-check")
            .args(args)
            .output()
            .unwrap();
        assert_eq!(result.status.code(), Some(1));
        assert!(String::from_utf8_lossy(&result.stderr).contains("维护任务尚未结束"));
    }
    let result = fixture
        .panel()
        .args(["maintenance-install-check", "--unknown"])
        .output()
        .unwrap();
    assert_eq!(result.status.code(), Some(1));
    assert!(
        String::from_utf8_lossy(&result.stderr).contains("仅接受 --before-platform-dependencies")
    );
}

#[test]
fn installed_maintenance_entry_uses_the_existing_worker_lock() {
    use nix::fcntl::{Flock, FlockArg};

    let fixture = Fixture::new();
    assert!(fixture.output("maintenance-recover").status.success());
    let lock = fixture
        .0
        .join(".Elysian/state/panel-maintenance/worker.lock");
    let file = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(lock)
        .unwrap();
    let guard = Flock::lock(file, FlockArg::LockExclusiveNonblock).unwrap();
    assert!(fixture.output("maintenance-recover").status.success());
    let result = fixture
        .panel()
        .args(["maintenance-finalize", "0123456789abcdef0123456789abcdef"])
        .output()
        .unwrap();
    assert_eq!(result.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&result.stderr).contains("维护收尾未取得执行锁"));
    drop(guard);
    assert!(
        !fixture
            .panel()
            .args(["maintenance-recover", "extra"])
            .output()
            .unwrap()
            .status
            .success()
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
                .env(
                    "ELYSIAN_DOCKER_SOCKET",
                    fixture.0.join("absent-engine.sock"),
                )
                .env("ELYSIAN_LISTEN_HOST", "not-used-for-bare-metal")
                .env("ELYSIAN_COOKIE_SECURE", "1")
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .unwrap(),
        )
    };
    let mut first = launch();
    wait_for_health(&mut first, front_addr);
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
    wait_for_health(&mut second, back_addr);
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

fn wait_for_health(panel: &mut Serving, addr: SocketAddr) {
    let deadline = Instant::now() + Duration::from_secs(8);
    while !request(addr, None, "GET", "/api/health", "")
        .is_ok_and(|response| response.starts_with("HTTP/1.1 200 "))
    {
        if let Some(status) = panel.0.try_wait().unwrap() {
            let mut detail = String::new();
            if let Some(stderr) = panel.0.stderr.as_mut() {
                let _ = stderr.read_to_string(&mut detail);
            }
            panic!("panel exited before serving {addr}, {status}: {detail}");
        }
        assert!(Instant::now() < deadline, "panel did not serve {addr}");
        sleep(Duration::from_millis(20));
    }
}

#[test]
fn installed_websites_confirm_lifecycle_and_protect_proxy_configuration() {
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
    fs::create_dir_all(root.join("config/website-certificates")).unwrap();
    fs::create_dir_all(root.join("state")).unwrap();
    let write_private = |relative: &str, body: &Value| {
        let file = root.join(relative);
        fs::write(&file, body.to_string()).unwrap();
        fs::set_permissions(file, fs::Permissions::from_mode(0o600)).unwrap();
    };
    let epoch = "2026-10-02T06:00:00.000Z";
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64;
    write_private(
        "config/panel-network.json",
        &json!({"frontendPort":addr.port(),"backendPort":back_addr.port()}),
    );
    write_private(
        "config/panel-credentials.json",
        &json!({"version":1,"username":"fixture","passwordHash":"unused","passwordChangedAt":epoch}),
    );
    write_private(
        "state/panel-sessions.json",
        &json!({"version":1,"sessions":[{"id":"website-fixture","createdAt":now,"lastUsedAt":now,"pwdEpoch":epoch}]}),
    );
    let reference = "12345678-1234-1234-1234-123456789012";
    let private_key = "fixture secret passed only to Caddy";
    write_private(
        &format!("config/website-certificates/{reference}.json"),
        &json!({"certificatePem":WEBSITE_CERTIFICATE.trim(),"privateKeyPem":private_key}),
    );
    let mut sites = json!([
        {"id":"site-one","kind":"node","name":"First","containerId":"a".repeat(64),
         "containerName":"fixture","imageRef":"nginx:fixture","rootDir":"/srv/fixture",
         "deploymentTarget":"static","currentRelease":{"directory":"/srv/fixture/release"},
         "accessMode":"domain","domain":"site.test","port":18080,"certificate":{
             "ref":reference,"fingerprint256":WEBSITE_CERTIFICATE_FINGERPRINT}},
        {"id":"site-two","containerId":"b".repeat(64),"accessMode":"direct"},
        {"id":"site-three","accessMode":"direct"}
    ]);
    write_private("config/websites.json", &sites);
    drop((front, back));
    let mut panel = Serving(
        fixture
            .host_engine_fixture(addr, back_addr)
            .env("ELYSIAN_DOCKER_SOCKET", &engine.path)
            .env("ELYSIAN_CADDY_SOCKET", &engine.path)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    wait_for_health(&mut panel, addr);
    let call = |method: &str, path: &str, body: &str, code: u16| {
        let response = request_with_cookie(
            addr,
            None,
            method,
            path,
            body,
            Some("elysian_session=website-fixture"),
        )
        .unwrap();
        assert!(
            response.starts_with(&format!("HTTP/1.1 {code} ")),
            "{response}"
        );
        assert!(!response.contains(private_key), "{response}");
        serde_json::from_str::<Value>(response.split_once("\r\n\r\n").unwrap().1).unwrap()
    };
    let running = "/api/websites/site-one/running";
    let proxy = "/api/websites/proxy/reconcile";
    let stop = r#"{"running":false}"#;
    call("POST", running, r#"{"running":"false"}"#, 400);
    call("POST", "/api/websites/site-two/running", stop, 404);
    call("POST", "/api/websites/site-three/running", stop, 409);
    sites[0]["imageRef"] = json!("foreign-image");
    write_private("config/websites.json", &sites);
    assert_eq!(
        call("POST", running, stop, 500)["error"],
        "站点容器身份核对失败"
    );
    {
        let state = engine.websites.lock().unwrap();
        assert!(state.running);
        assert_eq!(state.power_calls, 0);
    }
    sites[0]["imageRef"] = json!("nginx:fixture");
    write_private("config/websites.json", &sites);
    let stopped = call("POST", running, stop, 200);
    assert_eq!(stopped["runState"], "stopped");
    assert!(stopped["pid"].is_null());
    assert_eq!(call("POST", running, stop, 200)["runState"], "stopped");
    let started = call("POST", running, r#"{"running":true}"#, 200);
    assert_eq!(started["runState"], "running");
    assert_eq!(started["pid"], 4242);
    engine.websites.lock().unwrap().acknowledge_only = true;
    assert_eq!(
        call("POST", running, stop, 500)["error"],
        "站点容器启停结果未确认，请回读实际状态"
    );

    assert_eq!(
        call("POST", proxy, "{}", 409)["error"],
        "宿主 Caddy 存在面板外的配置，拒绝覆盖"
    );
    {
        let mut state = engine.websites.lock().unwrap();
        assert_eq!(state.loads, 0);
        state.caddy = Value::Null;
        state.reject_load = true;
    }
    let cert_path = root.join(format!("config/website-certificates/{reference}.json"));
    fs::set_permissions(&cert_path, fs::Permissions::from_mode(0o644)).unwrap();
    assert_eq!(
        call("POST", proxy, "{}", 500)["error"],
        "证书文件权限或内容无效"
    );
    assert_eq!(engine.websites.lock().unwrap().loads, 0);
    fs::set_permissions(&cert_path, fs::Permissions::from_mode(0o600)).unwrap();
    assert_eq!(
        call("POST", proxy, "{}", 500)["error"],
        "反向代理配置下发被拒绝：Caddy 拒绝路由或证书配置（HTTP 400）"
    );
    engine.websites.lock().unwrap().reject_load = false;
    assert_eq!(
        call("POST", proxy, "{}", 200),
        json!({"proxy":{"state":"active","detail":null},"applied":true}),
    );
    {
        let state = engine.websites.lock().unwrap();
        assert_eq!(state.loads, 2);
        assert_eq!(
            state.caddy["admin"]["listen"],
            format!("unix/{}", engine.path.display())
        );
        assert_eq!(
            state.caddy["apps"]["http"]["servers"]["elysian"]["routes"][0]["handle"][0]["upstreams"]
                [0]["dial"],
            "127.0.0.1:18080"
        );
        assert_eq!(
            state.caddy["apps"]["http"]["servers"]["elysian_http"]["routes"][0]["handle"][0]["headers"]
                ["Location"],
            json!(["https://site.test{http.request.uri}"])
        );
        assert_eq!(
            state.caddy["apps"]["tls"]["certificates"]["load_pem"][0]["key"],
            private_key
        );
    }
    let log = call("GET", "/api/logs/operation?category=websites", "", 200);
    assert!(log["entries"].as_array().unwrap().iter().any(|row| {
        row["action"] == "启停网站项目" && row["target"] == "site-one" && row["summary"] == "已启动"
    }));
    panel.stop();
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

#[test]
fn installed_websites_preserve_go_records_and_restore_a_failed_container_swap() {
    if !elysian_panel::http::Assets::embedded().contains_index() {
        return;
    }
    let fixture = Fixture::new();
    let engine = AgentEngine::start();
    {
        let mut engine = engine.websites.lock().unwrap();
        engine.image_tags = vec!["nginx:1.30.4-alpine3.24", "node:22.15.2"];
        engine.caddy = Value::Null;
    }
    let front = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let back = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let addr = front.local_addr().unwrap();
    let back_addr = back.local_addr().unwrap();
    let root = fixture.0.join(".Elysian");
    let mount = fs::canonicalize(&fixture.0).unwrap();
    fs::create_dir_all(root.join("config")).unwrap();
    fs::create_dir_all(root.join("state")).unwrap();
    let stamp = "2026-10-02T06:00:00.000Z";
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64;
    let timestamp = time::OffsetDateTime::now_utc()
        .format(&time::format_description::well_known::Rfc3339)
        .unwrap();
    let entry = |version, image| json!({"version":version,"image":image,"maintenance":"maintained","checkedAt":"2026-10-02"});
    for (path, body) in [
        (
            "config/panel-network.json",
            json!({"frontendPort":addr.port(),"backendPort":back.local_addr().unwrap().port()}),
        ),
        (
            "config/panel-credentials.json",
            json!({"version":1,"username":"fixture","passwordHash":"unused","passwordChangedAt":stamp}),
        ),
        (
            "state/panel-sessions.json",
            json!({"version":1,"sessions":[{"id":"website-write-fixture","createdAt":now,"lastUsedAt":now,"pwdEpoch":stamp}]}),
        ),
        (
            "state/website-runtime-catalog.json",
            json!({"fetchedAt":timestamp,"stale":false,"detail":null,"catalog":{
                "node":[entry("22.15.2","node:22.15.2")], "java":[entry("21.0.0+35","eclipse-temurin:21_35-jre")],
                "go":[entry("1.25.8","golang:1.25.8")], "python":[entry("3.13.1","python:3.13.1-slim")],
            }}),
        ),
    ] {
        let path = root.join(path);
        fs::write(&path, body.to_string()).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
    }
    let interrupted_id = "70c7313e-75d8-4bb5-923d-60c2f81177fd";
    let interrupted = root.join("tmp/website-sources").join(interrupted_id);
    fs::create_dir_all(interrupted.join("content")).unwrap();
    fs::write(interrupted.join("upload"), b"unfinished upload").unwrap();
    let expires = (time::OffsetDateTime::now_utc() + time::Duration::hours(23))
        .format(&time::format_description::well_known::Rfc3339)
        .unwrap();
    fs::write(interrupted.join("source.json"), json!({
        "id":interrupted_id,"type":"archive","mode":"source","state":"preparing","name":"unfinished.zip",
        "createdAt":timestamp,"expiresAt":expires
    }).to_string()).unwrap();
    let history = seed_deployments(&root, &mount, &engine, &timestamp, &expires);
    drop((front, back));
    let mut panel = Serving(
        fixture
            .host_engine_fixture(addr, back_addr)
            .env("ELYSIAN_DOCKER_MOUNT_ROOT", &mount)
            .env("ELYSIAN_DOCKER_SOCKET", &engine.path)
            .env("ELYSIAN_CADDY_SOCKET", &engine.path)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    wait_for_health(&mut panel, addr);
    let call = |method: &str, path: &str, body: Value, code: u16| {
        let response = request_with_cookie(
            addr,
            None,
            method,
            path,
            &body.to_string(),
            Some("elysian_session=website-write-fixture"),
        )
        .unwrap();
        assert!(
            response.starts_with(&format!("HTTP/1.1 {code} ")),
            "{response}"
        );
        serde_json::from_str::<Value>(response.split_once("\r\n\r\n").unwrap().1).unwrap()
    };
    let interrupted_url = format!("/api/websites/sources/{interrupted_id}");
    assert_eq!(
        call("GET", &interrupted_url, Value::Null, 200)["state"],
        "interrupted"
    );
    call(
        "GET",
        &format!("{interrupted_url}/analysis"),
        Value::Null,
        409,
    );
    assert!(!interrupted.join("upload").exists());
    assert!(!interrupted.join("content").exists());
    history.check(&root, &engine, &call);
    check_source_routes(addr, &root, &call);
    let input = json!({"kind":"node","name":"迁移站点","port":18321,"runtimeVersion":"22.15.2",
        "command":"node 'server one.js' --production","access":{"mode":"direct"},"note":"old"});
    let created = call("POST", "/api/websites", input.clone(), 201);
    let original = created["project"]["containerId"]
        .as_str()
        .unwrap()
        .to_owned();
    let id = created["project"]["id"].as_str().unwrap();
    let path = format!("/api/websites/{id}");
    let power = format!("{path}/running");
    let access = format!("{path}/access");
    let content = mount.join("wwwroot/迁移站点");
    assert!(content.is_dir());
    fs::write(content.join("keep.txt"), "fixture website content").unwrap();
    assert_eq!(created["project"]["runState"], "stopped");
    assert_eq!(created["firewallPort"]["port"], 18321);
    {
        let state = engine.websites.lock().unwrap();
        let spec = &state.created[&original].spec;
        assert_eq!(
            spec["Cmd"],
            json!(["node", "server one.js", "--production"])
        );
        assert_eq!(
            spec["HostConfig"]["PortBindings"]["18321/tcp"][0]["HostIp"],
            "0.0.0.0"
        );
        assert_eq!(spec["Labels"]["elysian.website.project"], id);
    }
    call("POST", "/api/websites", input, 409);
    assert_eq!(
        call("PUT", &access, json!({"mode":"direct"}), 200)["project"]["containerId"],
        original
    );
    assert_eq!(
        call(
            "PUT",
            &access,
            json!({"mode":"domain","domain":"test.example","certificatePem":"invalid","privateKeyPem":"invalid"}),
            400
        )["error"],
        "证书或私钥格式无效"
    );
    assert_eq!(
        call(
            "PUT",
            &path,
            json!({"expiryAt":"2028-02-29","note":"  changed  "}),
            200
        )["note"],
        "changed"
    );
    assert_eq!(
        call("PUT", &path, json!({"expiryAt":null}), 200)["expiryAt"],
        Value::Null
    );
    call("POST", &power, json!({"running":true}), 200);
    engine.websites.lock().unwrap().reject_next_start = true;
    let edit = json!({"command":"node next.js"});
    let fail = call("PUT", &path, edit.clone(), 500);
    assert!(fail["error"].as_str().unwrap().contains("原容器已恢复"));
    {
        let state = engine.websites.lock().unwrap();
        assert_eq!(state.created.len(), 1);
        assert!(state.created[&original].running);
    }
    let changed = call("PUT", &path, edit, 200);
    assert_ne!(changed["containerId"], original);
    assert_eq!(changed["deployCommand"], "node next.js");
    assert_eq!(changed["runState"], "running");
    let saved: Value =
        serde_json::from_slice(&fs::read(root.join("config/websites.json")).unwrap()).unwrap();
    assert_eq!(saved[0]["createdAt"].as_str().unwrap().len(), 24);
    assert_eq!(saved[0]["enabled"], false);
    assert_eq!(saved[0]["imageRef"], "node:22.15.2");
    assert_eq!(saved[0]["note"], "changed");
    assert_eq!(saved[0]["containerId"], changed["containerId"]);
    assert!(
        !engine
            .websites
            .lock()
            .unwrap()
            .created
            .contains_key(&original)
    );
    call("DELETE", &path, json!({"confirm":"wrong"}), 400);
    assert!(content.join("keep.txt").exists());
    assert_eq!(
        call(
            "DELETE",
            &path,
            json!({"confirm":"DELETE_WEBSITE_AND_DATA"}),
            200
        ),
        json!({"ok":true})
    );
    assert!(!content.exists());
    assert!(engine.websites.lock().unwrap().created.is_empty());
    assert_eq!(
        call("GET", "/api/websites", Value::Null, 200)["projects"],
        json!([])
    );
    panel.stop();
}

struct DeploymentsFixture {
    project_id: String,
    old: String,
    candidate: String,
    pending: String,
    waiting: String,
    missing_logs: String,
    aged: String,
    unknown: String,
    release_dir: PathBuf,
    completed_bytes: Vec<u8>,
}

fn seed_deployments(
    root: &Path,
    mount: &Path,
    engine: &AgentEngine,
    timestamp: &str,
    expires: &str,
) -> DeploymentsFixture {
    let uuid = |last| format!("10c7313e-75d8-4bb5-923d-60c2f81177{last:02}");
    let project_id = uuid(10);
    let pending = uuid(11);
    let waiting = uuid(12);
    let aged = uuid(13);
    let waiting_source = uuid(14);
    let unknown = uuid(15);
    let missing_logs = uuid(16);
    let path = mount.join("wwwroot/旧站点");
    let release_dir = path.join(".releases").join(&pending);
    fs::create_dir_all(release_dir.join("app")).unwrap();
    fs::write(release_dir.join("app/new.txt"), "interrupted publication").unwrap();
    fs::write(path.join("original.txt"), "old project data").unwrap();
    let old = format!("{:064x}", 8);
    let candidate = format!("{:064x}", 9);
    let record = |id: &str, name: &str| {
        json!({
            "id": project_id, "kind":"node","name":"旧站点","port":18430,"runtimeVersion":"22.15.2",
            "rootDir":path,"accessMode":"direct","containerName":name,"containerId":id,
            "imageRef":"node:22.15.2","deployCommand":"node index.js","enabled":true,
            "category":"development","createdAt":timestamp
        })
    };
    let previous = record(&old, "elysian-site-000000000008");
    let mut next = record(&candidate, "elysian-site-000000000009");
    next["currentRelease"] =
        json!({"id":pending,"directory":release_dir.join("app"),"target":"service"});
    let private = |path: &Path, content: &[u8]| {
        fs::write(path, content).unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(0o600)).unwrap();
    };
    private(
        &root.join("config/websites.json"),
        json!([next]).to_string().as_bytes(),
    );
    {
        let mut site_engine = engine.websites.lock().unwrap();
        for (id, row, dir, running) in [
            (&old, &previous, path.clone(), false),
            (&candidate, &next, release_dir.join("app"), true),
        ] {
            site_engine.created.insert(id.clone(), MockWebsite {
                name: row["containerName"].as_str().unwrap().into(), running,
                spec: json!({
                    "Image":"node:22.15.2",
                    "Labels":{"elysian.managed":"true","elysian.website":"true","elysian.website.project":project_id,
                        "elysian.website.kind":"node","elysian.website.version":"22.15.2"},
                    "HostConfig":{"Binds":[format!("{}:/app",dir.display())]}
                }),
            });
        }
    }
    let tasks = root.join("state/website-deployments");
    let logs = root.join("logs/website-deployments");
    let sources = root.join("tmp/website-sources");
    fs::create_dir_all(&tasks).unwrap();
    fs::create_dir_all(&logs).unwrap();
    fs::create_dir_all(sources.join(&waiting_source)).unwrap();
    private(&sources.join(&waiting_source).join("source.json"), json!({
        "id":waiting_source,"type":"archive","mode":"source","state":"ready","name":"original.zip",
        "createdAt":timestamp,"expiresAt":expires
    }).to_string().as_bytes());
    let completed_bytes = json!({
        "id":missing_logs,"state":"succeeded","createdAt":timestamp,
        "projectId":project_id,"config":{"candidateId":"old"},"testResult":"passed",
    })
    .to_string()
    .into_bytes();
    private(
        &tasks.join(format!("{missing_logs}.json")),
        &completed_bytes,
    );
    for (id, record) in [
        (
            &pending,
            json!({"id":pending,"sourceId":"","name":"旧站点","projectId":project_id,
            "state":"publishing","stage":"切换容器并检查内部端口","createdAt":timestamp,"updatedAt":timestamp,
            "previous":previous,"previousRunning":true,"pending":next,"testResult":"passed",
            "input":{"requestId":uuid(20),"projectId":project_id},"legacyFixture":{"kept":true}}),
        ),
        (
            &waiting,
            json!({"id":waiting,"state":"awaiting-config","sourceId":waiting_source,"createdAt":timestamp}),
        ),
        (
            &aged,
            json!({"id":aged,"state":"succeeded","createdAt":"2025-02-01T00:00:00Z"}),
        ),
        (
            &unknown,
            json!({"id":unknown,"state":"publishing","projectId":uuid(25),"createdAt":timestamp,"pending":{
                "id":uuid(25),"containerId":"invalid-container-id"
            }}),
        ),
    ] {
        private(
            &tasks.join(format!("{id}.json")),
            record.to_string().as_bytes(),
        );
        fs::create_dir_all(sources.join(format!("{id}-output"))).unwrap();
    }
    private(
        &logs.join(format!("{pending}.log")),
        "一行\n下一行\r\n末尾".as_bytes(),
    );
    private(&logs.join(format!("{aged}.log")), b"old log");
    DeploymentsFixture {
        project_id,
        old,
        candidate,
        pending,
        waiting,
        missing_logs,
        aged,
        unknown,
        release_dir,
        completed_bytes,
    }
}

impl DeploymentsFixture {
    fn check(
        &self,
        root: &Path,
        engine: &AgentEngine,
        call: &impl Fn(&str, &str, Value, u16) -> Value,
    ) {
        let prefix = "/api/websites/deployments";
        let get = |id| call("GET", &format!("{prefix}/{id}"), Value::Null, 200);
        let recovered = get(&self.pending);
        assert_eq!(recovered["state"], "interrupted", "{recovered}");
        assert_eq!(recovered["projectStatus"], "present");
        assert!(recovered["pending"].is_null());
        assert_eq!(recovered["legacyFixture"], json!({"kept":true}));
        assert!(!self.release_dir.exists());
        let registry: Value =
            serde_json::from_slice(&fs::read(root.join("config/websites.json")).unwrap()).unwrap();
        assert_eq!(registry[0]["containerId"], self.old);
        {
            let engine = engine.websites.lock().unwrap();
            assert!(engine.created[&self.old].running);
            assert!(!engine.created.contains_key(&self.candidate));
        }
        let sources = root.join("tmp/website-sources");
        assert!(!sources.join(format!("{}-output", self.pending)).exists());
        assert!(sources.join(format!("{}-output", self.unknown)).exists());
        assert_eq!(get(&self.unknown)["state"], "unknown");
        let logs = &format!("{prefix}/{}/logs", self.pending);
        assert_eq!(
            call("GET", &format!("{logs}?offset=7"), Value::Null, 200),
            json!({"lines":["下一行\r\n","末尾"],"next":24,"total":24})
        );
        assert_eq!(
            call("GET", &format!("{logs}?offset=200"), Value::Null, 200),
            json!({"lines":[],"next":24,"total":24})
        );
        call("GET", &format!("{logs}?offset=-1"), Value::Null, 400);
        assert_eq!(
            call(
                "GET",
                &format!("{prefix}/{}/logs?offset=123", self.missing_logs),
                Value::Null,
                200
            ),
            json!({"lines":[],"next":123,"total":0})
        );
        assert_eq!(get(&self.missing_logs)["state"], "succeeded");
        assert_eq!(
            fs::read(root.join(format!(
                "state/website-deployments/{}.json",
                self.missing_logs
            )))
            .unwrap(),
            self.completed_bytes
        );
        let waiting = format!("{prefix}/{}", self.waiting);
        assert_eq!(get(&self.waiting)["state"], "awaiting-config");
        call("POST", &format!("{waiting}/cancel"), Value::Null, 202);
        call("POST", &format!("{waiting}/cancel"), Value::Null, 202);
        assert_eq!(get(&self.waiting)["state"], "cancelled");
        assert!(!sources.join(format!("{}-output", self.waiting)).exists());
        call("GET", &format!("{prefix}/{}", self.aged), Value::Null, 404);
        assert!(
            !root
                .join(format!("logs/website-deployments/{}.log", self.aged))
                .exists()
        );
        assert!(
            call("GET", prefix, Value::Null, 200)
                .as_array()
                .is_some_and(|rows| rows.len() == 4)
        );
        let blocked_id = "10c7313e-75d8-4bb5-923d-60c2f8117725";
        call(
            "POST",
            &format!("/api/websites/{blocked_id}/running"),
            json!({"running":true}),
            409,
        );
        call(
            "DELETE",
            &format!("/api/websites/{}", self.project_id),
            json!({"confirm":"DELETE_WEBSITE_AND_DATA"}),
            200,
        );
        assert_eq!(get(&self.missing_logs)["projectStatus"], "deleted");
    }
}

fn check_source_routes(
    addr: SocketAddr,
    root: &Path,
    call: &impl Fn(&str, &str, Value, u16) -> Value,
) {
    const COMMIT: &str = "0123456789abcdef0123456789abcdef01234567";
    let mut upload = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
    let options = zip::write::SimpleFileOptions::default()
        .compression_method(zip::CompressionMethod::Deflated);
    upload.start_file("app/package.json", options).unwrap();
    upload.write_all(br#"{"packageManager":"pnpm@10.17.1","engines":{"node":">=18 <23"},"main":"main.js","scripts":{"test":"node --test","build":"vite build"}}"#).unwrap();
    upload.start_file("app/main.js", options).unwrap();
    upload.write_all(b"process.exit(0)").unwrap();
    upload.start_file("app/go.mod", options).unwrap();
    upload
        .write_all(b"module website\ngo 1.25.1\ntoolchain go1.25.8\n")
        .unwrap();
    upload.start_file("app/cmd/main.go", options).unwrap();
    upload.write_all(b"package main\nfunc main(){}\n").unwrap();
    let upload = upload.finish().unwrap().into_inner();

    let response = upload_source_archive(addr, "source", &upload);
    assert!(response.starts_with("HTTP/1.1 201 "), "{response}");
    let record: Value = serde_json::from_str(response.split_once("\r\n\r\n").unwrap().1).unwrap();
    assert_eq!(record["state"], "ready");
    assert_eq!(record["name"], "测试.zip");
    let report = &record["report"];
    assert_eq!(
        report["candidates"][0],
        json!({
            "id":"candidate-1","directory":"app","kind":"node","tool":"pnpm","toolVersion":"10.17.1","wrapper":false,
            "entries":["main.js"],"testSteps":["pnpm run test"],"buildSteps":["安装依赖","pnpm run build"],"artifacts":["dist","build","out"],
            "suggestedCommand":"node '/app/main.js'","warnings":[],"requiredVersion":">=18 <23"
        })
    );
    assert_eq!(report["warnings"], json!([]));
    assert_eq!(
        report["candidates"][1],
        json!({
            "id":"candidate-2","directory":"app","kind":"go","tool":"go","wrapper":false,
            "entries":["cmd"],"testSteps":[],"buildSteps":["go build 目标 main 包"],"artifacts":["server"],
            "suggestedCommand":"/app/server","warnings":[],"requiredVersion":"1.25.8"
        })
    );
    let id = record["id"].as_str().unwrap();
    let url = format!("/api/websites/sources/{id}");
    let sources = root.join("tmp/website-sources");
    let dir = sources.join(id);
    assert_eq!(
        call("GET", &format!("{url}/analysis"), Value::Null, 200),
        *report
    );
    assert_eq!(call("GET", &url, Value::Null, 200), record);
    assert!(dir.join("content/app/main.js").exists());
    assert!(!dir.join("upload").exists());
    let tasks = root.join("state/website-deployments");
    fs::create_dir_all(&tasks).unwrap();
    fs::write(
        tasks.join("task.json"),
        json!({"sourceId":id,"state":"awaiting-config"}).to_string(),
    )
    .unwrap();
    call("DELETE", &url, Value::Null, 409);
    fs::remove_file(tasks.join("task.json")).unwrap();
    call("DELETE", &url, Value::Null, 200);
    call("GET", &url, Value::Null, 404);
    assert!(!dir.exists());

    let mut jar = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
    for (name, bytes) in [
        (
            "META-INF/MANIFEST.MF",
            &b"Manifest-Version: 1.0\r\nMain-Class: example.Main\r\n"[..],
        ),
        ("Main.class", &b"\xca\xfe\xba\xbe\0\0\0A"[..]),
        (
            "META-INF/versions/27/Main.class",
            &b"\xca\xfe\xba\xbe\0\0\0G"[..],
        ),
    ] {
        jar.start_file(name, options).unwrap();
        jar.write_all(bytes).unwrap();
    }
    let jar = jar.finish().unwrap().into_inner();
    let gzip = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
    let mut archive = tar::Builder::new(gzip);
    for (path, bytes) in [
        ("target/app.jar", jar.as_slice()),
        (
            "python/pyproject.toml",
            &b"[project]\nrequires-python = \">=3.10,<3.14\"\n"[..],
        ),
        ("python/app.py", &b"pass"[..]),
        ("python/uv.lock", &b""[..]),
    ] {
        let mut header = tar::Header::new_gnu();
        header.set_mode(0o644);
        header.set_size(bytes.len() as u64);
        archive.append_data(&mut header, path, bytes).unwrap();
    }
    let upload = archive.into_inner().unwrap().finish().unwrap();
    let response = upload_source_archive(addr, "artifact", &upload);
    assert!(response.starts_with("HTTP/1.1 201 "), "{response}");
    let record: Value = serde_json::from_str(response.split_once("\r\n\r\n").unwrap().1).unwrap();
    let candidates = &record["report"]["candidates"];
    assert_eq!(candidates[0]["kind"], "python");
    assert_eq!(candidates[0]["requiredVersion"], ">=3.10,<3.14");
    assert_eq!(candidates[1]["kind"], "java");
    assert_eq!(candidates[1]["requiredVersion"], "21");
    assert_eq!(candidates[1]["entries"], json!(["example.Main"]));
    assert_eq!(candidates[1]["tool"], "artifact");
    assert_eq!(candidates[1]["buildSteps"], json!([]));
    let id = record["id"].as_str().unwrap();
    call(
        "DELETE",
        &format!("/api/websites/sources/{id}"),
        Value::Null,
        200,
    );

    let mut unsafe_zip = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
    unsafe_zip.start_file("../escaped.txt", options).unwrap();
    unsafe_zip.write_all(b"outside").unwrap();
    let response =
        upload_source_archive(addr, "source", &unsafe_zip.finish().unwrap().into_inner());
    assert!(response.starts_with("HTTP/1.1 400 "), "{response}");
    assert!(response.contains("压缩包包含路径穿越"), "{response}");
    for entry in fs::read_dir(&sources).unwrap() {
        let source = entry.unwrap().path();
        assert!(!source.join("upload").exists());
        assert!(!source.join("escaped.txt").exists());
    }

    call(
        "POST",
        "/api/websites/sources/git",
        json!({"url":"https://user:pass@example.test/repo.git"}),
        400,
    );
    let submitted = call(
        "POST",
        "/api/websites/sources/git",
        json!({"url":"https://example.test/repo.git","ref":"refs/heads/release","token":"git-secret-fixture","mode":"artifact"}),
        202,
    );
    assert_eq!(submitted["state"], "preparing");
    assert_eq!(submitted["ref"], "refs/heads/release");
    assert_eq!(submitted["name"], "repo");
    let id = submitted["id"].as_str().unwrap();
    let url = format!("/api/websites/sources/{id}");
    let deadline = Instant::now() + Duration::from_secs(4);
    let finished = loop {
        let reply = call("GET", &url, Value::Null, 200);
        if reply["state"] != "preparing" {
            break reply;
        }
        assert!(Instant::now() < deadline, "Git preparation did not finish");
        sleep(Duration::from_millis(10));
    };
    assert_eq!(finished["state"], "ready", "{finished}");
    assert_eq!(finished["commit"], COMMIT);
    assert_eq!(finished["report"]["candidates"][0]["tool"], "artifact");
    let record = fs::read_to_string(sources.join(id).join("source.json")).unwrap();
    assert!(!record.contains("git-secret-fixture"));
    assert!(!record.contains("fetchContainer"), "{record}");
    assert!(!sources.join(id).join("content/.elysian-commit").exists());
    call("DELETE", &url, Value::Null, 200);
}

fn upload_source_archive(addr: SocketAddr, mode: &str, upload: &[u8]) -> String {
    let mut connection = TcpStream::connect_timeout(&addr, Duration::from_secs(1)).unwrap();
    connection
        .set_read_timeout(Some(Duration::from_secs(4)))
        .unwrap();
    write!(connection, "POST /api/websites/sources/archive?mode={mode} HTTP/1.1\r\nHost: {addr}\r\nOrigin: http://{addr}\r\nConnection: close\r\nCookie: elysian_session=website-write-fixture\r\nX-File-Name: %E6%B5%8B%E8%AF%95.zip\r\nContent-Type: application/octet-stream\r\nContent-Length: {}\r\n\r\n", upload.len()).unwrap();
    connection.write_all(upload).unwrap();
    let mut response = String::new();
    connection.read_to_string(&mut response).unwrap();
    response
}

fn git_checkout_tar() -> Vec<u8> {
    let mut archive = tar::Builder::new(Vec::new());
    for (name, body) in [
        ("app/index.html", &b"<h1>Git</h1>"[..]),
        (
            "app/.elysian-commit",
            &b"0123456789abcdef0123456789abcdef01234567\n"[..],
        ),
    ] {
        let mut header = tar::Header::new_gnu();
        header.set_mode(0o644);
        header.set_size(body.len() as u64);
        archive.append_data(&mut header, name, body).unwrap();
    }
    archive.into_inner().unwrap()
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
    let mount_root = fixture.0.join("mount");
    fs::create_dir(&mount_root).unwrap();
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
                .host_engine_fixture(addr, back_addr)
                .env("ELYSIAN_DOCKER_SOCKET", &engine.path)
                .env("ELYSIAN_CADDY_SOCKET", &engine.path)
                .env("ELYSIAN_DOCKER_MOUNT_ROOT", &mount_root)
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
    wait_for_health(&mut panel, addr);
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
    for capability in ["approvals", "resourceLocks", "skills", "mcp"] {
        assert_eq!(info[capability], json!({"available":true}), "{info}");
    }
    assert_eq!(info["containerExecution"], json!({"available":true}));
    assert_eq!(info["containerExecution"], info["executionRuntimes"]);
    assert_eq!(
        info["agent"],
        json!({"available":false,"reason":"请先配置支持文本与函数调用的模型"})
    );
    assert_eq!(
        parse(&send("GET", "/api/agent/execution-runtimes", "")),
        json!([])
    );
    let tools = send("GET", "/api/agent/tools?domain=platform&available=TRUE", "");
    assert!(tools.starts_with("HTTP/1.1 200 "), "{tools}");
    assert!(tools.contains("\r\ncache-control: no-store\r\n"));
    let tools = parse(&tools);
    assert!(tools.get("snapshotDigest").is_none());
    let sample = tools["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|entry| entry["name"] == "platform_sample")
        .unwrap();
    assert_eq!(sample["metadata"]["version"], "2");
    assert_eq!(sample["ref"], json!({"id":"builtin","revision":1}));
    assert_eq!(sample["available"], true);
    assert_eq!(sample["selected"], false);
    let tools = parse(&send("GET", "/api/agent/tools?available=true", ""));
    for name in [
        "platform_dependencies",
        "logs_read",
        "panel_info",
        "panel_update_check",
        "panel_update_history",
    ] {
        let entry = tools["items"]
            .as_array()
            .unwrap()
            .iter()
            .find(|entry| entry["name"] == name)
            .unwrap_or_else(|| panic!("missing {name}"));
        assert_eq!(entry["metadata"]["version"], "1");
        assert_eq!(entry["metadata"]["readOnly"], true);
        assert_eq!(entry["available"], true);
    }
    let tools = send("GET", "/api/agent/tools?available=unexpected", "");
    assert!(tools.starts_with("HTTP/1.1 400 "), "{tools}");
    assert_eq!(parse(&tools)["code"], "invalid-filter");
    let tools = send("GET", "/api/agent/tools?sessionId=missing", "");
    assert!(tools.starts_with("HTTP/1.1 404 "), "{tools}");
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
    assert_eq!(
        calls["items"][1]["result"]["mount_root"],
        mount_root.to_str().unwrap()
    );
    panel.stop();

    engine.websites.lock().unwrap().refuse_execution_recovery = true;
    let mut protected = launch();
    wait_for_health(&mut protected, addr);
    let info = parse(&send("GET", "/api/agent/runtime", ""));
    assert_eq!(info["batch"]["available"], false, "{info}");
    assert!(
        info["reason"]
            .as_str()
            .unwrap()
            .contains("受管执行容器恢复尚未确认"),
        "{info}"
    );
    for capability in [
        "agent",
        "approvals",
        "resourceLocks",
        "containerExecution",
        "executionRuntimes",
    ] {
        assert_eq!(info[capability]["available"], false, "{info}");
        assert_eq!(info[capability]["reason"], info["reason"], "{info}");
    }
    let rejected = send(
        "POST",
        "/api/agent/runs",
        &body.replace("restart-fixture", "new-work"),
    );
    assert!(rejected.starts_with("HTTP/1.1 503 "), "{rejected}");
    assert_eq!(parse(&rejected)["code"], "execution-recovery");
    assert_eq!(parse(&send("POST", "/api/agent/runs", body))["id"], id);
    protected.stop();

    engine.websites.lock().unwrap().refuse_execution_recovery = false;
    let mut restarted = launch();
    wait_for_health(&mut restarted, addr);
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
    websites: Arc<Mutex<WebsiteEngine>>,
}

struct WebsiteEngine {
    running: bool,
    acknowledge_only: bool,
    power_calls: usize,
    caddy: Value,
    reject_load: bool,
    loads: usize,
    image_tags: Vec<&'static str>,
    created: BTreeMap<String, MockWebsite>,
    next_id: u64,
    reject_next_start: bool,
    refuse_execution_recovery: bool,
}

struct MockWebsite {
    name: String,
    spec: Value,
    running: bool,
}

impl WebsiteEngine {
    fn created_route(&mut self, uri: &str, body: &[u8]) -> Option<(&'static str, Value)> {
        const PREFIX: &str = "/v1.41/containers/";
        if let Some(name) = uri.strip_prefix("/v1.41/containers/create?name=") {
            self.next_id += 1;
            let id = format!("{:064x}", self.next_id);
            self.created.insert(
                id.clone(),
                MockWebsite {
                    name: name.into(),
                    spec: serde_json::from_slice(body).unwrap(),
                    running: false,
                },
            );
            return Some(("201 Created", json!({"Id":id})));
        }
        let tail = uri.strip_prefix(PREFIX)?;
        if let Some(id) = tail
            .strip_suffix("?v=false")
            .filter(|id| self.created.contains_key(*id))
        {
            assert!(!self.created[id].running);
            self.created.remove(id);
            return Some(("204 No Content", Value::Null));
        }
        if let Some(id) = tail.strip_suffix("?force=true&v=true")
            && self.created.contains_key(id)
        {
            assert_eq!(
                self.created[id].spec["Labels"]["elysian.website.build"],
                "true"
            );
            self.created.remove(id);
            return Some(("204 No Content", Value::Null));
        }
        let (id, action) = tail.split_once('/')?;
        let mut site = self.created.get_mut(id);
        if site.is_none() && id.starts_with(&"0".repeat(48)) {
            return Some(("404 Not Found", json!({"message":"not found"})));
        }
        let site = site.take()?;
        if site.spec["Labels"]["elysian.website.source"].is_string() {
            match action {
                "archive?path=%2F&copyUIDGID=true" => {
                    assert!(!site.running);
                    assert_eq!(site.spec["User"], "65532:65532");
                    assert_eq!(site.spec["HostConfig"]["CapDrop"], json!(["ALL"]));
                    assert!(!site.spec.to_string().contains("git-secret-fixture"));
                    return Some(("200 OK", Value::Null));
                }
                "archive?path=%2Frun%2Fcredentials&copyUIDGID=true" => {
                    assert!(site.running);
                    let mut archive = tar::Archive::new(body);
                    let mut files = BTreeMap::new();
                    for entry in archive.entries().unwrap() {
                        let mut entry = entry.unwrap();
                        let name = entry.path().unwrap().to_string_lossy().into_owned();
                        let mut bytes = Vec::new();
                        entry.read_to_end(&mut bytes).unwrap();
                        files.insert(name, bytes);
                    }
                    assert_eq!(files["token"], b"git-secret-fixture");
                    assert!(files["askpass"].ends_with(b"esac\n"));
                    return Some(("200 OK", Value::Null));
                }
                "exec" => {
                    let input: Value = serde_json::from_slice(body).unwrap();
                    assert_eq!(input["Cmd"][4], "https://example.test/repo.git");
                    assert_eq!(input["Cmd"][5], "refs/heads/release");
                    assert!(!input.to_string().contains("git-secret-fixture"));
                    return Some(("201 Created", json!({"Id":"e".repeat(64)})));
                }
                "json" => {
                    return Some((
                        "200 OK",
                        json!({
                            "Id":id,"Name":format!("/{}",site.name),"Config":{"Labels":site.spec["Labels"]}
                        }),
                    ));
                }
                _ => {}
            }
        }
        match action {
            "start" if std::mem::take(&mut self.reject_next_start) => Some((
                "500 Internal Error",
                json!({"message":"fixture failed to start"}),
            )),
            "start" | "stop?t=10" => {
                site.running = action == "start";
                Some(("204 No Content", Value::Null))
            }
            "json" => {
                let bind = site.spec["HostConfig"]["Binds"][0].as_str().unwrap();
                let (source, destination) = bind.split_once(':').unwrap();
                let destination = destination.trim_end_matches(":ro");
                Some((
                    "200 OK",
                    json!({
                        "Id":id,"Name":format!("/{}",site.name),
                        "State":{"Running":site.running,"Pid":if site.running {3030} else {0}},
                        "Config":{"Image":site.spec["Image"],"Labels":site.spec["Labels"]},
                        "Mounts":[{"Type":"bind","Source":source,"Destination":destination}],
                    }),
                ))
            }
            _ => None,
        }
    }
}

impl AgentEngine {
    fn start() -> Self {
        use std::{
            io::{BufRead, BufReader, ErrorKind},
            os::unix::net::UnixListener,
            sync::atomic::{AtomicBool, Ordering},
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
        let route = |domain, dial| json!({"match":[{"host":[domain]}],"handle":[{"handler":"reverse_proxy","upstreams":[{"dial":dial}]}]});
        let websites = Arc::new(Mutex::new(WebsiteEngine {
            running: true,
            acknowledge_only: false,
            power_calls: 0,
            reject_load: false,
            loads: 0,
            image_tags: Vec::new(),
            created: BTreeMap::new(),
            next_id: 100,
            reject_next_start: false,
            refuse_execution_recovery: false,
            caddy: json!({"apps":{
                "http":{"servers":{"elysian":{"listen":[":443"],"routes":[
                    route("site.test", "127.0.0.1:18080"),
                    route("drift.test", "127.0.0.1:19999"),
                    route("direct.test", "127.0.0.1:18082"),
                ]}}},
                "tls":{"certificates":{"load_pem":[{"certificate": WEBSITE_CERTIFICATE.trim()}]}}
            }}),
        }));
        let website_state = websites.clone();
        let task = std::thread::spawn(move || {
            let id = "a".repeat(64);
            let inspect = format!("/v1.41/containers/{id}/json");
            let start = format!("/v1.41/containers/{id}/start");
            let stop = format!("/v1.41/containers/{id}/stop?t=10");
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
                        let mut content_length = 0;
                        loop {
                            line.clear();
                            if input.read_line(&mut line).unwrap() == 0 || line == "\r\n" {
                                break;
                            }
                            if let Some((key, value)) = line.split_once(':')
                                && key.eq_ignore_ascii_case("content-length")
                            {
                                content_length = value.trim().parse().unwrap();
                            }
                        }
                        let mut bytes = vec![0; content_length];
                        input.read_exact(&mut bytes).unwrap();
                        let mut state = website_state.lock().unwrap();
                        if uri.ends_with("/archive?path=%2Fapp") {
                            let body = git_checkout_tar();
                            write!(socket, "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len()).unwrap();
                            socket.write_all(&body).unwrap();
                            continue;
                        }
                        if uri == format!("/v1.41/exec/{}/start", "e".repeat(64)) {
                            write!(
                                socket,
                                "HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                            )
                            .unwrap();
                            continue;
                        }
                        let (status, body) = match uri.as_str() {
                            "/v1.41/images/golang%3A1.25.8/json" => ("200 OK", json!({})),
                            path if path == format!("/v1.41/exec/{}/json", "e".repeat(64)) => {
                                ("200 OK", json!({"ExitCode":0,"Running":false}))
                            }
                            "/v1.41/version" => ("200 OK", json!({"ApiVersion":"1.52"})),
                            "/v1.41/containers/json?all=1" => ("200 OK", json!([])),
                            path if path.starts_with("/v1.41/containers/json?all=1&filters=") => {
                                if state.refuse_execution_recovery {
                                    ("503 Service Unavailable", Value::Null)
                                } else {
                                    ("200 OK", json!([]))
                                }
                            }
                            path if path.starts_with("/v1.41/volumes?filters=") => {
                                ("200 OK", json!({"Volumes":[]}))
                            }
                            "/v1.41/images/json" => (
                                "200 OK",
                                if state.image_tags.is_empty() {
                                    json!([])
                                } else {
                                    json!([{"Id":"fixture-image"}])
                                },
                            ),
                            "/v1.41/images/fixture-image/json" => (
                                "200 OK",
                                json!({"Id":"fixture-image","Size":1,"RepoTags":state.image_tags}),
                            ),
                            "/config/" => ("200 OK", state.caddy.clone()),
                            "/load" => {
                                let config: Value = serde_json::from_slice(&bytes).unwrap();
                                state.loads += 1;
                                if state.reject_load {
                                    let key = &config["apps"]["tls"]["certificates"]["load_pem"][0]
                                        ["key"];
                                    ("400 Bad Request", json!({"message": key}))
                                } else {
                                    state.caddy = config;
                                    ("200 OK", Value::Null)
                                }
                            }
                            path if path == inspect => (
                                "200 OK",
                                json!({
                                    "Id":id,"Name":"/fixture","State":{
                                        "Running":state.running,"Pid":if state.running {4242} else {0}},
                                    "Config":{"Image":"nginx:fixture","Labels":{
                                        "elysian.managed":"true","elysian.website":"true",
                                        "elysian.website.project":"site-one",
                                        "elysian.website.kind":"html","elysian.website.version":"html"}},
                                    "Mounts":[{"Type":"bind","Source":"/srv/fixture/release","Destination":"/usr/share/nginx/html"}],
                                }),
                            ),
                            path if path == start || path == stop => {
                                state.power_calls += 1;
                                let running = path == start;
                                if running == state.running {
                                    ("304 Not Modified", Value::Null)
                                } else {
                                    if !state.acknowledge_only {
                                        state.running = running;
                                    }
                                    ("204 No Content", Value::Null)
                                }
                            }
                            path if path
                                == format!("/v1.41/containers/{}/json", "b".repeat(64)) =>
                            {
                                ("404 Not Found", json!({"message":"not found"}))
                            }
                            _ => state
                                .created_route(&uri, &bytes)
                                .unwrap_or_else(|| panic!("unexpected Docker probe: {uri}")),
                        };
                        let body = if matches!(status, "304 Not Modified" | "204 No Content") {
                            String::new()
                        } else {
                            body.to_string()
                        };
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
            websites,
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
