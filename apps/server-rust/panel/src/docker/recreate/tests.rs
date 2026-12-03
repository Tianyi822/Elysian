use super::{Submission, *};
use crate::{
    database,
    docker::{
        ContainerMutation, Engine, Mode, Policy, State as DockerState,
        container_mutations::Mutations, events,
    },
    task_records::State,
};
use http_body_util::{BodyExt, Full};
use hyper::{
    Request,
    body::{Bytes, Incoming},
    service::service_fn,
};
use hyper_util::rt::TokioIo;
use std::{fs, io, path::PathBuf};
use tokio::{
    net::UnixListener,
    sync::{Notify, Semaphore},
    task::JoinSet,
    time::sleep,
};

const OLD: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const NEW: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
const REQUEST: &str = "cccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc";
const IMAGE: &str = "sha256:dddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddd";
const WAIT: Duration = Duration::from_secs(4);

#[derive(Clone, Copy)]
enum Fault {
    None,
    CandidateStart,
    CommitResponse,
}

struct Fixture {
    docker: Docker,
    root: PathBuf,
    engine: tokio::task::JoinHandle<()>,
    state: Arc<Mutex<EngineState>>,
    creating: Arc<Notify>,
    create: Arc<Semaphore>,
}

impl Fixture {
    fn new(fault: Fault, delay: bool) -> Self {
        let root = std::env::temp_dir().join(format!(
            "ely-recreate-{}",
            crate::random_id::uuid_v4().unwrap()
        ));
        fs::create_dir(&root).unwrap();
        let engine = Engine(root.join("engine.sock"));
        let socket = UnixListener::bind(&engine.0).unwrap_or_else(|error| {
            let _ = fs::remove_dir(&root);
            panic!("bind Docker test socket: {error}");
        });
        let state = Arc::new(Mutex::new(EngineState {
            old: inspect(OLD, "sample", "running"),
            next: Value::Null,
            writes: Vec::new(),
            fault,
        }));
        let creating = Arc::new(Notify::new());
        let create = Arc::new(Semaphore::new(usize::from(!delay)));
        let engine_task = tokio::spawn({
            let (state, creating, create) = (state.clone(), creating.clone(), create.clone());
            async move {
                let mut requests = JoinSet::new();
                loop {
                    tokio::select! {
                        _ = requests.join_next(), if !requests.is_empty() => {},
                        accepted = socket.accept() => {
                            let (socket, _) = accepted.unwrap();
                            let (state, creating, create) = (state.clone(), creating.clone(), create.clone());
                            requests.spawn(async move {
                                let handler = service_fn(move |request| {
                                    handle(request, state.clone(), creating.clone(), create.clone())
                                });
                                let _ = hyper::server::conn::http1::Builder::new()
                                    .serve_connection(TokioIo::new(socket), handler).await;
                            });
                        }
                    }
                }
            }
        });
        let service = Service {
            events: events::Events::new(engine.clone(), String::new()).unwrap(),
            engine,
            image_pull: tokio::sync::Mutex::default(),
            pull_tasks: None,
            mutations: Some(Arc::new(Mutations::new(
                &root,
                Arc::new(database::ProvisionBarrier::new(
                    root.join("state/agent-database-provisions"),
                )),
            ))),
            recreate_plans: Plans::default(),
            firewall: None,
            stop: tokio_util::sync::CancellationToken::new(),
            policy: Policy {
                mount_root: "/srv".into(),
                reserved_ports: [80, 22, 10101],
            },
            self_id: String::new(),
            runtime: "host",
        };
        Self {
            docker: Docker(Arc::new(DockerState::Ready(Box::new(service))), Mode::Host),
            root,
            engine: engine_task,
            state,
            creating,
            create,
        }
    }

    fn service(&self) -> &Service {
        self.docker.service().unwrap()
    }

    async fn preview(&self) -> Preview {
        self.service().preview_recreate(OLD, serde_json::from_value(json!({
            "env": [{"key":"API_TOKEN","value":"fresh-private-value"}, {"key":"MODE","remove":true}],
        })).unwrap(), "session-a").await.unwrap()
    }

    async fn settled(&self) -> Task {
        timeout(WAIT, async {
            loop {
                let task = self.service().observe_recreate(REQUEST).await.unwrap();
                if task.state != State::Running {
                    return task;
                }
                sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap()
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        self.engine.abort();
        let _ = fs::remove_dir_all(&self.root);
    }
}

fn submission(preview: &Preview) -> Submission {
    Submission {
        id: OLD.into(),
        plan_id: preview.plan_id.clone(),
        revision: preview.revision.clone(),
        request_id: REQUEST.into(),
    }
}

#[tokio::test]
#[ignore = "requires the frozen Go rebuild ledger fixture"]
async fn frozen_go_agent_rebuild_records() {
    let root = PathBuf::from(std::env::var_os("ELYSIAN_GO_RECREATE_RECORDS").unwrap());
    let fixture = Fixture::new(Fault::None, false);
    let input =
        Submission::parse(&fs::read_to_string(root.join("go-input.json")).unwrap()).unwrap();
    let reference = input.reference();
    let records = fixture.root.join("state/agent-container-operations");
    fs::create_dir_all(&records).unwrap();
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(&records, fs::Permissions::from_mode(0o700)).unwrap();
    fs::copy(
        root.join("go-task.json"),
        records.join(format!("{}.json", reference.id)),
    )
    .unwrap();

    let task = fixture
        .docker
        .submit_agent_recreate(input, "rust", None, async { Ok(()) })
        .await
        .unwrap();
    assert!(task.reference() == reference);
    assert_eq!(task.state, State::Unknown);
    assert_eq!(task.stage, "recreate-switching");
    assert_eq!(task.recreate.changes[0].field, "环境变量 MODE");
    assert!(fixture.state.lock().unwrap().writes.is_empty());

    let patch = serde_json::from_value(json!({"env":[{"key":"MODE","value":"rust"}]})).unwrap();
    let preview = fixture
        .service()
        .preview_agent_recreate(OLD, patch, "rust")
        .await
        .unwrap();
    let input = submission(&preview);
    let reference = input.reference();
    fs::write(
        root.join("rust-input.json"),
        serde_json::to_vec(&input).unwrap(),
    )
    .unwrap();
    fixture
        .docker
        .submit_agent_recreate(input, "rust", None, async { Ok(()) })
        .await
        .unwrap();
    assert_eq!(fixture.settled().await.state, State::Succeeded);
    let task_file = format!("{}.json", reference.id);
    fs::copy(records.join(&task_file), root.join("rust").join(task_file)).unwrap();
}

#[tokio::test]
async fn agent_rebuild_checks_run_scope_sensitive_fields_and_durable_cancellation() {
    let fixture = Fixture::new(Fault::None, true);
    let service = fixture.service();
    let patch = |key| {
        serde_json::from_value(json!({
            "env": [{"key":key,"value":"new-value"}]
        }))
        .unwrap()
    };
    assert_eq!(
        service
            .preview_agent_recreate(OLD, patch("API_TOKEN"), "run-a")
            .await
            .err()
            .unwrap()
            .to_string(),
        "敏感环境变量请在 Web 修改"
    );
    let preview = service
        .preview_agent_recreate(OLD, patch("MODE"), "run-a")
        .await
        .unwrap();
    assert!(
        service
            .recreate_approval_notes(&submission(&preview), "run-a")
            .contains(&"环境变量 MODE · 目标 修改".into())
    );
    assert_eq!(
        service.recreate_approval_notes(&submission(&preview), "run-b"),
        ["重建预览已失效，请重新预览"]
    );
    let rejected = fixture
        .docker
        .submit_agent_recreate(submission(&preview), "run-b", None, async { Ok(()) })
        .await
        .err()
        .unwrap();
    assert_eq!(rejected.status(), StatusCode::CONFLICT);
    assert!(
        fixture
            .docker
            .submit_recreate(submission(&preview), "run-a", None)
            .await
            .is_err()
    );
    assert!(
        fixture
            .docker
            .submit_agent_recreate(submission(&preview), "run-a", None, async {
                Err(Error::rejected("授权已撤销"))
            },)
            .await
            .is_err()
    );
    assert!(fixture.state.lock().unwrap().writes.is_empty());

    let expected = submission(&preview).reference();
    let task = fixture
        .docker
        .submit_agent_recreate(submission(&preview), "run-a", None, async { Ok(()) })
        .await
        .unwrap();
    assert!(task.reference() == expected);
    timeout(WAIT, fixture.creating.notified()).await.unwrap();
    fixture
        .docker
        .cancel_container_operation(&expected)
        .unwrap();
    fixture.create.add_permits(1);
    let result = fixture.settled().await;
    assert_eq!(result.state, State::Failed);
    assert_eq!(result.error_code, "docker-recreate-rolled-back");
    assert_eq!(result.extra["cancelRequested"], true);
    let state = fixture.state.lock().unwrap();
    assert_eq!(state.old["State"]["Running"], true);
    assert!(state.next.is_null());
}

#[tokio::test]
async fn preview_and_switch_keep_the_old_container_and_reuse_the_task() {
    let fixture = Fixture::new(Fault::None, true);
    let config =
        serde_json::to_value(fixture.service().recreate_configuration(OLD).await.unwrap()).unwrap();
    assert_eq!(config["argv"], json!(["/app", "", "multiple words"]));
    assert!(!config.to_string().contains("old-private-value"));
    let preview = fixture.preview().await;
    let public = serde_json::to_value(&preview).unwrap();
    assert_eq!(public["writableChanges"], 1);
    assert_eq!(public["retainedMountTargets"], json!(["/data"]));
    assert_eq!(
        public["changes"],
        json!([
            {"field":"环境变量 API_TOKEN","after":"修改"},
            {"field":"环境变量 MODE","after":"删除"}
        ])
    );
    assert!(!public.to_string().contains("fresh-private-value"));
    assert!(
        matches!(fixture.docker.submit_recreate(submission(&preview), "session-b", None).await,
        Err(error) if error.status() == StatusCode::CONFLICT)
    );
    let accepted = fixture
        .docker
        .submit_recreate(submission(&preview), "session-a", None)
        .await
        .unwrap();
    assert_eq!(accepted.state, State::Running);
    timeout(WAIT, fixture.creating.notified()).await.unwrap();
    assert_eq!(
        fixture
            .service()
            .observe_recreate(REQUEST)
            .await
            .unwrap()
            .state,
        State::Running
    );
    fixture
        .service()
        .recreate_history()
        .unwrap()
        .verify(NEW, "unrelated")
        .await
        .unwrap();
    assert_eq!(
        fixture
            .service()
            .observe_recreate(REQUEST)
            .await
            .unwrap()
            .stage,
        "recreate-creating"
    );
    let replay = fixture
        .docker
        .submit_recreate(submission(&preview), "session-a", None)
        .await
        .unwrap();
    assert_eq!(replay.id, accepted.id);
    let mut different = submission(&preview);
    different.revision = "other".into();
    assert!(
        matches!(fixture.docker.submit_recreate(different, "session-a", None).await,
        Err(error) if error.status() == StatusCode::BAD_REQUEST)
    );
    assert!(
        matches!(fixture.docker.mutate_container(OLD.into(), ContainerMutation::Stop, None).await,
        Err(error) if error.status() == StatusCode::CONFLICT)
    );
    fixture.create.add_permits(1);
    assert_eq!(fixture.settled().await.state, State::Succeeded);
    let backup =
        serde_json::to_value(fixture.service().recreate_configuration(OLD).await.unwrap()).unwrap();
    assert_eq!(backup["blockedReason"], "该容器是停用的恢复副本");
    assert_eq!(backup["latest"]["recreate"]["candidateId"], NEW);
    let state = fixture.state.lock().unwrap();
    assert_eq!(state.old["HostConfig"]["RestartPolicy"]["Name"], "no");
    assert_eq!(state.old["State"]["Running"], false);
    assert_eq!(state.next["Name"], "/sample");
    assert_eq!(
        state.next["HostConfig"]["RestartPolicy"]["Name"],
        "unless-stopped"
    );
    assert_eq!(
        state.next["Config"]["Env"],
        json!(["API_TOKEN=fresh-private-value"])
    );
    assert_eq!(
        state.next["HostConfig"]["Binds"],
        json!(["anonymous:/data:rw"])
    );
    assert_eq!(state.next["Mounts"], state.old["Mounts"]);
    assert_eq!(
        state
            .writes
            .iter()
            .filter(|write| write.starts_with("/containers/create?"))
            .count(),
        1
    );
}

#[tokio::test]
async fn drift_and_expired_previews_do_not_write_to_docker() {
    let fixture = Fixture::new(Fault::None, false);
    let preview = fixture.preview().await;
    fixture.state.lock().unwrap().old["Config"]["Env"] = json!(["VAR=changed"]);
    assert!(
        matches!(fixture.docker.submit_recreate(submission(&preview), "session-a", None).await,
        Err(error) if error.to_string() == "容器配置已经变更，请重新预览")
    );
    let preview = fixture.preview().await;
    fixture
        .service()
        .recreate_plans
        .0
        .lock()
        .unwrap()
        .get_mut(&preview.plan_id)
        .unwrap()
        .expires = Instant::now();
    assert!(
        matches!(fixture.docker.submit_recreate(submission(&preview), "session-a", None).await,
        Err(error) if error.to_string() == "预览无效或已过期，请重新预览")
    );
    assert!(fixture.state.lock().unwrap().writes.is_empty());
}

#[tokio::test]
async fn candidate_start_rejection_restores_name_restart_policy_and_running_state() {
    let fixture = Fixture::new(Fault::CandidateStart, false);
    let preview = fixture.preview().await;
    fixture
        .docker
        .submit_recreate(submission(&preview), "session-a", None)
        .await
        .unwrap();
    let result = fixture.settled().await;
    assert_eq!(result.state, State::Failed);
    assert_eq!(result.error_code, "docker-recreate-rolled-back");
    let state = fixture.state.lock().unwrap();
    assert_eq!(state.old, inspect(OLD, "sample", "running"));
    assert!(state.next.is_null());
}

#[tokio::test]
async fn interrupted_commit_appends_engine_observation_to_the_original_receipt() {
    let fixture = Fixture::new(Fault::CommitResponse, false);
    let preview = fixture.preview().await;
    let accepted = fixture
        .docker
        .submit_recreate(submission(&preview), "session-a", None)
        .await
        .unwrap();
    let store = fixture.service().recreate_history().unwrap();
    let raw = timeout(WAIT, async {
        loop {
            let task = store
                .recreate_task(accepted.id.clone())
                .await
                .unwrap()
                .unwrap();
            if task.state == State::Unknown {
                break task;
            }
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(raw.stage, "recreate-committing");
    // An interrupted result is still protected before a status read gathers evidence.
    assert!(store.verify(OLD, "sample").await.is_err());
    let observed = fixture.settled().await;
    assert_eq!(observed.state, State::Succeeded);
    assert_eq!(observed.stage, "recreate-observed");
    let persisted = store.recreate_task(accepted.id).await.unwrap().unwrap();
    assert_eq!(persisted.state, State::Unknown);
    assert_eq!(persisted.stage, raw.stage);
    assert_eq!(persisted.message, raw.message);
    assert_eq!(persisted.updated_at, raw.updated_at);
    assert_eq!(
        persisted.recreate.observation.unwrap().state,
        State::Succeeded
    );
    store.verify(OLD, "sample").await.unwrap();
}

struct EngineState {
    old: Value,
    next: Value,
    writes: Vec<String>,
    fault: Fault,
}

async fn handle(
    request: Request<Incoming>,
    state: Arc<Mutex<EngineState>>,
    creating: Arc<Notify>,
    gate: Arc<Semaphore>,
) -> io::Result<hyper::Response<Full<Bytes>>> {
    let (parts, body) = request.into_parts();
    let path = parts.uri.path().strip_prefix("/v1.41").unwrap();
    let body = body.collect().await.map_err(io::Error::other)?.to_bytes();
    let params = parts.uri.query().unwrap_or_default();
    let (_, name) = params.split_once('=').unwrap_or_default();
    if path == "/containers/create" {
        creating.notify_one();
        let _ = gate.acquire().await.unwrap();
    }
    let mut state = state.lock().unwrap();
    let method = parts.method;
    if method != "GET" {
        state.writes.push(format!("{path}?{params}"));
    }
    let (code, result) = match path {
        "/containers/create" => {
            let mut config: Value = serde_json::from_slice(&body).unwrap();
            let host = config
                .as_object_mut()
                .unwrap()
                .remove("HostConfig")
                .unwrap();
            let mut next = inspect(NEW, name, "created");
            config["Env"] = Value::Array(
                config["Env"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .filter(|line| line.as_str().unwrap().contains('='))
                    .cloned()
                    .collect(),
            );
            next["Config"] = config;
            next["HostConfig"] = host;
            state.next = next;
            (201, json!({"Id":NEW}))
        }
        "/events" => (200, Value::Null),
        _ => {
            let mut pieces = path.trim_start_matches('/').split('/');
            let Some(("containers", id)) = pieces.next().zip(pieces.next()) else {
                panic!("unexpected Engine path: {path}");
            };
            let fault = state.fault;
            let target = if id == OLD {
                &mut state.old
            } else {
                assert_eq!(id, NEW);
                &mut state.next
            };
            if target.is_null() {
                (404, Value::Null)
            } else {
                match (method.as_str(), pieces.next()) {
                    ("GET", Some("json")) => (200, target.clone()),
                    ("GET", Some("changes")) => (200, json!([{"Path":"/new","Kind":1}])),
                    ("POST", Some("update")) => {
                        let update: Value = serde_json::from_slice(&body).unwrap();
                        target["HostConfig"]["RestartPolicy"] = update["RestartPolicy"].clone();
                        if matches!(fault, Fault::CommitResponse) && id == NEW {
                            return Err(io::Error::other(
                                "simulated lost Engine response after commit",
                            ));
                        }
                        (200, json!({"Warnings":null}))
                    }
                    ("POST", Some("rename")) => {
                        target["Name"] = json!(format!("/{name}"));
                        (204, Value::Null)
                    }
                    ("POST", Some("start"))
                        if id == NEW && matches!(fault, Fault::CandidateStart) =>
                    {
                        (500, Value::Null)
                    }
                    ("POST", Some("start")) => {
                        target["State"] = json!({"Running":true,"Status":"running"});
                        (204, Value::Null)
                    }
                    ("POST", Some("stop")) => {
                        target["State"] = json!({"Running":false,"Status":"exited"});
                        (204, Value::Null)
                    }
                    ("DELETE", None) => {
                        assert_eq!(id, NEW);
                        *target = Value::Null;
                        (204, Value::Null)
                    }
                    _ => panic!("unexpected Engine request: {method} {path}"),
                }
            }
        }
    };
    let data = if code == 204 || result.is_null() {
        Bytes::new()
    } else {
        result.to_string().into()
    };
    Ok(hyper::Response::builder()
        .status(code)
        .body(Full::new(data))
        .unwrap())
}

fn inspect(id: &str, name: &str, status: &str) -> Value {
    json!({
        "Id":id, "Name":format!("/{name}"), "Image":IMAGE, "Created":"2026-10-04T03:02:01Z",
        "State":{"Running":status == "running","Status":status},
        "Config":{"Image":IMAGE,"Env":["API_TOKEN=old-private-value","MODE=old"],"Labels":null},
        "HostConfig":{"PortBindings":null,"RestartPolicy":{"Name":"unless-stopped","MaximumRetryCount":0}},
        "Mounts":[{"Type":"volume","Name":"anonymous","Source":"/docker/anonymous","Destination":"/data","RW":true}],
        "Path":"/app","Args":["","multiple words"]
    })
}
