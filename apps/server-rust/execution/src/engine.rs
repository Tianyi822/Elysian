//! Host-side transport for a dispatch authorized by the panel.
mod archive;
mod directories;
mod docker;
mod proxy;
pub mod runtime;
mod stream;
#[cfg(test)]
mod tests;

use crate::protocol::{CHUNK_BYTES, Frame};
use std::{
    collections::BTreeMap,
    fs::File,
    path::PathBuf,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::{
    sync::{mpsc, oneshot},
    task::JoinHandle,
    time::{Instant, timeout, timeout_at},
};
use tokio_util::sync::{CancellationToken, DropGuard};

#[derive(Clone)]
pub struct Engine {
    docker: docker::Docker,
    supervisor: PathBuf,
    mount_root: Option<PathBuf>,
    active: Arc<Mutex<BTreeMap<String, RuntimeStatus>>>,
}

#[derive(Clone, Debug, Eq, PartialEq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RuntimeStatus {
    pub id: String,
    pub container_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub server_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub server_revision: Option<i32>,
    pub state: &'static str,
}

pub use directories::{Access as DirectoryAccess, DirectoryGrant};

pub struct Profile {
    pub image: String,
    pub platform: Option<String>,
    pub timeout: Duration,
    pub cpu_millis: u32,
    pub memory_bytes: u64,
    pub pids: u32,
}

pub enum Mode {
    Stdio,
    Script {
        skill: Option<File>,
        workspace: Option<File>,
    },
}

pub struct Request {
    pub identity: String,
    pub server_revision: Option<(String, i32)>,
    pub profile: Profile,
    pub mode: Mode,
    pub command: Vec<String>,
    pub environment: BTreeMap<String, String>,
    pub directories: Vec<DirectoryGrant>,
    pub network: crate::network::Scope,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum FailureKind {
    Input,
    Supervisor,
    Archive,
    Image,
    Directory,
    Engine,
    Protocol,
    OutputLimit,
    WorkspaceLimit,
    NetworkLimit,
    Cancelled,
    Timeout,
    StopUnconfirmed,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Failure {
    pub kind: FailureKind,
    /// A command frame may already have reached the supervisor.
    pub may_have_run: bool,
}

impl std::fmt::Display for Failure {
    fn fmt(&self, out: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(out, "execution failed ({:?})", self.kind)
    }
}

impl std::error::Error for Failure {}

impl From<FailureKind> for Failure {
    fn from(kind: FailureKind) -> Self {
        Self {
            kind,
            may_have_run: false,
        }
    }
}

type Result<T> = std::result::Result<T, Failure>;

#[derive(Debug, PartialEq, Eq)]
pub enum Output {
    Stdout(Vec<u8>),
    Stderr(Vec<u8>),
    Workspace(Vec<u8>),
}

#[derive(Debug, PartialEq, Eq)]
pub struct Exit {
    pub container_id: String,
    pub code: i32,
    pub workspace_bytes: usize,
}

pub struct Process {
    input: Input,
    output: mpsc::Receiver<Output>,
    job: JoinHandle<Result<Exit>>,
    stop: DropGuard,
}

#[derive(Clone)]
pub struct Input(mpsc::Sender<Frame>);

impl Input {
    pub async fn write(&self, bytes: &[u8]) -> Result<()> {
        for chunk in bytes.chunks(CHUNK_BYTES) {
            self.0
                .send(Frame::chunk("stdin", "", chunk))
                .await
                .map_err(|_| FailureKind::Protocol)?;
        }
        Ok(())
    }

    pub async fn close_stdin(&self) -> Result<()> {
        self.0
            .send(Frame::new("stdin-close"))
            .await
            .map_err(|_| FailureKind::Protocol.into())
    }
}

impl Process {
    pub fn input(&self) -> Input {
        self.input.clone()
    }

    pub async fn next(&mut self) -> Option<Output> {
        self.output.recv().await
    }

    /// Wait for the exit evidence and confirmed cleanup, discarding any unread output.
    pub async fn wait(mut self) -> Result<Exit> {
        while self.next().await.is_some() {}
        join(self.job).await
    }

    /// Cancel and wait for cleanup. An unconfirmed stop is returned to the caller.
    pub async fn stop(self) -> Result<()> {
        drop(self.stop);
        match join(self.job).await {
            Ok(_) => Ok(()),
            Err(error) if error.kind == FailureKind::StopUnconfirmed => Err(error),
            Err(_) => Ok(()),
        }
    }
}

impl Engine {
    pub fn new(socket: PathBuf, supervisor: PathBuf) -> Result<Self> {
        if !socket.is_absolute() || !supervisor.is_absolute() {
            return Err(FailureKind::Input.into());
        }
        Ok(Self {
            docker: docker::Docker::new(socket),
            supervisor,
            mount_root: None,
            active: Arc::default(),
        })
    }

    pub fn with_mount_root(mut self, root: PathBuf) -> Self {
        self.mount_root = Some(root);
        self
    }

    pub async fn validate_directories(&self, grants: &[DirectoryGrant]) -> Result<()> {
        directories::inspect(self.mount_root.clone(), grants.to_vec()).await
    }

    pub fn runtimes(&self) -> Vec<RuntimeStatus> {
        let mut runtimes: Vec<_> = self
            .active
            .lock()
            .expect("执行容器登记锁")
            .values()
            .cloned()
            .collect();
        runtimes.sort_unstable_by(|a, b| (&a.id, &a.container_id).cmp(&(&b.id, &b.container_id)));
        runtimes
    }

    /// The caller holds the approval for any mounts. Cleanup only removes
    /// resources created by this dispatch.
    pub async fn open(&self, request: Request, cancel: &CancellationToken) -> Result<Process> {
        self.validate_directories(&request.directories).await?;
        let (start, bundle) = prepare(&self.supervisor, self.mount_root.clone(), request).await?;
        let lifetime = Lifetime {
            deadline: Instant::now() + start.profile.timeout,
            cancel: cancel.child_token(),
        };
        let stop = lifetime.cancel.clone().drop_guard();
        let (send, input) = mpsc::channel(16);
        let (out, output) = mpsc::channel(16);
        let (ready, receive) = oneshot::channel();
        let job = tokio::spawn(run(
            self.clone(),
            start,
            bundle,
            lifetime,
            input,
            out,
            ready,
        ));
        if receive.await.is_err() {
            return join(job)
                .await
                .and_then(|_| Err(FailureKind::Protocol.into()));
        }
        Ok(Process {
            input: Input(send),
            output,
            job,
            stop,
        })
    }
}

async fn join(job: JoinHandle<Result<Exit>>) -> Result<Exit> {
    job.await.unwrap_or(Err(Failure {
        kind: FailureKind::StopUnconfirmed,
        may_have_run: true,
    }))
}

struct Start {
    identity: String,
    server_revision: Option<(String, i32)>,
    profile: Profile,
    frame: Frame,
    mount_root: Option<PathBuf>,
    directories: Vec<DirectoryGrant>,
    network: crate::network::Scope,
}

async fn prepare(
    path: &std::path::Path,
    mount_root: Option<PathBuf>,
    request: Request,
) -> Result<(Start, archive::Bundle)> {
    let Request {
        identity,
        server_revision,
        profile,
        mode,
        command,
        environment,
        directories,
        network,
    } = request;
    if !valid_identity(&identity) || !docker::valid_profile(&profile) {
        return Err(FailureKind::Input.into());
    }
    if server_revision
        .as_ref()
        .is_some_and(|(id, revision)| !valid_identity(id) || *revision < 1)
    {
        return Err(FailureKind::Input.into());
    }
    let mut frame = Frame::new("start");
    frame.mode = match &mode {
        Mode::Stdio => "stdio",
        Mode::Script { .. } => "script",
    }
    .into();
    frame.command = command;
    frame.environment = environment;
    frame.validate_start().map_err(|_| FailureKind::Input)?;
    let path = path.to_owned();
    let bundle = tokio::task::spawn_blocking(move || archive::Bundle::open(&path, mode))
        .await
        .map_err(|_| FailureKind::Supervisor)??;
    Ok((
        Start {
            identity,
            server_revision,
            profile,
            frame,
            mount_root,
            directories,
            network,
        },
        bundle,
    ))
}

fn valid_identity(value: &str) -> bool {
    (1..=128).contains(&value.len())
        && value.as_bytes()[0].is_ascii_alphanumeric()
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"._:-".contains(&byte))
}

struct Lifetime {
    deadline: Instant,
    cancel: CancellationToken,
}

impl Lifetime {
    async fn run<T>(&self, task: impl Future<Output = Result<T>>) -> Result<T> {
        tokio::select! {
            biased;
            _ = self.cancel.cancelled() => Err(FailureKind::Cancelled.into()),
            result = timeout_at(self.deadline, task) => result.unwrap_or(Err(FailureKind::Timeout.into())),
        }
    }
}

async fn run(
    engine: Engine,
    start: Start,
    bundle: archive::Bundle,
    lifetime: Lifetime,
    input: mpsc::Receiver<Frame>,
    output: mpsc::Sender<Output>,
    ready: oneshot::Sender<()>,
) -> Result<Exit> {
    let Start {
        identity,
        server_revision,
        profile,
        frame,
        mount_root,
        directories,
        network,
    } = start;
    let mut labels = BTreeMap::from([
        (docker::MANAGED, String::from("true")),
        (docker::IDENTITY, identity.clone()),
    ]);
    let (server_id, server_revision) = match server_revision {
        Some((id, revision)) => {
            labels.insert("elysian.agent.execution.server-id", id.clone());
            labels.insert(
                "elysian.agent.execution.server-revision",
                revision.to_string(),
            );
            (Some(id), Some(revision))
        }
        None => (None, None),
    };
    let mut resources = docker::Resources::new(engine.docker, &labels);
    let mut registered = None;
    let mut may_have_run = false;
    let script = frame.mode == "script";
    let result = async {
        lifetime.run(resources.inspect_image(&profile)).await?;
        resources.prepare(&lifetime, &profile.image, bundle).await?;
        lifetime
            .run(directories::inspect(mount_root, directories.clone()))
            .await?;
        let id = resources
            .create(&lifetime, &profile, script, &directories)
            .await?;
        let mut socket = lifetime.run(resources.attach(&id)).await?;
        let runtime = RuntimeStatus {
            id: identity,
            container_id: id.clone(),
            server_id,
            server_revision,
            state: "running",
        };
        engine
            .active
            .lock()
            .expect("执行容器登记锁")
            .insert(id.clone(), runtime);
        registered = Some(id.clone());
        lifetime.run(resources.start(&id)).await?;
        lifetime
            .run(async {
                may_have_run = true;
                stream::write_frame(socket.get_mut(), frame).await
            })
            .await?;
        if ready.send(()).is_err() {
            return Err(FailureKind::Cancelled.into());
        }
        let (code, workspace_bytes) = lifetime
            .run(stream::exchange(socket, input, output, script, network))
            .await?;
        Ok(Exit {
            container_id: id,
            code,
            workspace_bytes,
        })
    }
    .await;

    if let Some(id) = &registered
        && let Some(runtime) = engine.active.lock().expect("执行容器登记锁").get_mut(id)
    {
        runtime.state = "stopping";
    }
    if !matches!(
        timeout(Duration::from_secs(5), resources.cleanup()).await,
        Ok(Ok(()))
    ) {
        return Err(Failure {
            kind: FailureKind::StopUnconfirmed,
            may_have_run,
        });
    }
    if let Some(id) = registered {
        engine.active.lock().expect("执行容器登记锁").remove(&id);
    }
    result.map_err(|mut failure: Failure| {
        failure.may_have_run = may_have_run;
        failure
    })
}
