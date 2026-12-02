use super::*;
use std::{
    ffi::OsString,
    process::{Command, Output},
};

const NETWORK: &str = "elysian-db-shared";

struct DockerFixtures {
    socket: PathBuf,
    ledger: PathBuf,
    names: Vec<String>,
    network_owned: bool,
}

impl DockerFixtures {
    fn new(socket: PathBuf, ledger: PathBuf) -> Self {
        let mut this = Self {
            socket,
            ledger,
            names: Vec::new(),
            network_owned: false,
        };
        let existing = this.cli(&["network", "inspect", NETWORK]).status.success();
        this.network_owned = !existing;
        this
    }

    fn cli(&self, args: &[&str]) -> Output {
        self.command()
            .args(args)
            .output()
            .expect("Docker CLI is installed")
    }

    fn command(&self) -> Command {
        let mut command = Command::new("docker");
        command
            .arg("--host")
            .arg(format!("unix://{}", self.socket.display()));
        command
    }
}

impl Drop for DockerFixtures {
    fn drop(&mut self) {
        for name in &self.names {
            let volume = self.cli(&[
                "inspect",
                "--format",
                r#"{{index .Config.Labels "elysian.database.volume"}}"#,
                name,
            ]);
            let _ = self.cli(&["rm", "-f", name]);
            if volume.status.success() {
                let name = String::from_utf8_lossy(&volume.stdout);
                if name.trim().starts_with("elysian-db-") {
                    let _ = self.cli(&["volume", "rm", name.trim()]);
                }
            }
        }
        if let Ok(records) = fs::read_dir(&self.ledger) {
            for record in records.flatten() {
                let value = fs::read(record.path())
                    .ok()
                    .and_then(|raw| serde_json::from_slice::<Value>(&raw).ok());
                let Some(value) = value else { continue };
                if !self.names.iter().any(|name| value["instanceName"] == *name) {
                    continue;
                }
                for volume in value["writes"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|write| write["volume"].as_str())
                    .filter(|volume| volume.starts_with("elysian-db-"))
                {
                    let _ = self.cli(&["volume", "rm", volume]);
                }
            }
        }
        if self.network_owned {
            let _ = self.cli(&["network", "rm", NETWORK]);
        }
    }
}

async fn terminal_task(path: &Path) -> Value {
    tokio::time::timeout(Duration::from_secs(150), async {
        loop {
            let row: Value = serde_json::from_slice(&fs::read(path).unwrap()).unwrap();
            if row["state"] != "running" {
                return row;
            }
            tokio::time::sleep(Duration::from_millis(150)).await;
        }
    })
    .await
    .unwrap_or_else(|_| {
        panic!(
            "database did not become terminal: {}",
            fs::read_to_string(path).unwrap_or_default()
        )
    })
}

#[tokio::test]
#[ignore = "requires an isolated Docker Engine with MySQL, MariaDB and Redis fixture images"]
async fn creates_and_reuses_official_database_engines() {
    let socket = std::env::var_os("ELYSIAN_TEST_DOCKER_EXEC_SOCKET")
        .unwrap_or_else(|| OsString::from("/var/run/docker.sock"));
    let path = std::env::temp_dir().join(format!("live-{}", crate::random_id::uuid_v4().unwrap()));
    fs::DirBuilder::new().mode(0o700).create(&path).unwrap();
    let root = Fixture(path);
    let ledger = root.0.join("state/agent-database-provisions");
    let mut fixtures = DockerFixtures::new(socket.into(), ledger.clone());
    assert!(fixtures.cli(&["version"]).status.success());
    let barrier = Arc::new(ProvisionBarrier::new(ledger.clone()));
    let docker = crate::docker::Docker::discover_with_state(
        Mode::Container,
        fixtures.socket.clone(),
        Policy {
            mount_root: "/srv".into(),
            reserved_ports: [22, 48100, 48101],
        },
        &root.0,
        barrier.clone(),
    )
    .await;
    let service = Arc::new(
        Service::new(&root.0, docker.clone(), None)
            .unwrap()
            .with_provision(barrier),
    );
    let capacity = HostCapacity::new(Arc::new(Host(AtomicU32::new(1_024_000))));
    let cancel = CancellationToken::new();

    for (index, engine, image, version, auth, client) in [
        (1, "MySQL", "mysql:8.0", "8.0", "MYSQL_PWD", "mysql"),
        (
            2,
            "MariaDB",
            "mariadb:10.11",
            "10.11",
            "MYSQL_PWD",
            "mariadb",
        ),
        (3, "Redis", "redis:7", "7", "REDISCLI_AUTH", "redis-cli"),
    ] {
        assert!(
            fixtures.cli(&["image", "inspect", image]).status.success(),
            "missing fixture image {image}"
        );
        let name = format!(
            "ely-rust-fixture-db-{}",
            crate::random_id::uuid_v4().unwrap()
        );
        fixtures.names.push(name.clone());
        let mut id = String::new();
        for (offset, database) in [(0, "tenant_orders"), (10, "tenant_second")] {
            let request = format!("{:064x}", index + offset);
            let mut arguments = json!({"engine":engine, "version":version, "database":database, "requestId":request});
            if offset == 0 {
                arguments["newInstance"] = true.into();
                arguments["instanceName"] = name.clone().into();
                arguments["resourceTier"] = "small".into();
                arguments["networkScope"] = "container-network".into();
            } else {
                arguments["instance"] = id.clone().into();
            }
            let input = ProvisionInput::parse(&to_raw_value(&arguments).unwrap()).unwrap();
            let result = service
                .clone()
                .submit_provision(input, capacity.clone(), cancel.clone(), ())
                .await
                .unwrap_or_else(|error| match error {
                    ProvisionRejection::BeforeDispatch(_, reason) => panic!("{engine}: {reason}"),
                    ProvisionRejection::Indeterminate => {
                        panic!("{engine}: admission not confirmed")
                    }
                });
            let task_id = result["task"]["id"].as_str().unwrap();
            let task = terminal_task(&ledger.join(format!("{task_id}.json"))).await;
            assert_eq!(task["state"], "succeeded", "{engine}: {task}");
            let receipt = &task["result"];
            if offset == 0 {
                assert_eq!(receipt["action"], "create");
                assert_eq!(receipt["instance"]["resourceTier"], "small");
                id = receipt["instance"]["id"].as_str().unwrap().into();
            } else {
                assert_eq!(receipt["action"], "reuse");
                assert_eq!(receipt["instance"]["id"], id);
            }
            let username = receipt["username"].as_str().unwrap();
            let secret = service.reveal(&id, database, username).await.ok().unwrap();
            let credentials = serde_json::to_value(secret).unwrap();
            let password = credentials["password"].as_str().unwrap();
            assert!(!task.to_string().contains(password));
            let mut command = fixtures.command();
            command
                .env(auth, password)
                .args(["exec", "-e", auth, &id, client]);
            if engine == "Redis" {
                command.args([
                    "--user",
                    username,
                    "--raw",
                    "SET",
                    &format!("{database}:test"),
                    "works",
                ]);
            } else {
                command.args([
                    "--protocol=TCP",
                    "-h127.0.0.1",
                    "--batch",
                    "--skip-column-names",
                    &format!("-u{username}"),
                    database,
                    "-e",
                    "CREATE TABLE fixture (id INT); SELECT COUNT(*) FROM fixture;",
                ]);
            }
            let query = command.output().unwrap();
            assert!(
                query.status.success(),
                "{engine}: {}",
                String::from_utf8_lossy(&query.stderr)
            );
            assert_eq!(
                String::from_utf8_lossy(&query.stdout).trim(),
                if engine == "Redis" { "OK" } else { "0" }
            );
            if engine == "Redis" {
                let denied = fixtures
                    .command()
                    .env(auth, password)
                    .args([
                        "exec",
                        "-e",
                        auth,
                        &id,
                        client,
                        "--user",
                        username,
                        "--raw",
                        "SET",
                        "other_tenant:test",
                        "denied",
                    ])
                    .output()
                    .unwrap();
                assert!(
                    format!(
                        "{}{}",
                        String::from_utf8_lossy(&denied.stdout),
                        String::from_utf8_lossy(&denied.stderr)
                    )
                    .contains("NOPERM")
                );
                if offset == 10 {
                    assert!(fixtures.cli(&["restart", &id]).status.success());
                    let read_back = tokio::time::timeout(Duration::from_secs(20), async {
                        loop {
                            let read = fixtures
                                .command()
                                .env(auth, password)
                                .args([
                                    "exec",
                                    "-e",
                                    auth,
                                    &id,
                                    client,
                                    "--user",
                                    username,
                                    "--raw",
                                    "GET",
                                    &format!("{database}:test"),
                                ])
                                .output()
                                .unwrap();
                            if read.status.success() && read.stdout.trim_ascii() == b"works" {
                                break;
                            }
                            tokio::time::sleep(Duration::from_millis(200)).await;
                        }
                    })
                    .await;
                    assert!(read_back.is_ok(), "Redis user or data was lost on restart");
                }
            } else {
                let denied = fixtures
                    .command()
                    .env(auth, password)
                    .args([
                        "exec",
                        "-e",
                        auth,
                        &id,
                        client,
                        "--protocol=TCP",
                        "-h127.0.0.1",
                        &format!("-u{username}"),
                        "-e",
                        "CREATE DATABASE outside_tenant_scope",
                    ])
                    .output()
                    .unwrap();
                assert!(!denied.status.success());
                assert!(String::from_utf8_lossy(&denied.stderr).contains("denied"));
            }
        }
        let inspected = fixtures.cli(&[
            "inspect",
            "--format",
            "{{.HostConfig.Memory}} {{.HostConfig.NanoCpus}} {{.HostConfig.PidsLimit}}",
            &id,
        ]);
        assert_eq!(
            String::from_utf8_lossy(&inspected.stdout).trim(),
            "536870912 500000000 256"
        );
        service
            .remove(&id)
            .await
            .unwrap_or_else(|error| panic!("{engine}: {}", error.1));
        assert!(!fixtures.cli(&["inspect", &id]).status.success());
    }
    docker.close().await;
}
