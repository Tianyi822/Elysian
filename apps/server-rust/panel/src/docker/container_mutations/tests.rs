use super::*;
use crate::{
    docker::{Mode, Policy},
    maintenance::Maintenance,
    startup::discover_docker,
};
use futures_util::{StreamExt, pin_mut};
use nix::fcntl::{Flock, FlockArg};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{fs, os::unix::fs::DirBuilderExt};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    net::{UnixListener, UnixStream},
    sync::{mpsc, oneshot},
    task::JoinSet,
};

const ID: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const OTHER: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
const OPERATION: &str = "docker-container-operation";
const DEPLOYMENT: &str = "database-provision";
const WAIT: Duration = Duration::from_secs(4);

struct Fixture(PathBuf);

impl Fixture {
    fn new() -> Self {
        let path = Path::new("/tmp").join(format!(
            "ely-power-{}",
            crate::random_id::uuid_v4().unwrap()
        ));
        fs::DirBuilder::new().mode(0o700).create(&path).unwrap();
        Self(path)
    }

    fn ledger(&self, domain: &str) -> PathBuf {
        self.0.join(match domain {
            OPERATION => "state/agent-container-operations",
            DEPLOYMENT => "state/agent-database-provisions",
            _ => unreachable!(),
        })
    }

    fn record(&self, domain: &str, request_id: &str, fields: Value) -> (PathBuf, Value) {
        let id = format!("{:x}", Sha256::digest(format!("{domain}:{request_id}")));
        let mut record = json!({
            "id":id, "requestId":request_id, "target":ID, "digest":OTHER,
            "state":"unknown", "stage":"dispatched", "updatedAt":"2026-10-04T03:02:01Z"
        });
        record
            .as_object_mut()
            .unwrap()
            .extend(fields.as_object().unwrap().clone());
        let path = self.ledger(domain).join(format!("{id}.json"));
        crate::atomic_file::atomic_write(&path, record.to_string().as_bytes()).unwrap();
        (path, record)
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn unfinished_records_keep_new_and_old_container_names_protected_after_restart() {
    let fixture = Fixture::new();
    let (path, record) = fixture.record(OPERATION, ID, json!({
        "state":"running",
        "recreate":{"name":"primary","candidateId":OTHER,"candidateName":"candidate","backupName":"backup"},
        "result":{"raw":42,"message":"原回执"}
    }));
    let ledger = fixture.ledger(OPERATION);
    assert!(history::blocks(&ledger, &HashSet::new(), OTHER, "outside").unwrap());
    assert!(history::blocks(&ledger, &HashSet::new(), "outside", "backup").unwrap());
    assert!(history::blocks(&ledger, &HashSet::new(), "outside", "candidate").unwrap());
    assert!(history::blocks(&ledger, &HashSet::new(), "outside", "primary").unwrap());
    assert!(history::blocks(&ledger, &HashSet::new(), "outside", "").is_err());
    assert!(!history::blocks(&ledger, &HashSet::new(), "outside", "another").unwrap());
    let recovered: Value = serde_json::from_slice(&fs::read(path).unwrap()).unwrap();
    assert_eq!(recovered["state"], "unknown");
    assert_eq!(
        recovered["errorCode"],
        "docker-container-operation-interrupted"
    );
    for field in ["id", "requestId", "digest", "stage", "recreate", "result"] {
        assert_eq!(record[field], recovered[field]);
    }
}

#[test]
fn terminal_evidence_releases_a_barrier_only_with_matching_identity_and_status() {
    let fixture = Fixture::new();
    let ledger = fixture.ledger(OPERATION);
    let (path, mut record) = fixture.record(
        OPERATION,
        ID,
        json!({
            "execId": OTHER, "execObservedRunning":true,
        }),
    );
    let proof = json!({
        "taskId":record["id"], "requestId":ID, "target":ID, "digest":OTHER, "execId":OTHER,
        "exitCode": 126, "observedAt":"2026-10-04T03:02:01Z", "outputRecovered":false
    });
    record["observation"] = proof;
    save(&path, &record);
    assert!(history::blocks(&ledger, &HashSet::new(), ID, "app").unwrap());
    record["observation"]["exitCode"] = json!(0);
    save(&path, &record);
    assert!(!history::blocks(&ledger, &HashSet::new(), ID, "app").unwrap());
    record["observation"]["execId"] = json!(ID);
    save(&path, &record);
    assert!(history::blocks(&ledger, &HashSet::new(), ID, "app").is_err());
    record.as_object_mut().unwrap().remove("observation");
    record["resolution"] = json!({
        "id":"proof", "taskId":record["id"], "requestId":ID,"target":ID,
        "digest":OTHER, "decision":"confirmed-completed","evidence":"已核实"
    });
    save(&path, &record);
    assert!(!history::blocks(&ledger, &HashSet::new(), ID, "app").unwrap());

    record.as_object_mut().unwrap().remove("resolution");
    record["recreate"] = json!({
        "name":"app","candidateId":OTHER,"candidateName":"candidate","backupName":"backup",
        "observation":{"state":"succeeded","observedAt":"2026-10-04T03:02:01Z"}
    });
    save(&path, &record);
    assert!(history::blocks(&ledger, &HashSet::new(), OTHER, "candidate").unwrap());
    record["stage"] = json!("recreate-committing");
    save(&path, &record);
    assert!(!history::blocks(&ledger, &HashSet::new(), OTHER, "candidate").unwrap());
}

fn save(path: &Path, record: &Value) {
    crate::atomic_file::atomic_write(path, record.to_string().as_bytes()).unwrap();
}

#[tokio::test]
async fn restart_event_precedes_engine_write_and_disconnected_client_keeps_both_leases() {
    let fixture = Fixture::new();
    let socket = fixture.0.join("engine.sock");
    let listener = UnixListener::bind(&socket).unwrap();
    let (notify, mut received) = mpsc::channel(1);
    let engine = tokio::spawn(async move {
        let mut tasks = JoinSet::new();
        loop {
            tokio::select! {
                result = tasks.join_next(), if !tasks.is_empty() => result.unwrap().unwrap(),
                result = listener.accept() => { tasks.spawn(handle(result.unwrap().0, notify.clone())); }
            }
        }
    });
    let docker = discover_docker(
        Mode::Host,
        socket,
        Policy {
            mount_root: "/srv".into(),
            reserved_ports: [22, 48100, 48101],
        },
        &fixture.0,
    )
    .await;
    let maintenance = Maintenance::new(&fixture.0);
    let permit = maintenance.try_admit().await.ok().unwrap();
    let service = docker.service().unwrap();
    let stream = service.event_stream("").unwrap();
    pin_mut!(stream);
    let request = tokio::spawn({
        let docker = docker.clone();
        async move {
            docker
                .mutate_container("primary".into(), ContainerMutation::Restart, Some(permit))
                .await
        }
    });
    let finish = timeout(WAIT, received.recv()).await.unwrap().unwrap();
    timeout(WAIT, async {
        while let Some(Ok(frame)) = stream.next().await {
            if frame.starts_with(b"event: container/updated") {
                let raw = std::str::from_utf8(&frame).unwrap();
                assert!(
                    raw.contains(r#""status":"restarting","startedAt":"2026-10-04T03:02:01Z""#)
                );
                return;
            }
        }
        panic!("missing restarting event");
    })
    .await
    .unwrap();
    request.abort();
    assert!(request.await.err().unwrap().is_cancelled());
    let failure = docker
        .mutate_container("other-alias".into(), ContainerMutation::Stop, None)
        .await
        .err()
        .unwrap();
    assert_eq!(failure.status(), StatusCode::CONFLICT);
    let provision = &service.mutations.as_ref().unwrap().provision;
    assert!(provision.try_reserve(ID, "different-name").is_none());
    let lock = fixture.0.join("state/panel-maintenance/operations.lock");
    let lock_result = Flock::lock(
        fs::File::open(&lock).unwrap(),
        FlockArg::LockExclusiveNonblock,
    );
    assert!(matches!(lock_result, Err((_, nix::errno::Errno::EAGAIN))));

    finish.send(()).unwrap();
    timeout(WAIT, docker.close()).await.unwrap();
    assert!(provision.try_reserve(ID, "app").is_some());
    assert!(
        Flock::lock(
            fs::File::open(lock).unwrap(),
            FlockArg::LockExclusiveNonblock
        )
        .is_ok()
    );
    engine.abort();
}

async fn handle(socket: UnixStream, notify: mpsc::Sender<oneshot::Sender<()>>) {
    let mut socket = BufReader::new(socket);
    let mut line = String::new();
    if socket.read_line(&mut line).await.unwrap() == 0 {
        return;
    }
    let request = line.trim_end().to_owned();
    loop {
        line.clear();
        if socket.read_line(&mut line).await.unwrap() == 0 || line == "\r\n" {
            break;
        }
    }
    let (status, body) = match request.as_str() {
        "GET /v1.41/version HTTP/1.1" => (200, json!({"ApiVersion":"1.52"})),
        "GET /v1.41/containers/json?all=1 HTTP/1.1" => (200, json!([])),
        "GET /v1.41/containers/primary/json HTTP/1.1"
        | "GET /v1.41/containers/other-alias/json HTTP/1.1" => (200, inspect()),
        request if request == format!("GET /v1.41/containers/{ID}/json HTTP/1.1") => {
            (200, inspect())
        }
        request if request == format!("POST /v1.41/containers/{ID}/restart HTTP/1.1") => {
            let (finish, wait) = oneshot::channel();
            notify.send(finish).await.unwrap();
            wait.await.unwrap();
            (200, Value::Null)
        }
        request if request.starts_with("GET /v1.41/events?") => {
            std::future::pending::<()>().await;
            unreachable!()
        }
        _ => panic!("unexpected Engine request: {request}"),
    };
    let body = body.to_string();
    let _ = socket.write_all(format!("HTTP/1.1 {status} Fixture\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).as_bytes()).await;
}

fn inspect() -> Value {
    json!({
        "Id":ID,"Name":"/app","Created":"2026-10-04T03:02:01Z",
        "State":{"Status":"running","StartedAt":"2026-10-04T03:02:01Z"}, "Config":{},"HostConfig":{},
        "Mounts":[], "Image":format!("sha256:{OTHER}")
    })
}
