use super::*;
use std::ffi::OsString;

#[test]
#[ignore = "requires an isolated Docker Engine and the official nginx/go images"]
fn deploys_sources_and_rolls_back() {
    let socket = std::env::var_os("ELYSIAN_TEST_DOCKER_EXEC_SOCKET")
        .unwrap_or_else(|| OsString::from("/var/run/docker.sock"));
    let fixture = Fixture::new();
    let mount = fs::canonicalize(&fixture.0).unwrap();
    let root = mount.join(".Elysian");
    let docker = DockerCleanup {
        socket: format!("unix://{}", socket.to_string_lossy()),
        fixture: &root,
        mount: &mount,
    };
    assert!(docker.command(&["version"]).status.success());
    let listen = || TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let (frontend, backend, site, go_site) = (listen(), listen(), listen(), listen());
    let addr = frontend.local_addr().unwrap();
    let site_addr = site.local_addr().unwrap();
    let go_addr = go_site.local_addr().unwrap();
    let session = "live-website-fixture";
    let stamp = "2026-10-02T06:00:00.000Z";
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64;
    let fetched = time::OffsetDateTime::now_utc()
        .format(&time::format_description::well_known::Rfc3339)
        .unwrap();
    let runtime = |version, image| json!({"version":version,"image":image,"maintenance":"maintained","checkedAt":"2026-10-02"});
    for (name, value) in [
        (
            "config/panel-network.json",
            json!({"frontendPort":addr.port(),"backendPort":backend.local_addr().unwrap().port()}),
        ),
        (
            "config/panel-credentials.json",
            json!({"version":1,"username":"fixture","passwordHash":"unused","passwordChangedAt":stamp}),
        ),
        (
            "state/panel-sessions.json",
            json!({"version":1,"sessions":[{"id":session,"createdAt":now,"lastUsedAt":now,"pwdEpoch":stamp}]}),
        ),
        (
            "state/website-runtime-catalog.json",
            json!({"catalog":{
            "java":[runtime("21.0.0+35","eclipse-temurin:21_35-jre")],
            "node":[runtime("22.15.2","node:22.15.2")],
            "go":[runtime("1.27.4","golang:1.27.4")],
            "python":[runtime("3.13.1","python:3.13.1-slim")]
        },"fetchedAt":fetched,"stale":false,"detail":null}),
        ),
    ] {
        let target = root.join(name);
        fs::create_dir_all(target.parent().unwrap()).unwrap();
        fs::write(&target, value.to_string()).unwrap();
        fs::set_permissions(target, fs::Permissions::from_mode(0o600)).unwrap();
    }
    drop((frontend, backend, site, go_site));
    let panel_log_path = fixture.0.join("panel.log");
    let panel_log = fs::File::create(&panel_log_path).unwrap();
    let mut panel = Serving(
        fixture
            .panel()
            .env("ELYSIAN_BARE_METAL", "1")
            .env("ELYSIAN_DOCKER_MOUNT_ROOT", &mount)
            .env("ELYSIAN_DOCKER_SOCKET", socket)
            .env("ELYSIAN_CADDY_SOCKET", mount.join("missing-caddy.sock"))
            .env("ELYSIAN_DEPLOY_TIMEOUT_SECONDS", "150")
            .stdout(Stdio::piped())
            .stderr(panel_log)
            .spawn()
            .unwrap(),
    );
    wait_for_health(&mut panel, addr);
    let cookie = format!("elysian_session={session}");
    let api = |method: &str, path: &str, value: Value, status| {
        let response =
            request_with_cookie(addr, None, method, path, &value.to_string(), Some(&cookie))
                .unwrap();
        decode(&response, status)
    };
    let deployment = |source: &Value, project: Value, name: &str, port, config: Value| {
        json!({
            "requestId":uuid(), "sourceId":source["id"], "projectId":project, "name":name, "port":port,
            "access":{"mode":"direct"}, "config":config,
        })
    };
    let prefix = "/api/websites/deployments";
    let submit = |request: &Value| api("POST", prefix, request.clone(), 202);
    let wait = |task: &Value, target| {
        let id = task["id"].as_str().unwrap();
        let deadline = Instant::now() + Duration::from_secs(160);
        loop {
            let task = api("GET", &format!("{prefix}/{id}"), Value::Null, 200);
            if task["state"] == target {
                return task;
            }
            assert!(
                Instant::now() < deadline
                    && !matches!(
                        task["state"].as_str(),
                        Some("failed" | "unknown" | "cancelled" | "succeeded" | "interrupted")
                    ),
                "expected {target}, got {task}, server: {}",
                fs::read_to_string(&panel_log_path).unwrap()
            );
            sleep(Duration::from_millis(100));
        }
    };

    let first = upload(
        addr,
        &cookie,
        &[("index.html", "rust website revision one")],
    );
    let static_config = |source: &Value, artifact| {
        json!({
            "candidateId":source["report"]["candidates"][0]["id"], "target":"static", "artifact":artifact, "skipTests":true,
        })
    };
    let input = deployment(
        &first,
        json!(""),
        "Rust website fixture",
        site_addr.port(),
        static_config(&first, "."),
    );
    let queued = submit(&input);
    assert_eq!(queued["state"], "queued");
    assert_eq!(submit(&input)["id"], queued["id"]);
    let mut changed = input;
    changed["name"] = json!("changed after receipt");
    api("POST", prefix, changed, 400);
    let first = wait(&queued, "succeeded");
    let check_site = |addr, text: &str| {
        let response = request_with_cookie(addr, None, "GET", "/", "", None).unwrap();
        assert!(
            response.starts_with("HTTP/1.1 200 ") && response.contains(text),
            "{response}"
        );
    };
    check_site(site_addr, "rust website revision one");
    let second = upload(
        addr,
        &cookie,
        &[
            ("index.html", "rust website revision two"),
            ("dist/index.html", "selected revision two"),
            ("out/index.html", "other revision"),
        ],
    );
    let queued = submit(&deployment(
        &second,
        first["projectId"].clone(),
        "Rust website fixture",
        site_addr.port(),
        static_config(&second, "missing"),
    ));
    let waiting = wait(&queued, "awaiting-config");
    assert!(waiting["artifacts"].as_array().unwrap().len() >= 2);
    let resume = format!("{prefix}/{}/resume", queued["id"].as_str().unwrap());
    api("POST", &resume, static_config(&second, "dist"), 202);
    let second = wait(&queued, "succeeded");
    assert_ne!(first["release"]["id"], second["release"]["id"]);
    check_site(site_addr, "selected revision two");
    let project = first["projectId"].as_str().unwrap();
    let rollback = api(
        "POST",
        &format!("{prefix}/rollback/{project}"),
        Value::Null,
        202,
    );
    let rolled_back = wait(&rollback, "succeeded");
    assert_eq!(first["release"]["id"], rolled_back["release"]["id"]);
    check_site(site_addr, "rust website revision one");
    api(
        "DELETE",
        &format!("/api/websites/{project}"),
        json!({"confirm":"DELETE_WEBSITE_AND_DATA"}),
        200,
    );

    let program = format!(
        r#"package main
import ("fmt"; "net/http")
func main() {{ http.HandleFunc("/", func(w http.ResponseWriter, r *http.Request) {{fmt.Fprintln(w, "built in isolated Docker")}}); if err := http.ListenAndServe(":{0}", nil); err != nil {{ panic(err) }} }}
"#,
        go_addr.port()
    );
    let go = upload(
        addr,
        &cookie,
        &[
            ("go.mod", "module fixture.invalid/website\n\ngo 1.27\n"),
            ("main.go", &program),
        ],
    );
    let go_config = json!({"candidateId":go["report"]["candidates"][0]["id"],"target":"service",
        "buildVersion":"1.27.4","runtimeVersion":"1.27.4","command":"/app/server","skipTests":true});
    let build = submit(&deployment(
        &go,
        json!(""),
        "Rust Go build fixture",
        go_addr.port(),
        go_config.clone(),
    ));
    let built = wait(&build, "succeeded");
    check_site(go_addr, "built in isolated Docker");
    let logs = api(
        "GET",
        &format!("{prefix}/{}/logs", built["id"].as_str().unwrap()),
        Value::Null,
        200,
    );
    assert!(logs["lines"].to_string().contains("构建完成"), "{logs}");

    let mut broken_config = go_config.clone();
    broken_config["command"] = json!("/app/nonexistent");
    let broken = submit(&deployment(
        &go,
        built["projectId"].clone(),
        "Rust Go build fixture",
        go_addr.port(),
        broken_config,
    ));
    let failure = wait(&broken, "failed");
    assert!(failure["pending"].is_null(), "{failure}");
    check_site(go_addr, "built in isolated Docker");

    let mut slow = go_config;
    slow["buildSteps"] = json!(["sleep 120"]);
    let building = submit(&deployment(
        &go,
        built["projectId"].clone(),
        "Rust Go build fixture",
        go_addr.port(),
        slow,
    ));
    wait(&building, "building");
    api(
        "POST",
        &format!("{prefix}/{}/cancel", building["id"].as_str().unwrap()),
        Value::Null,
        202,
    );
    wait(&building, "cancelled");
    check_site(go_addr, "built in isolated Docker");
    api(
        "DELETE",
        &format!("/api/websites/{}", built["projectId"].as_str().unwrap()),
        json!({"confirm":"DELETE_WEBSITE_AND_DATA"}),
        200,
    );

    for id in [
        &first["id"],
        &second["id"],
        &built["id"],
        &building["id"],
        &broken["id"],
    ] {
        assert!(
            !root
                .join("tmp/website-sources")
                .join(format!("{}-output", id.as_str().unwrap()))
                .exists()
        );
    }
    panel.stop();
}

fn decode(response: &str, status: u16) -> Value {
    assert!(
        response.starts_with(&format!("HTTP/1.1 {status} ")),
        "{response}"
    );
    serde_json::from_str(response.split_once("\r\n\r\n").unwrap().1).unwrap()
}

fn upload(addr: SocketAddr, cookie: &str, files: &[(&str, &str)]) -> Value {
    let mut archive = tar::Builder::new(flate2::write::GzEncoder::new(
        Vec::new(),
        flate2::Compression::fast(),
    ));
    for (name, text) in files {
        let mut header = tar::Header::new_gnu();
        header.set_mode(0o644);
        header.set_size(text.len() as u64);
        archive
            .append_data(&mut header, name, text.as_bytes())
            .unwrap();
    }
    let bytes = archive.into_inner().unwrap().finish().unwrap();
    let mut connection = TcpStream::connect_timeout(&addr, Duration::from_secs(1)).unwrap();
    connection
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    write!(connection, "POST /api/websites/sources/archive HTTP/1.1\r\nHost: {addr}\r\nOrigin: http://{addr}\r\nCookie: {cookie}\r\nConnection: close\r\nX-File-Name: fixture.tar.gz\r\nContent-Length: {}\r\n\r\n", bytes.len()).unwrap();
    connection.write_all(&bytes).unwrap();
    let mut response = String::new();
    connection.read_to_string(&mut response).unwrap();
    decode(&response, 201)
}

fn uuid() -> String {
    let mut bytes = [0; 16];
    getrandom::fill(&mut bytes).unwrap();
    let hex = format!("{:032x}", u128::from_be_bytes(bytes));
    format!(
        "{}-{}-{}-{}-{}",
        &hex[..8],
        &hex[8..12],
        &hex[12..16],
        &hex[16..20],
        &hex[20..]
    )
}

struct DockerCleanup<'a> {
    socket: String,
    fixture: &'a Path,
    mount: &'a Path,
}

impl DockerCleanup<'_> {
    fn command(&self, args: &[&str]) -> Output {
        Command::new("docker")
            .arg("--host")
            .arg(&self.socket)
            .args(args)
            .output()
            .unwrap()
    }
}

impl Drop for DockerCleanup<'_> {
    fn drop(&mut self) {
        let report = self.command(&["ps", "-aq", "--filter", "label=elysian.managed=true"]);
        let owner =
            fs::read_to_string(self.fixture.join("state/website-deployments/owner-id")).ok();
        for id in String::from_utf8_lossy(&report.stdout).lines() {
            let report = self.command(&["inspect", id]);
            let Ok(rows) = serde_json::from_slice::<Vec<Value>>(&report.stdout) else {
                continue;
            };
            for row in rows {
                let temporary = owner.as_ref().is_some_and(|owner| {
                    row["Config"]["Labels"]["elysian.website.deployment-owner"] == owner.trim()
                });
                let mounted = row["Mounts"].as_array().into_iter().flatten().any(|mount| {
                    mount["Source"]
                        .as_str()
                        .is_some_and(|source| Path::new(source).starts_with(self.mount))
                });
                if temporary || mounted {
                    let _ = self.command(&["rm", "-f", "-v", id]);
                }
            }
        }
    }
}
