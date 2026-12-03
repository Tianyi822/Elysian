use super::*;
use serde_json::json;
use std::{fs, path::PathBuf};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    net::UnixListener,
};

const CONTAINER: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const VOLUME: &str = "elysian-agent-bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
const CONTAINERS: &str = "/v1.41/containers/json?all=1&filters=%7B%22label%22%3A%5B%22elysian.agent.execution%3Dtrue%22%5D%7D";
const VOLUMES: &str =
    "/v1.41/volumes?filters=%7B%22label%22%3A%5B%22elysian.agent.execution%3Dtrue%22%5D%7D";

struct Fixture(PathBuf);
impl Fixture {
    fn new() -> Self {
        let suffix = crate::harness::state::random_id().unwrap();
        let path = Path::new("/tmp").join(format!("ely-exec-{suffix}"));
        fs::create_dir(&path).unwrap();
        Self(path)
    }

    fn socket(&self) -> PathBuf {
        self.0.join("engine.sock")
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

struct Expected {
    method: &'static str,
    path: String,
    status: u16,
    value: Value,
}

fn get_request(path: impl Into<String>, value: Value) -> Expected {
    Expected {
        method: "GET",
        path: path.into(),
        status: 200,
        value,
    }
}

fn delete_request(path: String) -> Expected {
    Expected {
        method: "DELETE",
        path,
        status: 204,
        value: Value::Null,
    }
}

fn not_found(path: String) -> Expected {
    Expected {
        method: "GET",
        path,
        status: 404,
        value: Value::Null,
    }
}

async fn mock_engine(listener: UnixListener, requests: Vec<Expected>) {
    for Expected {
        method,
        path,
        status,
        value,
    } in requests
    {
        let (socket, _) = listener.accept().await.unwrap();
        let mut reader = BufReader::new(socket);
        let mut line = String::new();
        reader.read_line(&mut line).await.unwrap();
        assert_eq!(line.trim_end(), format!("{method} {path} HTTP/1.1"));
        loop {
            line.clear();
            assert!(reader.read_line(&mut line).await.unwrap() > 0);
            if line == "\r\n" {
                break;
            }
        }
        let body = if status == 204 {
            String::new()
        } else {
            value.to_string()
        };
        let response = format!(
            "HTTP/1.1 {status} status\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        reader
            .get_mut()
            .write_all(response.as_bytes())
            .await
            .unwrap();
    }
    // Catch an extra request, including a deletion that did not pass its ownership check.
    assert!(
        timeout(Duration::from_millis(30), listener.accept())
            .await
            .is_err()
    );
}

fn labels(identity: &str) -> Value {
    json!({LABEL:"true",IDENTITY:identity})
}

#[tokio::test]
async fn startup_recovers_container_and_volume_after_readback() {
    let fixture = Fixture::new();
    let socket = fixture.socket();
    let listener = UnixListener::bind(&socket).unwrap();
    let evidence = labels("task:one");
    let container = format!("/v1.41/containers/{CONTAINER}/json");
    let volume = format!("/v1.41/volumes/{VOLUME}");
    let requests = vec![
        get_request(CONTAINERS, json!([{"Id":CONTAINER,"Labels":evidence}])),
        get_request(
            container.clone(),
            json!({"Id":CONTAINER,"Config":{"Labels":evidence}}),
        ),
        delete_request(format!("/v1.41/containers/{CONTAINER}?force=1&v=1")),
        not_found(container),
        get_request(
            VOLUMES,
            json!({"Volumes":[{"Name":VOLUME,"Labels":evidence}]}),
        ),
        get_request(volume.clone(), json!({"Name":VOLUME,"Labels":evidence})),
        delete_request(volume.clone()),
        not_found(volume),
    ];
    let (result, ()) = tokio::join!(
        recover_startup(&fixture.0, &socket),
        mock_engine(listener, requests)
    );
    result.unwrap();
}

#[tokio::test]
async fn startup_refuses_changed_container_identity_and_unconfirmed_deletion() {
    let inspected = format!("/v1.41/containers/{CONTAINER}/json");
    for changed in [true, false] {
        let fixture = Fixture::new();
        let socket = fixture.socket();
        let listener = UnixListener::bind(&socket).unwrap();
        let evidence = json!({"Id":CONTAINER,"Config":{
            "Labels":labels(if changed { "another-task" } else { "task:one" }),
        }});
        let mut requests = vec![
            get_request(
                CONTAINERS,
                json!([{"Id":CONTAINER,"Labels":labels("task:one")}]),
            ),
            get_request(inspected.clone(), evidence.clone()),
        ];
        if !changed {
            requests.push(delete_request(format!(
                "/v1.41/containers/{CONTAINER}?force=1&v=1"
            )));
            requests.push(get_request(inspected.clone(), evidence));
        }
        let (result, ()) = tokio::join!(
            recover_startup(&fixture.0, &socket),
            mock_engine(listener, requests)
        );
        assert!(
            result
                .unwrap_err()
                .to_string()
                .contains("受管执行容器停止未确认")
        );
    }
}

#[tokio::test]
async fn absent_engine_blocks_when_either_execution_config_or_stdio_history_exists() {
    let fixture = Fixture::new();
    let config = fixture.0.join("config/agent");
    fs::create_dir_all(&config).unwrap();
    let socket = fixture.socket();
    recover_startup(&fixture.0, &socket).await.unwrap();
    fs::write(
        config.join("execution.json"),
        br#"{"schema":1,"profiles":[{"enabled":false}],"grants":[]}"#,
    )
    .unwrap();
    assert!(recover_startup(&fixture.0, &socket).await.is_err());
    fs::remove_file(config.join("execution.json")).unwrap();
    fs::write(
        config.join("mcp-servers.json"),
        br#"{"version":1,"servers":[{"transport":"container-stdio","active":false}]}"#,
    )
    .unwrap();
    assert!(recover_startup(&fixture.0, &socket).await.is_err());
    fs::write(
        config.join("mcp-servers.json"),
        br#"{"version":1,"servers":[{"transport":"streamable-http"}]}"#,
    )
    .unwrap();
    recover_startup(&fixture.0, &socket).await.unwrap();
}
