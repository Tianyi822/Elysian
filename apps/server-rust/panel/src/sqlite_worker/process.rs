//! SQLite 子进程的唯一所有者，负责启动、请求路由、超时及回收。
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    process::Stdio,
    time::Duration,
};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    process::{Child, ChildStdin, ChildStdout, Command},
    sync::{Mutex, mpsc, oneshot},
    task::JoinHandle,
    time::Instant,
};
use tokio_util::sync::CancellationToken;

#[derive(Debug)]
pub struct WorkerError {
    pub message: String,
    pub code: Option<String>,
}
impl std::fmt::Display for WorkerError {
    fn fmt(&self, out: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        out.write_str(&self.message)
    }
}
impl std::error::Error for WorkerError {}
impl From<&str> for WorkerError {
    fn from(message: &str) -> Self {
        Self {
            message: message.into(),
            code: None,
        }
    }
}

type Reply = Result<Value, WorkerError>;

#[derive(Clone)]
pub struct Options {
    pub path: PathBuf,
    pub args: Vec<String>,
    /// 设置 UID 和 GID 时由进程创建阶段同时降权。
    pub identity: Option<(u32, u32)>,
    pub handshake_timeout: Duration,
}
impl Options {
    pub fn current() -> std::io::Result<Self> {
        Ok(Self {
            path: std::env::current_exe()?,
            args: vec!["__sqlite-worker".into()],
            identity: None,
            handshake_timeout: Duration::from_secs(5),
        })
    }
}

#[derive(Serialize)]
struct Request {
    id: i64,
    kind: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    target: Option<PathBuf>,
}
#[derive(Default, Deserialize)]
#[serde(default)]
struct Response {
    id: i64,
    #[serde(rename = "type")]
    kind: String,
    ok: Option<bool>,
    value: Value,
    error: String,
    code: Option<String>,
}
struct Pending {
    deadline: Instant,
    response: oneshot::Sender<Reply>,
}
struct Submission {
    kind: String,
    target: Option<PathBuf>,
    pending: Pending,
}

pub struct Worker {
    submissions: mpsc::Sender<Submission>,
    stop: CancellationToken,
    jail: Option<PathBuf>,
    closed: std::sync::atomic::AtomicBool,
    task: Mutex<Option<JoinHandle<()>>>,
}

impl Worker {
    pub async fn spawn(file: &Path, create: bool, options: Options) -> Result<Self, WorkerError> {
        Self::launch(file, create, options, None).await
    }

    pub(crate) async fn spawn_managed(
        file: &Path,
        create: bool,
        options: Options,
    ) -> Result<Self, WorkerError> {
        let jail = (cfg!(target_os = "linux") && options.identity.is_some())
            .then(|| file.parent().expect("managed SQLite file has a parent"));
        Self::launch(file, create, options, jail).await
    }

    async fn launch(
        file: &Path,
        create: bool,
        options: Options,
        jail: Option<&Path>,
    ) -> Result<Self, WorkerError> {
        let mut command = Command::new(&options.path);
        command
            .args(&options.args)
            .env_clear()
            .env("PATH", "/usr/local/bin:/usr/bin:/bin")
            .env("HOME", "/tmp")
            .env("ELYSIAN_SQLITE_FILE", file)
            .env("ELYSIAN_SQLITE_CREATE", if create { "1" } else { "0" })
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .kill_on_drop(true);
        if let Some((uid, gid)) = options.identity {
            if let Some(directory) = jail {
                command
                    .env("ELYSIAN_SQLITE_JAIL", directory)
                    .env("ELYSIAN_SQLITE_UID", uid.to_string())
                    .env("ELYSIAN_SQLITE_GID", gid.to_string())
                    .env("ELYSIAN_SQLITE_FILE", in_jail(directory, file)?);
            } else {
                command.uid(uid).gid(gid);
            }
        }
        let mut child = command.spawn().map_err(|error| WorkerError {
            message: error.to_string(),
            code: None,
        })?;
        let input = child.stdin.take().expect("已配置 stdin 管道");
        let mut output = BufReader::new(child.stdout.take().expect("已配置 stdout 管道"));
        let ready = tokio::time::timeout(options.handshake_timeout, async {
            let mut line = Vec::new();
            loop {
                line.clear();
                let count = output
                    .read_until(b'\n', &mut line)
                    .await
                    .map_err(|_| WorkerError::from("SQLite 进程启动失败"))?;
                if count == 0 {
                    return Err(WorkerError::from("SQLite 进程启动失败"));
                }
                if serde_json::from_slice::<Response>(&line)
                    .is_ok_and(|response| response.kind == "ready")
                {
                    return Ok(());
                }
            }
        })
        .await
        .unwrap_or_else(|_| Err("SQLite 进程启动超时".into()));
        if let Err(error) = ready {
            let _ = child.kill().await;
            return Err(error);
        }
        let (submissions, receiver) = mpsc::channel(32);
        let stop = CancellationToken::new();
        let task = tokio::spawn(manage(child, input, output, receiver, stop.clone()));
        Ok(Self {
            submissions,
            stop,
            jail: jail.map(Path::to_path_buf),
            closed: std::sync::atomic::AtomicBool::new(false),
            task: Mutex::new(Some(task)),
        })
    }

    pub async fn request(&self, kind: &str, target: Option<&Path>, budget: Duration) -> Reply {
        if self.closed.load(std::sync::atomic::Ordering::Acquire) {
            return Err("SQLite 会话已关闭".into());
        }
        let (response, receiver) = oneshot::channel();
        let deadline = Instant::now() + budget;
        let target = match (target, self.jail.as_deref()) {
            (Some(path), Some(jail)) => Some(in_jail(jail, path)?),
            (path, None) => path.map(Path::to_path_buf),
            (None, Some(_)) => None,
        };
        let submission = Submission {
            kind: kind.into(),
            target,
            pending: Pending { deadline, response },
        };
        // 等待队列期间同样计入请求时限。超时意味着整条数据库连接失效。
        if tokio::time::timeout_at(deadline, self.submissions.send(submission))
            .await
            .map_err(|_| {
                self.stop.cancel();
                WorkerError::from("SQLite 操作超时，连接已中断")
            })?
            .is_err()
        {
            return Err("SQLite 会话已中断".into());
        }
        receiver
            .await
            .unwrap_or_else(|_| Err("SQLite 会话已中断".into()))
    }

    /// 显式等待子进程被回收；Drop 也会通知后台所有者关闭。
    pub async fn close(&self) {
        self.closed
            .store(true, std::sync::atomic::Ordering::Release);
        self.stop.cancel();
        let mut owner = self.task.lock().await;
        if let Some(task) = owner.as_mut() {
            let _ = task.await;
        }
        owner.take();
    }
}

fn in_jail(directory: &Path, path: &Path) -> Result<PathBuf, WorkerError> {
    let name = path
        .file_name()
        .filter(|_| path.parent() == Some(directory))
        .ok_or_else(|| WorkerError::from("SQLite 文件位置无效"))?;
    Ok(Path::new("/").join(name))
}
impl Drop for Worker {
    fn drop(&mut self) {
        self.stop.cancel();
    }
}

async fn manage(
    mut child: Child,
    mut input: ChildStdin,
    mut output: BufReader<ChildStdout>,
    mut submissions: mpsc::Receiver<Submission>,
    stop: CancellationToken,
) {
    let mut pending = HashMap::<i64, Pending>::new();
    let mut sequence = 0i64;
    let mut line = Vec::new();
    loop {
        let deadline = pending.values().map(|task| task.deadline).min();
        // read_until 支持取消，累积缓冲保留在循环外以继续读取半帧。
        tokio::select! {
            biased;
            _ = stop.cancelled() => break,
            _ = async {
                if let Some(deadline) = deadline {
                    tokio::time::sleep_until(deadline).await;
                } else {
                    std::future::pending::<()>().await;
                }
            } => {
                expire(&mut pending);
                break;
            }
            read = output.read_until(b'\n', &mut line) => {
                match read {
                    Err(_) => break,
                    Ok(count) => {
                        if count == 0 && line.is_empty() {
                            break;
                        }
                        if let Ok(response) = serde_json::from_slice::<Response>(&line)
                            && let Some(task) = pending.remove(&response.id) {
                            let result = if response.ok == Some(true) {
                                Ok(response.value)
                            } else {
                                Err(WorkerError { message: response.error, code: response.code })
                            };
                            let _ = task.response.send(result);
                        }
                        line.clear();
                        if count == 0 {
                            break;
                        }
                    }
                }
            }
            submission = submissions.recv() => {
                let Some(submission) = submission else { break; };
                let Some(id) = sequence.checked_add(1) else { break; };
                sequence = id;
                let request = Request { id, kind: submission.kind, target: submission.target };
                let encoded = serde_json::to_vec(&request);
                match encoded {
                    Err(error) => {
                        let _ = submission.pending.response.send(Err(WorkerError {
                            message: error.to_string(), code: None,
                        }));
                    }
                    Ok(mut bytes) => {
                        bytes.push(b'\n');
                        let write_deadline = deadline.map_or(submission.pending.deadline, |prior| {
                            prior.min(submission.pending.deadline)
                        });
                        pending.insert(id, submission.pending);
                        let sent = tokio::select! {
                            _ = stop.cancelled() => break,
                            result = tokio::time::timeout_at(write_deadline, input.write_all(&bytes)) => result,
                        };
                        if !matches!(sent, Ok(Ok(()))) {
                            expire(&mut pending);
                            break;
                        }
                    }
                }
            }
        }
    }
    submissions.close();
    // 先停止并回收子进程，再向在途请求报告中断。
    drop(input);
    let _ = child.kill().await;
    for (_, task) in pending {
        let _ = task.response.send(Err("SQLite 会话已中断".into()));
    }
    while let Some(submission) = submissions.recv().await {
        let _ = submission
            .pending
            .response
            .send(Err("SQLite 会话已中断".into()));
    }
}
fn expire(pending: &mut HashMap<i64, Pending>) {
    let now = Instant::now();
    let expired: Vec<_> = pending
        .iter()
        .filter(|(_, task)| task.deadline <= now)
        .map(|(id, _)| *id)
        .collect();
    for id in expired {
        if let Some(task) = pending.remove(&id) {
            let _ = task
                .response
                .send(Err("SQLite 操作超时，连接已中断".into()));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, atomic::AtomicBool};

    #[tokio::test]
    async fn cancelled_close_keeps_the_cleanup_join_handle() {
        let (submissions, _receiver) = mpsc::channel(1);
        let (release, finished) = oneshot::channel::<()>();
        let owner = tokio::spawn(async {
            let _ = finished.await;
        });
        let worker = Arc::new(Worker {
            jail: None,
            submissions,
            stop: CancellationToken::new(),
            closed: AtomicBool::new(false),
            task: Mutex::new(Some(owner)),
        });
        // 两次调用均取消等待，后台回收所有权必须继续保留。
        for _ in 0..2 {
            assert!(
                tokio::time::timeout(Duration::from_millis(10), worker.close())
                    .await
                    .is_err()
            );
        }
        release.send(()).unwrap();
        tokio::time::timeout(Duration::from_secs(1), worker.close())
            .await
            .unwrap();
        assert!(worker.task.lock().await.is_none());
    }
}
