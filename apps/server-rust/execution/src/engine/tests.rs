use super::*;
use http_body_util::{BodyExt, Full};
use hyper::{
    Request as HttpRequest, Response, StatusCode,
    body::{Bytes, Incoming},
    service::service_fn,
};
use hyper_util::rt::TokioIo;
use serde_json::{Value, json};
use std::{
    convert::Infallible,
    fs,
    io::{Cursor, Read},
    sync::{Arc, Mutex},
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt, BufReader},
    net::UnixListener,
};
use tokio_util::task::AbortOnDropHandle;

const HELPER: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const WORK: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
const IMAGE: &str =
    "runtime@sha256:cccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc";

#[derive(Clone, Copy, PartialEq, Eq)]
enum Scenario {
    Stdio,
    Script,
    Disconnect,
    Cancel,
    Unconfirmed,
    ArchiveRejected,
    ImageRejected,
    CreateUnknown,
}

pub(super) struct Fixture(pub(super) PathBuf);
impl Fixture {
    pub(super) fn new() -> Self {
        let mut random = [0; 8];
        getrandom::fill(&mut random).unwrap();
        let path = std::env::temp_dir().join(format!("exec-{:016x}", u64::from_ne_bytes(random)));
        fs::create_dir(&path).unwrap();
        fs::write(path.join("supervisor"), b"\x7fELFfixture").unwrap();
        Self(path)
    }

    fn engine(&self, socket: PathBuf) -> Engine {
        Engine::new(socket, self.0.join("supervisor")).unwrap()
    }

    fn archive(&self, link: bool) -> File {
        let path = self.0.join("input.tar");
        let mut builder = tar::Builder::new(File::create(&path).unwrap());
        let mut header = tar::Header::new_gnu();
        header.set_mode(0o777);
        header.set_uid(0);
        header.set_gid(0);
        if link {
            header.set_entry_type(tar::EntryType::Symlink);
            header.set_size(0);
            builder
                .append_link(&mut header, "input.txt", "/etc/shadow")
                .unwrap();
        } else {
            header.set_size(4);
            builder
                .append_data(&mut header, "input.txt", b"data".as_slice())
                .unwrap();
        }
        builder.finish().unwrap();
        File::open(path).unwrap()
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[derive(Default)]
struct EngineState {
    step: usize,
    volume: String,
    labels: Value,
}

impl EngineState {
    fn expects(&mut self, request: &HttpRequest<()>, path: &str, method: &str) {
        assert_eq!(request.method().as_str(), method);
        assert_eq!(request.uri().path_and_query().unwrap().as_str(), path);
    }
}

fn engine(socket: PathBuf, scenario: Scenario) -> (Arc<Mutex<EngineState>>, AbortOnDropHandle<()>) {
    let listener = UnixListener::bind(socket).unwrap();
    let state = Arc::new(Mutex::new(EngineState::default()));
    let task = tokio::spawn({
        let state = state.clone();
        async move {
            let mut requests = tokio::task::JoinSet::new();
            loop {
                tokio::select! {
                    result = listener.accept() => {
                        let (socket, _) = result.unwrap();
                        let state = state.clone();
                        requests.spawn(async move {
                            let service = service_fn(move |request| handle(request, state.clone(), scenario));
                            let _ = hyper::server::conn::http1::Builder::new()
                                .serve_connection(TokioIo::new(socket), service)
                                .with_upgrades().await;
                        });
                    }
                    Some(result) = requests.join_next() => result.unwrap(),
                }
            }
        }
    });
    (state, AbortOnDropHandle::new(task))
}

async fn handle(
    mut request: HttpRequest<Incoming>,
    state: Arc<Mutex<EngineState>>,
    scenario: Scenario,
) -> std::result::Result<Response<Full<Bytes>>, Infallible> {
    let upgrade = request
        .headers()
        .contains_key(hyper::header::UPGRADE)
        .then(|| hyper::upgrade::on(&mut request));
    let (parts, body) = request.into_parts();
    let bytes = body.collect().await.unwrap().to_bytes();
    let body: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    let request = HttpRequest::from_parts(parts, ());
    let mut state = state.lock().unwrap();
    let step = state.step;
    state.step += 1;
    let ok = StatusCode::OK;
    let empty = StatusCode::NO_CONTENT;
    let missing = StatusCode::NOT_FOUND;
    let created = StatusCode::CREATED;
    let null = Value::Null;
    let volume = format!("/v1.41/volumes/{}", state.volume);
    let (status, result) = match step {
        0 => {
            state.expects(
                &request,
                &format!(
                    "/v1.41/images/{}/json",
                    IMAGE.replace('@', "%40").replace(':', "%3A")
                ),
                "GET",
            );
            let volumes = if scenario == Scenario::ImageRejected {
                json!({"/unapproved":{}})
            } else {
                null
            };
            (
                ok,
                json!({"Os":"linux","Architecture":"arm64","Config":{"Volumes":volumes}}),
            )
        }
        1 => {
            state.expects(&request, "/v1.41/volumes/create", "POST");
            state.volume = body["Name"].as_str().unwrap().into();
            assert_eq!(state.volume.len(), "elysian-agent-".len() + 32);
            state.labels = body["Labels"].clone();
            assert_eq!(state.labels[docker::MANAGED], "true");
            assert_eq!(state.labels[docker::IDENTITY], "run:fixture");
            assert_eq!(state.labels["elysian.agent.execution.server-revision"], "3");
            (created, json!({"Name":state.volume,"Labels":state.labels}))
        }
        2 | 7 if scenario != Scenario::ArchiveRejected || step == 2 => {
            state.expects(&request, "/v1.41/containers/create", "POST");
            let host = &body["HostConfig"];
            assert_eq!(body["User"], "65532:65532");
            assert_eq!(body["Healthcheck"]["Test"], json!(["NONE"]));
            assert_eq!(host["NetworkMode"], "none");
            assert_eq!(host["ReadonlyRootfs"], true);
            assert_eq!(host["Privileged"], false);
            assert_eq!(host["CapDrop"], json!(["ALL"]));
            assert_eq!(host["SecurityOpt"], json!(["no-new-privileges:true"]));
            assert_eq!(host["Mounts"][0]["Source"], state.volume);
            assert_eq!(host["Mounts"][0]["Target"], "/bundle");
            assert_eq!(host["Mounts"][0]["ReadOnly"], step == 7);
            assert_eq!(host["Mounts"][0]["VolumeOptions"]["NoCopy"], true);
            assert_eq!(host["Binds"], json!([]));
            assert_eq!(host["MemorySwap"], host["Memory"]);
            if step == 2 {
                assert_eq!(body["NetworkDisabled"], true);
                (created, json!({"Id":HELPER}))
            } else {
                assert_eq!(body["Entrypoint"], json!(["/bundle/elysian/supervisor"]));
                assert_eq!(body["Tty"], false);
                assert_eq!(body["OpenStdin"], true);
                assert_eq!(host["Memory"], 256 << 20);
                assert_eq!(host["NanoCpus"], 500_000_000);
                assert_eq!(host["PidsLimit"], 64);
                assert_eq!(
                    body["WorkingDir"],
                    if scenario == Scenario::Script {
                        "/workspace"
                    } else {
                        "/tmp"
                    }
                );
                assert_eq!(
                    host["Tmpfs"]["/workspace"].is_string(),
                    scenario == Scenario::Script
                );
                let id = if scenario == Scenario::CreateUnknown {
                    "partial"
                } else {
                    WORK
                };
                (created, json!({"Id":id}))
            }
        }
        3 => {
            state.expects(
                &request,
                &format!("/v1.41/containers/{HELPER}/archive?path=/bundle"),
                "PUT",
            );
            assert_eq!(
                request.headers().get(hyper::header::CONTENT_TYPE).unwrap(),
                "application/x-tar"
            );
            check_archive(&bytes, scenario);
            (ok, null)
        }
        4 | 6 | 10 | 12
            if step <= 6
                || !matches!(
                    scenario,
                    Scenario::ArchiveRejected | Scenario::CreateUnknown
                ) =>
        {
            let id = if step <= 6 { HELPER } else { WORK };
            state.expects(&request, &format!("/v1.41/containers/{id}/json"), "GET");
            if step == 6 || step == 12 && scenario != Scenario::Unconfirmed {
                (missing, null)
            } else {
                (ok, json!({"Id":id,"Config":{"Labels":state.labels}}))
            }
        }
        5 | 11 if scenario != Scenario::CreateUnknown || step == 5 => {
            let id = if step == 5 { HELPER } else { WORK };
            state.expects(
                &request,
                &format!("/v1.41/containers/{id}?force=1&v=1"),
                "DELETE",
            );
            (empty, null)
        }
        8 if scenario != Scenario::ArchiveRejected && scenario != Scenario::CreateUnknown => {
            state.expects(
                &request,
                &format!("/v1.41/containers/{WORK}/attach?stream=1&stdin=1&stdout=1&stderr=1"),
                "POST",
            );
            let socket = upgrade.unwrap();
            tokio::spawn(async move {
                let socket = TokioIo::new(socket.await.unwrap());
                supervise(BufReader::new(socket), scenario).await;
            });
            return Ok(Response::builder()
                .status(StatusCode::SWITCHING_PROTOCOLS)
                .header("connection", "upgrade")
                .header("upgrade", "tcp")
                .body(Full::default())
                .unwrap());
        }
        9 if scenario != Scenario::ArchiveRejected && scenario != Scenario::CreateUnknown => {
            state.expects(&request, &format!("/v1.41/containers/{WORK}/start"), "POST");
            (empty, null)
        }
        _ => {
            let first = match scenario {
                Scenario::ArchiveRejected => 7,
                Scenario::CreateUnknown => 8,
                _ => 13,
            };
            match step - first {
                0 => {
                    state.expects(&request, &volume, "GET");
                    (ok, json!({"Name":state.volume,"Labels":state.labels}))
                }
                1 => {
                    state.expects(&request, &volume, "DELETE");
                    (empty, null)
                }
                2 => {
                    state.expects(&request, &volume, "GET");
                    (missing, null)
                }
                _ => panic!("unexpected Engine request: {}", request.uri()),
            }
        }
    };
    let data = if status == empty {
        Bytes::new()
    } else {
        Bytes::from(result.to_string())
    };
    Ok(Response::builder()
        .status(status)
        .body(Full::new(data))
        .unwrap())
}

fn check_archive(bytes: &[u8], scenario: Scenario) {
    let mut archive = tar::Archive::new(Cursor::new(bytes));
    let mut entries = archive.entries().unwrap();
    for path in [
        "elysian",
        "skill",
        "initial-workspace",
        "elysian/supervisor",
    ] {
        let mut entry = entries.next().unwrap().unwrap();
        assert_eq!(entry.path().unwrap().to_str().unwrap(), path);
        assert_eq!(entry.header().uid().unwrap(), 65532);
        assert_eq!(entry.header().gid().unwrap(), 65532);
        if path.ends_with("supervisor") {
            assert_eq!(entry.header().mode().unwrap(), 0o555);
            let mut content = Vec::new();
            entry.read_to_end(&mut content).unwrap();
            assert_eq!(content, b"\x7fELFfixture");
        }
    }
    if scenario == Scenario::Script {
        let mut entry = entries.next().unwrap().unwrap();
        assert_eq!(
            entry.path().unwrap().to_str().unwrap(),
            "initial-workspace/input.txt"
        );
        assert_eq!(entry.header().mode().unwrap(), 0o644);
        assert_eq!(entry.header().uid().unwrap(), 65532);
        let mut content = Vec::new();
        entry.read_to_end(&mut content).unwrap();
        assert_eq!(content, b"data");
    }
    assert!(entries.next().is_none());
}

fn packet(kind: u8, bytes: &[u8]) -> Vec<u8> {
    let mut packet = vec![kind, 0, 0, 0];
    packet.extend_from_slice(&(bytes.len() as u32).to_be_bytes());
    packet.extend_from_slice(bytes);
    packet
}

async fn supervise<S>(mut socket: BufReader<S>, scenario: Scenario)
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    let frame = crate::protocol::read_frame(&mut socket).await.unwrap();
    assert_eq!(frame.kind, "start");
    assert_eq!(frame.command, ["service", "argument"]);
    assert_eq!(frame.environment["KEY"], "value");
    let script = scenario == Scenario::Script;
    assert_eq!(frame.mode, if script { "script" } else { "stdio" });
    if scenario == Scenario::Cancel {
        assert_eq!(socket.read(&mut [0; 64]).await.unwrap(), 0);
        return;
    }
    if scenario == Scenario::Disconnect {
        return;
    }
    if scenario == Scenario::Stdio {
        let frame = crate::protocol::read_frame(&mut socket).await.unwrap();
        assert_eq!(frame.kind, "stdin");
        assert_eq!(frame.bytes(), [0, 255, 3]);
        assert_eq!(
            crate::protocol::read_frame(&mut socket).await.unwrap().kind,
            "stdin-close"
        );
        socket.write_all(&packet(1, b"{\"kind\":\"proxy-open\",\"id\":\"custom\",\"host\":\"example.test\",\"port\":443,\"scheme\":\"https\"}\n")).await.unwrap();
        let frame = crate::protocol::read_frame(&mut socket).await.unwrap();
        assert_eq!(frame.kind, "proxy-opened");
        assert_eq!(frame.id, "custom");
        assert!(!frame.error.is_empty());
    }
    let lines = [
        b"{\"kind\":\"stdout\",\"data\":\"AP8=\"}\n".as_slice(),
        b"{\"kind\":\"stderr\",\"data\":\"ZGlhZw==\"}\n".as_slice(),
    ]
    .concat();
    let mut data = packet(1, &lines[..8]);
    data.extend_from_slice(&packet(2, b"supervisor diagnostic"));
    data.extend_from_slice(&packet(1, &lines[8..]));
    if script {
        data.extend_from_slice(&packet(1, b"{\"kind\":\"workspace\",\"data\":\"dGFy\"}\n"));
    }
    data.extend_from_slice(&packet(1, b"{\"kind\":\"exit\",\"exitCode\":7}\n"));
    socket.write_all(&data).await.unwrap();
}

fn request(mode: Mode) -> Request {
    Request {
        identity: "run:fixture".into(),
        server_revision: Some(("server-1".into(), 3)),
        profile: Profile {
            image: IMAGE.into(),
            platform: Some("linux/arm64".into()),
            timeout: Duration::from_secs(15),
            cpu_millis: 500,
            memory_bytes: 256 << 20,
            pids: 64,
        },
        mode,
        command: vec!["service".into(), "argument".into()],
        environment: BTreeMap::from([("KEY".into(), "value".into())]),
        directories: vec![],
        network: Default::default(),
    }
}

#[tokio::test]
async fn round_trip_stdio_and_script_through_docker_attach() {
    for scenario in [Scenario::Stdio, Scenario::Script] {
        let fixture = Fixture::new();
        let socket = fixture.0.join("engine.sock");
        let (state, _task) = engine(socket.clone(), scenario);
        let script = scenario == Scenario::Script;
        let mode = if script {
            Mode::Script {
                skill: None,
                workspace: Some(fixture.archive(false)),
            }
        } else {
            Mode::Stdio
        };
        let backend = fixture.engine(socket);
        let mut process = backend
            .open(request(mode), &CancellationToken::new())
            .await
            .unwrap();
        if !script {
            assert_eq!(
                serde_json::to_value(backend.clone().runtimes()).unwrap(),
                json!([{"id":"run:fixture","containerId":WORK,
                    "serverId":"server-1","serverRevision":3,"state":"running"}])
            );
            let input = process.input();
            input.write(&[0, 255, 3]).await.unwrap();
            input.close_stdin().await.unwrap();
        }
        assert_eq!(process.next().await, Some(Output::Stdout(vec![0, 255])));
        assert_eq!(process.next().await, Some(Output::Stderr(b"diag".to_vec())));
        if script {
            assert_eq!(
                process.next().await,
                Some(Output::Workspace(b"tar".to_vec()))
            );
        }
        assert_eq!(
            process.wait().await.unwrap(),
            Exit {
                container_id: WORK.into(),
                code: 7,
                workspace_bytes: if script { 3 } else { 0 }
            }
        );
        assert!(backend.runtimes().is_empty());
        assert_eq!(state.lock().unwrap().step, 16);
    }
}

#[tokio::test]
async fn cancellation_disconnect_and_unconfirmed_cleanup_have_distinct_evidence() {
    for scenario in [
        Scenario::Cancel,
        Scenario::Disconnect,
        Scenario::Unconfirmed,
    ] {
        let fixture = Fixture::new();
        let socket = fixture.0.join("engine.sock");
        let (state, _task) = engine(socket.clone(), scenario);
        let backend = fixture.engine(socket);
        let cancel = CancellationToken::new();
        let process = backend.open(request(Mode::Stdio), &cancel).await.unwrap();
        if scenario == Scenario::Cancel {
            cancel.cancel();
        }
        let expected = match scenario {
            Scenario::Cancel => FailureKind::Cancelled,
            Scenario::Disconnect => FailureKind::Protocol,
            _ => FailureKind::StopUnconfirmed,
        };
        assert_eq!(
            process.wait().await.unwrap_err(),
            Failure {
                kind: expected,
                may_have_run: true
            }
        );
        assert_eq!(
            state.lock().unwrap().step,
            if scenario == Scenario::Unconfirmed {
                13
            } else {
                16
            }
        );
        if scenario == Scenario::Unconfirmed {
            let runtimes = backend.runtimes();
            assert_eq!(runtimes.len(), 1);
            assert_eq!(runtimes[0].state, "stopping");
            assert_eq!(runtimes[0].container_id, WORK);
        } else {
            assert!(backend.runtimes().is_empty());
        }
    }
}

#[tokio::test]
async fn rejects_unsafe_archive_and_image_and_protects_unknown_creation() {
    for (scenario, kind, requests) in [
        (Scenario::ArchiveRejected, FailureKind::Archive, 10),
        (Scenario::ImageRejected, FailureKind::Image, 1),
        (Scenario::CreateUnknown, FailureKind::StopUnconfirmed, 11),
    ] {
        let fixture = Fixture::new();
        let socket = fixture.0.join("engine.sock");
        let (state, _task) = engine(socket.clone(), scenario);
        let mode = if scenario == Scenario::ArchiveRejected {
            Mode::Script {
                skill: Some(fixture.archive(true)),
                workspace: None,
            }
        } else {
            Mode::Stdio
        };
        let backend = fixture.engine(socket);
        let result = backend.open(request(mode), &CancellationToken::new()).await;
        assert_eq!(
            result.err(),
            Some(Failure {
                kind,
                may_have_run: false
            })
        );
        assert_eq!(state.lock().unwrap().step, requests);
    }
}

#[tokio::test]
#[ignore = "requires a local Linux Docker engine, pinned image and Linux supervisor"]
async fn live_docker_stdio_and_script_reap_their_resources() {
    let socket = std::env::var_os("ELYSIAN_TEST_EXECUTION_SOCKET")
        .map_or_else(|| PathBuf::from("/var/run/docker.sock"), PathBuf::from);
    let executable = PathBuf::from(std::env::var_os("ELYSIAN_TEST_EXECUTION_SUPERVISOR").unwrap());
    let image = std::env::var("ELYSIAN_TEST_EXECUTION_IMAGE").unwrap();
    let backend = Engine::new(socket.clone(), executable).unwrap();
    let approved = backend.resolve_mcp_runtime(&image).await.unwrap();
    assert_eq!(approved.profile.image, image);
    assert!(!approved.requires_download);
    backend
        .ensure_runtime(&approved, &CancellationToken::new(), |progress| {
            assert_eq!(progress.state, "ready");
            std::future::ready(Ok(()))
        })
        .await
        .unwrap();
    let docker = docker::Docker::new(socket);
    let fixture = Fixture::new();
    let identity = fixture.0.file_name().unwrap().to_str().unwrap();
    let selector = format!(r#"{{"label":["{}={}"]}}"#, docker::IDENTITY, identity);
    let selector =
        percent_encoding::utf8_percent_encode(&selector, percent_encoding::NON_ALPHANUMERIC);

    for script in [false, true] {
        let mode = if script {
            Mode::Script {
                skill: None,
                workspace: Some(fixture.archive(false)),
            }
        } else {
            Mode::Stdio
        };
        let mut request = request(mode);
        request.identity = identity.into();
        request.profile = approved.limits();
        request.profile.timeout = Duration::from_secs(45);
        request.command = if script {
            [
                "/bin/sh",
                "-c",
                "cat input.txt && printf 'result' > output.txt",
            ]
        } else {
            ["/bin/sh", "-c", "cat; printf diagnostic >&2; exit 7"]
        }
        .into_iter()
        .map(String::from)
        .collect();
        let cancel = CancellationToken::new();
        let mut process = backend.open(request, &cancel).await.unwrap();
        if !script {
            let input = process.input();
            input.write(b"bytes\0\xff").await.unwrap();
            input.close_stdin().await.unwrap();
        }
        let (mut stdout, mut stderr, mut workspace) = (Vec::new(), Vec::new(), Vec::new());
        while let Some(output) = process.next().await {
            match output {
                Output::Stdout(bytes) => stdout.extend(bytes),
                Output::Stderr(bytes) => stderr.extend(bytes),
                Output::Workspace(bytes) => workspace.extend(bytes),
            }
        }
        let exit = process.wait().await.unwrap();
        assert_eq!(exit.workspace_bytes, workspace.len());
        if script {
            assert_eq!(exit.code, 0);
            assert_eq!(stdout, b"data");
            assert!(stderr.is_empty());
            let mut archive = tar::Archive::new(Cursor::new(workspace));
            let files: BTreeMap<_, _> = archive
                .entries()
                .unwrap()
                .map(|entry| {
                    let mut entry = entry.unwrap();
                    let name = entry.path().unwrap().into_owned();
                    let mut bytes = Vec::new();
                    entry.read_to_end(&mut bytes).unwrap();
                    (name, bytes)
                })
                .collect();
            assert_eq!(files[std::path::Path::new("output.txt")], b"result");
        } else {
            assert_eq!(exit.code, 7);
            assert_eq!(stdout, b"bytes\0\xff");
            assert_eq!(stderr, b"diagnostic");
        }
        let containers = docker
            .json(
                hyper::Method::GET,
                &format!("/containers/json?all=1&filters={selector}"),
                None,
            )
            .await
            .unwrap();
        let volumes = docker
            .json(
                hyper::Method::GET,
                &format!("/volumes?filters={selector}"),
                None,
            )
            .await
            .unwrap();
        assert_eq!(containers.0, StatusCode::OK);
        assert_eq!(
            serde_json::from_slice::<Value>(&containers.1).unwrap(),
            json!([])
        );
        assert_eq!(volumes.0, StatusCode::OK);
        let volumes = serde_json::from_slice::<Value>(&volumes.1).unwrap();
        assert!(volumes["Volumes"].is_null() || volumes["Volumes"] == json!([]));
    }
}
