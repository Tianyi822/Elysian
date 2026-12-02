use super::{API, COOKIE, Fixture, call, decode, post, request};
use axum::http::{Method, StatusCode};
use elysian_panel::{
    docker::{Mode, Policy},
    http::Entry,
    maintenance::Maintenance,
    startup,
};
use serde_json::{Value, json};
use std::{
    ffi::OsString,
    path::PathBuf,
    process::{Command, Output},
    time::Duration,
};
use tokio::time::{Instant, sleep};

const NETWORK: &str = "elysian-db-shared";
const NETWORK_NAME: &[&str] = &["network", "inspect", "--format", "{{.Id}}", NETWORK];

#[tokio::test]
#[ignore = "requires an isolated Docker Engine with the frozen Go database test images"]
async fn official_images_work_through_panel_creation_and_removal() {
    let socket = std::env::var_os("ELYSIAN_TEST_DOCKER_EXEC_SOCKET")
        .unwrap_or_else(|| OsString::from("/var/run/docker.sock"));
    let cli = DockerCli(format!("unix://{}", socket.to_string_lossy()));
    assert!(
        cli.run(&["version", "--format", "{{.Server.APIVersion}}"])
            .status
            .success()
    );
    let network = NetworkGuard::new(&cli);
    for (engine, repo, version, variable, client) in [
        ("MySQL", "mysql", "8.0", "MYSQL_PWD", "mysql"),
        ("MariaDB", "mariadb", "10.11", "MYSQL_PWD", "mariadb"),
        ("Redis", "redis", "7", "REDISCLI_AUTH", "redis-cli"),
    ] {
        let image = format!("{repo}:{version}");
        let image_id = cli.required(&["image", "inspect", "--format", "{{.Id}}", &image]);
        let fixture = Fixture::new();
        let nonce = fixture.0.file_name().unwrap().to_string_lossy();
        let name = format!("ely-rust-db-{}", &nonce[nonce.len() - 20..]);
        assert!(!cli.run(&["container", "inspect", &name]).status.success());
        let container = ContainerGuard {
            cli: &cli,
            name: &name,
        };
        let docker = startup::discover_docker(
            Mode::Container,
            PathBuf::from(&socket),
            Policy {
                mount_root: "/srv".into(),
                reserved_ports: [22, 48100, 48101],
            },
            &fixture.0,
        )
        .await;
        assert!(docker.service().is_some());
        let routes = fixture
            .signed_panel()
            .with_container_databases(&fixture.0, docker)
            .with_maintenance(Maintenance::new(&fixture.0))
            .router(Entry::Public);
        let (status, _, body) = call(
            &routes,
            post(
                API,
                json!({
                    "containerName":name, "engine":engine, "versionTag":version,
                    "imageId":image_id, "accessScope":"container-network"
                }),
                COOKIE,
            ),
        )
        .await;
        assert_eq!(
            status,
            StatusCode::CREATED,
            "{engine}: {}",
            String::from_utf8_lossy(&body)
        );
        let instance = &decode(&body)["instance"];
        let id = instance["id"].as_str().unwrap();
        let volume = instance["volumeName"].as_str().unwrap();
        assert_eq!(instance["engine"], engine);
        assert_eq!(instance["ports"][0]["hostPort"], Value::Null);
        let (status, _, body) = call(&routes, request(Method::POST, id, "reveal", json!({}))).await;
        assert_eq!(status, StatusCode::OK);
        let secret = decode(&body);
        let password = secret["password"].as_str().unwrap();
        assert!(!password.is_empty());
        let command = if engine == "Redis" {
            vec![client, "-h", "127.0.0.1", "--raw", "PING"]
        } else {
            vec![
                client,
                "--protocol=TCP",
                "-h127.0.0.1",
                "-uroot",
                "--connect-timeout=3",
                "--batch",
                "--skip-column-names",
                "-e",
                "SELECT 1",
            ]
        };
        let expected = if engine == "Redis" { "PONG" } else { "1" };
        login(&cli, id, variable, password, &command, expected).await;
        if engine == "Redis" {
            for (args, expected) in [
                (
                    &[
                        "redis-cli",
                        "--raw",
                        "ACL",
                        "SETUSER",
                        "migration_fixture",
                        "on",
                        "nopass",
                        "+ping",
                    ][..],
                    "OK",
                ),
                (&["redis-cli", "--raw", "ACL", "SAVE"][..], "OK"),
            ] {
                assert_eq!(
                    exec(&cli, id, variable, password, args).as_deref(),
                    Some(expected)
                );
            }
            cli.required(&["restart", id]);
            login(&cli, id, variable, password, &command, expected).await;
            let acl = exec(
                &cli,
                id,
                variable,
                password,
                &["redis-cli", "--json", "ACL", "GETUSER", "migration_fixture"],
            )
            .unwrap();
            let acl = decode(acl.as_bytes());
            assert!(
                acl["flags"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|flag| flag == "nopass")
            );
        }
        let (status, _, body) = call(
            &routes,
            request(
                Method::DELETE,
                id,
                "container",
                json!({"confirm":"DELETE_CONTAINER_AND_DATA"}),
            ),
        )
        .await;
        assert_eq!(
            status,
            StatusCode::OK,
            "{engine}: {}",
            String::from_utf8_lossy(&body)
        );
        assert!(!cli.run(&["container", "inspect", id]).status.success());
        assert!(!cli.run(&["volume", "inspect", volume]).status.success());
        assert_eq!(
            decode(&std::fs::read(fixture.0.join("config/databases.json")).unwrap()),
            json!([])
        );
        drop(container);
        eprintln!("{engine} {version}: creation, credential receipt, login and removal passed");
    }
    drop(network);
}

async fn login(
    cli: &DockerCli,
    id: &str,
    variable: &str,
    password: &str,
    command: &[&str],
    expected: &str,
) {
    let deadline = Instant::now() + Duration::from_secs(120);
    loop {
        if exec(cli, id, variable, password, command).as_deref() == Some(expected) {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "database did not accept its generated administrator credential"
        );
        sleep(Duration::from_secs(1)).await;
    }
}

fn exec(
    cli: &DockerCli,
    id: &str,
    variable: &str,
    password: &str,
    args: &[&str],
) -> Option<String> {
    let output = cli
        .command()
        .args(["exec", "--env", variable, id])
        .args(args)
        .env(variable, password)
        .output()
        .unwrap();
    output
        .status
        .success()
        .then(|| String::from_utf8_lossy(&output.stdout).trim().to_owned())
}

struct DockerCli(String);

impl DockerCli {
    fn command(&self) -> Command {
        let mut command = Command::new("docker");
        command.args(["--host", &self.0]);
        command
    }

    fn run(&self, args: &[&str]) -> Output {
        self.command().args(args).output().unwrap()
    }

    fn required(&self, args: &[&str]) -> String {
        let output = self.run(args);
        assert!(output.status.success(), "docker command failed: {args:?}");
        String::from_utf8(output.stdout).unwrap().trim().into()
    }
}

struct NetworkGuard<'a> {
    cli: &'a DockerCli,
    preexisting: bool,
}

impl<'a> NetworkGuard<'a> {
    fn new(cli: &'a DockerCli) -> Self {
        Self {
            cli,
            preexisting: cli.run(NETWORK_NAME).status.success(),
        }
    }
}

impl Drop for NetworkGuard<'_> {
    fn drop(&mut self) {
        if !self.preexisting {
            let result = self.cli.run(NETWORK_NAME);
            if result.status.success() {
                let id = String::from_utf8_lossy(&result.stdout);
                let _ = self.cli.run(&["network", "rm", id.trim()]);
            }
        }
    }
}

struct ContainerGuard<'a> {
    cli: &'a DockerCli,
    name: &'a str,
}

impl Drop for ContainerGuard<'_> {
    fn drop(&mut self) {
        let container = self.cli.run(&[
            "container",
            "inspect",
            "--format",
            "{{.Id}} {{index .Config.Labels \"elysian.database.volume\"}}",
            self.name,
        ]);
        if container.status.success() {
            let facts = String::from_utf8_lossy(&container.stdout);
            if let Some((id, volume)) = facts.trim().split_once(' ')
                && volume.starts_with("elysian-db-")
            {
                let _ = self.cli.run(&["container", "rm", "--force", id]);
                let _ = self.cli.run(&["volume", "rm", volume]);
            }
        }
    }
}
