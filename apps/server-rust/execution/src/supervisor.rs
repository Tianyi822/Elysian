use crate::{
    Result,
    protocol::{CHUNK_BYTES, Frame, MAX_FRAME_BYTES, read_frame},
    protocol_error, workspace,
};
use nix::{
    errno::Errno,
    sys::{
        signal::{Signal, kill, killpg},
        wait::{WaitPidFlag, WaitStatus, waitpid},
    },
    unistd::Pid,
};
use std::{
    collections::HashMap,
    path::Path,
    process::Stdio,
    sync::{Arc, Mutex as StdMutex},
    time::Duration,
};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWriteExt, BufReader},
    net::TcpListener,
    process::Command,
    sync::{Mutex, mpsc, oneshot},
    task::JoinSet,
};
use tokio_util::sync::CancellationToken;

mod proxy;

struct Tunnel {
    opened: Option<oneshot::Sender<Frame>>,
    data: mpsc::Sender<(Vec<u8>, oneshot::Sender<()>)>,
    stop: CancellationToken,
}

struct Supervisor {
    output: Mutex<tokio::io::Stdout>,
    stop: CancellationToken,
    tunnels: StdMutex<HashMap<String, Tunnel>>,
    tunnel_tasks: Mutex<JoinSet<()>>,
}

impl Supervisor {
    async fn send(&self, frame: Frame) -> Result<()> {
        let mut bytes = serde_json::to_vec(&frame)?;
        if bytes.len() > MAX_FRAME_BYTES {
            return Err(protocol_error());
        }
        bytes.push(b'\n');
        let result = tokio::select! {
            _ = self.stop.cancelled() => return Err(protocol_error()),
            result = async {
                let mut output = self.output.lock().await;
                output.write_all(&bytes).await?;
                output.flush().await
            } => result,
        };
        if result.is_err() {
            self.stop.cancel();
        }
        result.map_err(Into::into)
    }

    async fn copy_stream(&self, kind: &str, mut stream: impl AsyncRead + Unpin) -> Result<()> {
        let mut buffer = [0u8; CHUNK_BYTES];
        loop {
            let count = tokio::select! {
                _ = self.stop.cancelled() => return Ok(()),
                count = stream.read(&mut buffer) => count?,
            };
            if count == 0 {
                return Ok(());
            }
            self.send(Frame::chunk(kind, "", &buffer[..count])).await?;
        }
    }

    async fn accept(&self, frame: Frame, input: &mpsc::Sender<Frame>) -> Result<()> {
        match frame.kind.as_str() {
            "stdin" | "stdin-close" => input.try_send(frame).map_err(|_| protocol_error()),
            "proxy-opened" => {
                let pending = self
                    .tunnels
                    .lock()
                    .unwrap()
                    .get_mut(&frame.id)
                    .and_then(|tunnel| tunnel.opened.take());
                if let Some(pending) = pending {
                    let _ = pending.send(frame);
                }
                Ok(())
            }
            "proxy-close" => {
                self.close_tunnel(&frame.id).await;
                Ok(())
            }
            "proxy-data" => {
                let sender = self
                    .tunnels
                    .lock()
                    .unwrap()
                    .get(&frame.id)
                    .map(|tunnel| tunnel.data.clone());
                if let Some(sender) = sender {
                    let result = tokio::time::timeout(Duration::from_secs(10), async {
                        let (sent, received) = oneshot::channel();
                        sender
                            .send((frame.bytes(), sent))
                            .await
                            .map_err(|_| protocol_error())?;
                        received.await.map_err(|_| protocol_error())
                    })
                    .await;
                    if !matches!(result, Ok(Ok(()))) {
                        self.close_tunnel(&frame.id).await;
                    }
                }
                Ok(())
            }
            _ => Err(protocol_error()),
        }
    }

    async fn close_tunnel(&self, id: &str) {
        if let Some(tunnel) = self.tunnels.lock().unwrap().remove(id) {
            tunnel.stop.cancel();
        }
    }
}

/// The host must launch this entry point as PID 1 in a dedicated Linux container.
pub async fn serve() -> Result<()> {
    if !cfg!(target_os = "linux") || std::process::id() != 1 {
        return Err("执行监督器仅允许在专属容器中运行".into());
    }
    let shared = Arc::new(Supervisor {
        output: Mutex::new(tokio::io::stdout()),
        stop: CancellationToken::new(),
        tunnels: StdMutex::new(HashMap::new()),
        tunnel_tasks: Mutex::new(JoinSet::new()),
    });
    let mut tasks = JoinSet::new();
    let result = execute(shared.clone(), &mut tasks).await;
    shared.stop.cancel();
    shared.tunnel_tasks.lock().await.shutdown().await;
    tasks.abort_all();
    while tasks.join_next().await.is_some() {}
    result
}

async fn execute(shared: Arc<Supervisor>, tasks: &mut JoinSet<()>) -> Result<()> {
    let mut reader = BufReader::new(tokio::io::stdin());
    let start = read_frame(&mut reader).await?;
    start.validate_start()?;
    if start.mode == "script" {
        let stop = shared.stop.clone();
        tokio::task::spawn_blocking(move || {
            workspace::copy_initial(
                Path::new("/bundle/initial-workspace"),
                Path::new("/workspace"),
                &stop,
            )
        })
        .await??;
    }
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let proxy_address = format!("http://{}", listener.local_addr()?);
    let proxy = shared.clone();
    tasks.spawn(async move {
        proxy::listen(proxy, listener).await;
    });
    let program = find_program(&start.command[0]);
    let mut command = Command::new(program);
    command
        .args(&start.command[1..])
        .current_dir(if start.mode == "stdio" {
            "/tmp"
        } else {
            "/workspace"
        })
        .env_clear()
        .env(
            "PATH",
            "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin",
        )
        .env("HOME", "/tmp")
        .env("TMPDIR", "/tmp")
        .envs(&start.environment)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .process_group(0);
    for key in [
        "HTTP_PROXY",
        "HTTPS_PROXY",
        "ALL_PROXY",
        "http_proxy",
        "https_proxy",
        "all_proxy",
    ] {
        command.env(key, &proxy_address);
    }
    command.env("NO_PROXY", "").env("no_proxy", "");
    let mut child = match command.spawn() {
        Ok(child) => child,
        Err(_) => {
            let _ = shared.send(Frame::new("error")).await;
            return Err(protocol_error());
        }
    };
    let group = ChildGroup(Pid::from_raw(child.id().unwrap() as i32));
    let mut stdin = child.stdin.take().unwrap();
    let stdout = child.stdout.take().unwrap();
    let stderr = child.stderr.take().unwrap();
    let (input_tx, mut input_rx) = mpsc::channel::<Frame>(16);
    let stop = shared.stop.clone();
    tasks.spawn(async move {
        loop {
            tokio::select! {
                _ = stop.cancelled() => return,
                frame = input_rx.recv() => {
                    let Some(frame) = frame else { return; };
                    if frame.kind == "stdin-close" { break; }
                    let bytes = frame.bytes();
                    let result = tokio::select! {
                        _ = stop.cancelled() => return,
                        result = stdin.write_all(&bytes) => result,
                    };
                    if result.is_err() { break; }
                }
            }
        }
        drop(stdin);
        // Preserve the bounded pending-input behavior after stdin has closed.
        stop.cancelled().await;
        drop(input_rx);
    });
    let receiving = shared.clone();
    tasks.spawn(async move {
        loop {
            let result = tokio::select! {
                _ = receiving.stop.cancelled() => return,
                result = read_frame(&mut reader) => result,
            };
            let accepted = match result {
                Ok(frame) => receiving.accept(frame, &input_tx).await.is_ok(),
                Err(_) => false,
            };
            if !accepted {
                receiving.stop.cancel();
                return;
            }
        }
    });
    let output = shared.clone();
    let out = tokio::spawn(async move { output.copy_stream("stdout", stdout).await });
    let output = shared.clone();
    let err = tokio::spawn(async move { output.copy_stream("stderr", stderr).await });
    let status = tokio::select! {
        status = child.wait() => status,
        _ = shared.stop.cancelled() => { group.kill(); child.wait().await },
    };
    group.kill();
    let stopped = stop_descendants().await;
    if stopped.is_err() {
        out.abort();
        err.abort();
        let _ = shared.send(Frame::new("error")).await;
        return stopped;
    }
    out.await??;
    err.await??;
    if shared.stop.is_cancelled() {
        return Err(protocol_error());
    }
    let status = status.map_err(|_| protocol_error())?;
    if start.mode == "script" {
        let (sender, mut receiver) = mpsc::channel(1);
        let stop = shared.stop.clone();
        let archive = tokio::task::spawn_blocking(move || {
            workspace::archive(Path::new("/workspace"), WorkspaceWriter(sender), &stop)
        });
        while let Some(frame) = receiver.recv().await {
            if shared.send(frame).await.is_err() {
                drop(receiver);
                shared.stop.cancel();
                let _ = archive.await;
                return Err(protocol_error());
            }
        }
        if !matches!(archive.await, Ok(Ok(()))) {
            let _ = shared.send(Frame::new("error")).await;
            return Err(protocol_error());
        }
    }
    let mut frame = Frame::new("exit");
    frame.exit_code = status.code().map_or(-1, i64::from);
    shared.send(frame).await
}

fn find_program(program: &str) -> String {
    if program.contains('/') {
        return program.into();
    }
    use std::os::unix::fs::PermissionsExt;
    for directory in std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default()) {
        let file = directory.join(program);
        if file
            .metadata()
            .is_ok_and(|metadata| metadata.is_file() && metadata.permissions().mode() & 0o111 != 0)
        {
            return if file.is_absolute() {
                file.to_string_lossy().into()
            } else {
                String::new()
            };
        }
    }
    String::new()
}

struct ChildGroup(Pid);
impl ChildGroup {
    fn kill(&self) {
        let _ = killpg(self.0, Signal::SIGKILL);
    }
}
impl Drop for ChildGroup {
    fn drop(&mut self) {
        self.kill();
    }
}

async fn stop_descendants() -> Result<()> {
    if !cfg!(target_os = "linux") || std::process::id() != 1 {
        return Err(protocol_error());
    }
    match kill(Pid::from_raw(-1), Signal::SIGKILL) {
        Ok(()) | Err(Errno::ESRCH) => {}
        Err(_) => return Err(protocol_error()),
    }
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    loop {
        loop {
            match waitpid(Pid::from_raw(-1), Some(WaitPidFlag::WNOHANG)) {
                Ok(WaitStatus::StillAlive) | Err(_) => break,
                Ok(_) => {}
            }
        }
        let remaining = std::fs::read_dir("/proc")?.any(|entry| {
            entry.is_ok_and(|entry| {
                entry
                    .file_name()
                    .to_string_lossy()
                    .parse::<u32>()
                    .is_ok_and(|pid| pid > 1)
            })
        });
        if !remaining {
            return Ok(());
        }
        if tokio::time::Instant::now() >= deadline {
            return Err("执行进程停止未确认".into());
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

struct WorkspaceWriter(mpsc::Sender<Frame>);
impl std::io::Write for WorkspaceWriter {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        for chunk in bytes.chunks(CHUNK_BYTES) {
            self.0
                .blocking_send(Frame::chunk("workspace", "", chunk))
                .map_err(|_| std::io::ErrorKind::BrokenPipe)?;
        }
        Ok(bytes.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}
