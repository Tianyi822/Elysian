use super::*;
use serde_json::json;
use std::{fs, path::PathBuf};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    net::UnixListener,
};
use tokio_util::task::AbortOnDropHandle;

const DIGEST: &str = "sha256:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

struct Scratch(PathBuf);
impl Scratch {
    fn new() -> Self {
        let mut random = [0; 8];
        getrandom::fill(&mut random).unwrap();
        let path = std::env::temp_dir().join(format!("rt-{:016x}", u64::from_ne_bytes(random)));
        fs::create_dir(&path).unwrap();
        Self(path)
    }
}
impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

type Response = (Method, String, u16, String);

fn docker(scratch: &Scratch, responses: Vec<Response>) -> (Engine, AbortOnDropHandle<()>) {
    let socket = scratch.0.join("d.sock");
    let listener = UnixListener::bind(&socket).unwrap();
    let engine = Engine::new(socket, scratch.0.join("unused")).unwrap();
    let task = AbortOnDropHandle::new(tokio::spawn(async move {
        for (method, path, status, body) in responses {
            let (socket, _) = listener.accept().await.unwrap();
            let mut socket = BufReader::new(socket);
            let mut line = String::new();
            socket.read_line(&mut line).await.unwrap();
            assert_eq!(line.trim_end(), format!("{method} /v1.41{path} HTTP/1.1"));
            loop {
                line.clear();
                assert_ne!(socket.read_line(&mut line).await.unwrap(), 0);
                if line == "\r\n" {
                    break;
                }
            }
            let head = format!(
                "HTTP/1.1 {status} fixture\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            socket.get_mut().write_all(head.as_bytes()).await.unwrap();
            socket.get_mut().write_all(body.as_bytes()).await.unwrap();
        }
        assert!(
            tokio::time::timeout(Duration::from_millis(30), listener.accept())
                .await
                .is_err()
        );
    }));
    (engine, task)
}

fn image_path(image: &str) -> String {
    format!(
        "/images/{}/json",
        utf8_percent_encode(image, NON_ALPHANUMERIC)
    )
}

fn local_image(reference: &str) -> Value {
    json!({"Os":"linux","Architecture":"arm64","RepoDigests":[reference],"Config":{"Volumes":null}})
}

fn daemon() -> Response {
    (
        Method::GET,
        "/info".into(),
        200,
        json!({"OSType":"linux","Architecture":"aarch64"}).to_string(),
    )
}

#[tokio::test]
async fn resolves_preset_alias_and_remote_mcp_platform_without_mutation() {
    let scratch = Scratch::new();
    let tag = "docker.io/library/bash:5.2.37";
    let pin = format!("docker.io/library/bash@{DIGEST}");
    let (engine, server) = docker(
        &scratch,
        vec![
            daemon(),
            (
                Method::GET,
                image_path(tag),
                200,
                local_image(&format!("bash@{DIGEST}")).to_string(),
            ),
            (
                Method::GET,
                image_path(&pin),
                200,
                local_image(&format!("library/bash@{DIGEST}")).to_string(),
            ),
        ],
    );
    let env = engine.resolve_runtime("bash").await.unwrap();
    assert_eq!(env.profile.image, pin);
    assert_eq!(env.profile.name, "bash 5.2.37");
    assert_eq!(env.platform, "linux/arm64");
    assert!(!env.requires_download);
    server.await.unwrap();

    let image = format!("example.test/tools@{DIGEST}");
    let dist = json!({
        "Descriptor":{"digest":DIGEST},
        "Platforms":[{"os":"linux","architecture":"arm64","variant":"v8"}]
    });
    let scratch = Scratch::new();
    let (engine, server) = docker(
        &scratch,
        vec![
            daemon(),
            (Method::GET, image_path(&image), 404, String::new()),
            (
                Method::GET,
                format!(
                    "/distribution/{}/json",
                    utf8_percent_encode(&image, NON_ALPHANUMERIC)
                ),
                200,
                dist.to_string(),
            ),
        ],
    );
    let env = engine.resolve_mcp_runtime(&image).await.unwrap();
    assert_eq!(env.profile.id, "runtime-mcp");
    assert_eq!(env.profile.image, image);
    assert!(env.requires_download);
    server.await.unwrap();
}

#[tokio::test]
async fn approved_pull_requires_readback_and_preserves_unknown_results() {
    let reference = format!("nginx@{DIGEST}");
    let path = format!(
        "/images/create?fromImage={}&platform=linux%2Farm64",
        utf8_percent_encode(&reference, NON_ALPHANUMERIC)
    );
    let mut approved = Environment {
        profile: profile("bash", reference.clone(), "bash"),
        version: "configured".into(),
        platform: "linux/arm64".into(),
        requires_download: false,
    };
    let missing = (Method::GET, image_path(&reference), 404, String::new());
    let scratch = Scratch::new();
    let (engine, server) = docker(&scratch, vec![missing.clone()]);
    let cancel = CancellationToken::new();
    assert_eq!(
        engine
            .ensure_runtime(&approved, &cancel, |_| std::future::ready(Ok(())))
            .await,
        Err(Error::MissingImage)
    );
    server.await.unwrap();

    approved.requires_download = true;
    for (event, expected, verified) in [
        (
            r#"{"id":"layer","progressDetail":{"current":3,"total":5}}"#,
            Ok(()),
            true,
        ),
        (
            r#"{"id":"layer","progressDetail":{"current":3,"total":5}}"#,
            Err(Error::PullUnknown),
            false,
        ),
        (r#"{"error":"refused"}"#, Err(Error::PullFailed), false),
        (r#"{"id":"partial""#, Err(Error::PullUnknown), false),
    ] {
        let mut responses = vec![
            missing.clone(),
            (Method::POST, path.clone(), 200, event.into()),
        ];
        if event.starts_with(r#"{"id":"layer""#) {
            if verified {
                responses.push((
                    Method::GET,
                    image_path(&reference),
                    200,
                    local_image(&reference).to_string(),
                ));
            } else {
                responses.push(missing.clone());
            }
        }
        let scratch = Scratch::new();
        let (engine, server) = docker(&scratch, responses);
        let mut progress = Vec::new();
        let result = engine
            .ensure_runtime(&approved, &cancel, |report| {
                progress.push(report);
                std::future::ready(Ok(()))
            })
            .await;
        assert_eq!(result, expected);
        assert_eq!(progress.first().unwrap().state, "pulling");
        if verified {
            assert_eq!(
                progress[1],
                Progress {
                    state: "pulling",
                    current: 3,
                    total: 5
                }
            );
            assert_eq!(progress.last().unwrap().state, "ready");
        }
        server.await.unwrap();
    }
}
