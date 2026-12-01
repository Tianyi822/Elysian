//! Agent Worker 父进程。工具调用、审批及持久化由注入的父侧驱动持有。
mod driver;

use crate::protocol::{
    Frame, ModelResponse, Step, append_frame_chunk, copy_steps, encode_frame, identifier,
};
use driver::{Agent, CallbackReply, Driver};
use nix::{
    sys::signal::{Signal, killpg},
    unistd::Pid,
};
use serde_json::value::RawValue;
use std::{
    fmt,
    future::{Future, pending},
    io,
    path::PathBuf,
    pin::Pin,
    process::Stdio,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    process::{Child, ChildStderr, ChildStdin, ChildStdout, Command},
    sync::{OwnedSemaphorePermit, Semaphore, mpsc, oneshot},
    task::JoinHandle,
    time::{Instant, timeout_at},
};
use tokio_util::sync::CancellationToken;

const CANCEL_GRACE: Duration = Duration::from_secs(5);
const STDERR_LIMIT: usize = 4096;

#[derive(Debug, PartialEq, Eq)]
pub enum WorkerError {
    Invalid(String),
    Busy,
    Interrupted(String),
    Cancelled,
    WaitingApproval,
    Agent(String),
    Tool {
        index: usize,
        tool: String,
        message: String,
    },
}
impl fmt::Display for WorkerError {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Invalid(message) | Self::Interrupted(message) | Self::Agent(message) => {
                out.write_str(message)
            }
            Self::Busy => out.write_str("工作进程已有任务"),
            Self::Cancelled => out.write_str("工作进程任务已取消"),
            Self::WaitingApproval => out.write_str("任务正在等待审批"),
            Self::Tool {
                index,
                tool,
                message,
            } => write!(out, "第 {} 步工具 {tool} 调用失败：{message}", index + 1),
        }
    }
}
impl std::error::Error for WorkerError {}

#[derive(Clone)]
pub struct Options {
    pub path: PathBuf,
    pub args: Vec<String>,
    pub handshake_timeout: Duration,
}
impl Options {
    pub fn current() -> io::Result<Self> {
        Ok(Self {
            path: std::env::current_exe()?,
            args: vec!["__agent-worker".into()],
            handshake_timeout: Duration::from_secs(5),
        })
    }
}

#[derive(Debug)]
pub enum AgentOperation {
    Model,
    Tool {
        response_id: String,
        index: usize,
        call_id: String,
        step: Step,
    },
    Finalize {
        response_id: String,
    },
}
#[derive(Debug)]
pub enum AgentReply {
    Model(ModelResponse),
    Confirmed,
}
#[derive(Debug)]
pub enum AgentFailure {
    WaitingApproval,
    Failed(String),
}

type Callback = Arc<
    dyn Fn(CancellationToken, Frame) -> Pin<Box<dyn Future<Output = CallbackReply> + Send>>
        + Send
        + Sync,
>;
type Outcome = Result<(), WorkerError>;

struct Job {
    start: Frame,
    driver: Driver,
    callback: Callback,
    cancel: CancellationToken,
    response: oneshot::Sender<Outcome>,
    permit: OwnedSemaphorePermit,
}

pub struct Worker {
    generation: String,
    jobs: mpsc::Sender<Job>,
    slot: Arc<Semaphore>,
    closing: CancellationToken,
    done: CancellationToken,
    stderr: Arc<Mutex<Vec<u8>>>,
}

impl Worker {
    pub async fn spawn(cancel: &CancellationToken, options: Options) -> Result<Self, WorkerError> {
        if cancel.is_cancelled() {
            return Err(WorkerError::Cancelled);
        }
        let mut nonce = [0; 16];
        getrandom::fill(&mut nonce).map_err(|error| WorkerError::Interrupted(error.to_string()))?;
        let generation = nonce
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect::<String>();
        let mut child = Command::new(options.path)
            .args(options.args)
            .env_clear()
            .env("PATH", "/usr/local/bin:/usr/bin:/bin")
            .env("LANG", "C.UTF-8")
            .env("HOME", "/tmp")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .process_group(0)
            .kill_on_drop(true)
            .spawn()
            .map_err(|error| WorkerError::Interrupted(format!("启动任务工作进程失败：{error}")))?;
        let pipes = Pipes {
            input: child.stdin.take().expect("已创建输入管道"),
            output: BufReader::new(child.stdout.take().expect("已创建输出管道")),
            line: Vec::new(),
        };
        let stderr = Arc::new(Mutex::new(Vec::new()));
        let mut diagnostics = tokio::spawn(drain_stderr(
            child.stderr.take().expect("已创建诊断管道"),
            stderr.clone(),
        ));
        let (jobs, queue) = mpsc::channel(1);
        let (ready, startup) = oneshot::channel();
        let worker = Self {
            generation: generation.clone(),
            jobs,
            slot: Arc::new(Semaphore::new(1)),
            closing: CancellationToken::new(),
            done: CancellationToken::new(),
            stderr,
        };
        let closing = worker.closing.clone();
        let done = worker.done.clone().drop_guard();
        tokio::spawn(async move {
            supervise(
                child,
                pipes,
                queue,
                closing,
                ready,
                Frame::new(&generation, "hello"),
                options.handshake_timeout,
            )
            .await;
            if timeout_at(
                Instant::now() + Duration::from_millis(100),
                &mut diagnostics,
            )
            .await
            .is_err()
            {
                diagnostics.abort();
                let _ = diagnostics.await;
            }
            drop(done);
        });
        let started = tokio::select! {
            biased;
            _ = cancel.cancelled() => Err(WorkerError::Cancelled),
            result = startup => result.unwrap_or_else(|_| Err(interrupted())),
        };
        if let Err(error) = started {
            worker.close().await;
            return Err(error);
        }
        Ok(worker)
    }

    pub async fn run_batch<F, Fut>(
        &self,
        cancel: &CancellationToken,
        run_id: &str,
        steps: &[Step],
        invoke: F,
    ) -> Outcome
    where
        F: Fn(CancellationToken, usize, Step) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<Option<Box<RawValue>>, String>> + Send + 'static,
    {
        let start = self.start(run_id, "tool-batch", 1)?;
        let steps = copy_steps(steps).map_err(WorkerError::Invalid)?;
        let callback = Arc::new(
            move |cancel, request: Frame| -> Pin<Box<dyn Future<Output = _> + Send>> {
                let result = invoke(
                    cancel,
                    request.index.expect("已校验步骤序号") as usize,
                    Step {
                        tool: request.tool,
                        args: request.args,
                    },
                );
                Box::pin(async { CallbackReply::Batch(result.await) })
            },
        );
        self.submit(cancel, start, Driver::Batch { steps, index: 0 }, callback)
            .await
    }

    pub async fn run_agent<F, Fut>(
        &self,
        cancel: &CancellationToken,
        run_id: &str,
        version: i64,
        invoke: F,
    ) -> Outcome
    where
        F: Fn(CancellationToken, AgentOperation) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<AgentReply, AgentFailure>> + Send + 'static,
    {
        if !matches!(version, 1 | 2) {
            return Err(WorkerError::Invalid("任务驱动名称或版本不受支持".into()));
        }
        let start = self.start(run_id, "agent", version)?;
        let callback = Arc::new(
            move |cancel, request: Frame| -> Pin<Box<dyn Future<Output = _> + Send>> {
                let operation = match request.kind.as_str() {
                    "agent/model" => AgentOperation::Model,
                    "agent/tool" => AgentOperation::Tool {
                        response_id: request.response_id,
                        index: request.index.expect("已校验调用序号") as usize,
                        call_id: request.call_id,
                        step: Step {
                            tool: request.tool,
                            args: request.args,
                        },
                    },
                    "agent/finalize" => AgentOperation::Finalize {
                        response_id: request.response_id,
                    },
                    _ => unreachable!("未登记的父侧操作"),
                };
                let result = invoke(cancel, operation);
                Box::pin(async { CallbackReply::Agent(result.await) })
            },
        );
        self.submit(cancel, start, Driver::Agent(Agent::default()), callback)
            .await
    }

    fn start(&self, run_id: &str, driver: &str, version: i64) -> Result<Frame, WorkerError> {
        if !identifier(run_id) {
            return Err(WorkerError::Invalid("任务编号无效".into()));
        }
        let mut start = Frame::new(&self.generation, "run/start");
        start.run_id = run_id.into();
        start.driver = driver.into();
        start.driver_version = version;
        Ok(start)
    }

    async fn submit(
        &self,
        cancel: &CancellationToken,
        start: Frame,
        driver: Driver,
        callback: Callback,
    ) -> Outcome {
        if cancel.is_cancelled() {
            return Err(WorkerError::Cancelled);
        }
        if self.closing.is_cancelled() || self.done.is_cancelled() {
            return Err(interrupted());
        }
        let permit = self
            .slot
            .clone()
            .try_acquire_owned()
            .map_err(|_| WorkerError::Busy)?;
        let run_cancel = self.closing.child_token();
        let _cancel_on_drop = run_cancel.clone().drop_guard();
        let (response, mut result) = oneshot::channel();
        self.jobs
            .try_send(Job {
                start,
                driver,
                callback,
                cancel: run_cancel.clone(),
                response,
                permit,
            })
            .map_err(|_| interrupted())?;
        tokio::select! {
            biased;
            response = &mut result => response.unwrap_or_else(|_| Err(interrupted())),
            _ = cancel.cancelled() => {
                run_cancel.cancel();
                result.await.unwrap_or_else(|_| Err(interrupted()))
            }
        }
    }

    pub fn is_finished(&self) -> bool {
        self.done.is_cancelled() || self.jobs.is_closed()
    }

    pub async fn done(&self) {
        self.done.cancelled().await;
    }

    pub async fn close(&self) {
        self.closing.cancel();
        self.done().await;
    }

    pub fn stderr_prefix(&self) -> Vec<u8> {
        self.stderr.lock().expect("诊断缓冲锁").clone()
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        self.closing.cancel();
    }
}

fn interrupted() -> WorkerError {
    WorkerError::Interrupted("工作进程已关闭或退出".into())
}

struct Pipes {
    input: ChildStdin,
    output: BufReader<ChildStdout>,
    line: Vec<u8>,
}
impl Pipes {
    async fn read(&mut self) -> Result<Frame, String> {
        loop {
            let chunk = self
                .output
                .fill_buf()
                .await
                .map_err(|error| error.to_string())?;
            if chunk.is_empty() {
                return Err(if self.line.is_empty() {
                    "工作进程已关闭输出"
                } else {
                    "工作进程消息缺少换行结尾"
                }
                .into());
            }
            let (count, complete) = append_frame_chunk(&mut self.line, chunk)?;
            self.output.consume(count);
            if complete {
                let frame = Frame::decode_for_parent(&self.line);
                self.line.clear();
                return frame;
            }
        }
    }

    async fn send(&mut self, bytes: &[u8]) -> Result<(), String> {
        self.input
            .write_all(bytes)
            .await
            .map_err(|error| error.to_string())
    }
}

async fn drain_stderr(mut pipe: ChildStderr, captured: Arc<Mutex<Vec<u8>>>) {
    let mut buffer = [0; STDERR_LIMIT];
    while let Ok(count @ 1..) = pipe.read(&mut buffer).await {
        let mut captured = captured.lock().expect("诊断缓冲锁");
        let keep = count.min(STDERR_LIMIT - captured.len());
        captured.extend_from_slice(&buffer[..keep]);
    }
}

async fn supervise(
    mut child: Child,
    mut pipes: Pipes,
    mut queue: mpsc::Receiver<Job>,
    closing: CancellationToken,
    ready: oneshot::Sender<Outcome>,
    hello: Frame,
    handshake_timeout: Duration,
) {
    let deadline = Instant::now() + handshake_timeout;
    let startup = tokio::select! {
        _ = closing.cancelled() => Err("工作进程启动已取消".into()),
        result = timeout_at(deadline, async {
            pipes.send(&encode_frame(&hello)?).await?;
            let frame = pipes.read().await?;
            frame.basic(&hello.generation)?;
            if frame.kind != "ready" || !frame.control_only() {
                return Err("工作进程未返回合法就绪消息".into());
            }
            Ok(())
        }) => result.unwrap_or_else(|_| Err("工作进程握手超时".into())),
    };
    if let Err(error) = startup {
        terminate(&mut child).await;
        let _ = ready.send(Err(WorkerError::Interrupted(error)));
        return;
    }
    if ready.send(Ok(())).is_err() {
        terminate(&mut child).await;
        return;
    }

    let mut sequence = 0u64;
    loop {
        let job = tokio::select! {
            biased;
            _ = closing.cancelled() => break,
            _ = child.wait() => return,
            _ = pipes.read() => {
                terminate(&mut child).await;
                return;
            }
            job = queue.recv() => job,
        };
        let Some(mut job) = job else {
            break;
        };
        sequence += 1;
        job.start.request_id = format!("request-{sequence}");
        let outcome = tokio::select! {
            biased;
            result = drive(&mut pipes, &mut job) => result,
            _ = child.wait() => Err(interrupted()),
        };
        job.cancel.cancel();
        let reusable = !matches!(outcome, Err(WorkerError::Interrupted(_)));
        if !reusable {
            terminate(&mut child).await;
        }
        drop(job.permit);
        let _ = job.response.send(outcome);
        if !reusable {
            return;
        }
    }

    let deadline = Instant::now() + CANCEL_GRACE;
    let shutdown = encode_frame(&Frame::new(&hello.generation, "shutdown"));
    if let Ok(bytes) = shutdown {
        let _ = timeout_at(deadline, pipes.send(&bytes)).await;
    }
    drop(pipes);
    if !matches!(timeout_at(deadline, child.wait()).await, Ok(Ok(_))) {
        terminate(&mut child).await;
    }
}

async fn terminate(child: &mut Child) {
    if let Some(id) = child.id() {
        let _ = killpg(Pid::from_raw(id as i32), Signal::SIGKILL);
    }
    let _ = child.kill().await;
}

/// 回调独立持有在途操作。中断 Worker 时通知取消，回调仍可收取并持久化实际回执。
async fn drive(pipes: &mut Pipes, job: &mut Job) -> Outcome {
    if job.cancel.is_cancelled() {
        return Err(WorkerError::Cancelled);
    }
    if let Driver::Batch { steps, .. } = &job.driver {
        job.start.steps.clone_from(steps);
    }
    let bytes = encode_frame(&job.start).map_err(WorkerError::Invalid)?;
    let mut grace = None;
    send_during_run(pipes, &job.cancel, &bytes, &mut grace).await?;
    let mut running: Option<(Frame, JoinHandle<CallbackReply>)> = None;
    let mut failure = None;
    let mut finished = false;
    let mut cancel_sent = false;
    let mut requested = false;

    loop {
        if grace.is_some() || job.cancel.is_cancelled() {
            let deadline = *grace.get_or_insert_with(|| Instant::now() + CANCEL_GRACE);
            if !finished && !cancel_sent {
                let bytes = encode_frame(&job.start.for_run("run/cancel"))
                    .map_err(WorkerError::Interrupted)?;
                timeout_at(deadline, pipes.send(&bytes))
                    .await
                    .map_err(|_| cancel_timeout())?
                    .map_err(WorkerError::Interrupted)?;
                cancel_sent = true;
            }
        }
        if finished && running.is_none() {
            return if grace.is_some() {
                Err(WorkerError::Cancelled)
            } else {
                failure.map_or(Ok(()), Err)
            };
        }

        tokio::select! {
            biased;
            _ = job.cancel.cancelled(), if grace.is_none() => continue,
            _ = wait_for_deadline(grace) => return Err(cancel_timeout()),
            frame = pipes.read() => {
                let frame = frame.map_err(WorkerError::Interrupted)?;
                frame.basic(&job.start.generation).map_err(WorkerError::Interrupted)?;
                if finished || frame.run_id != job.start.run_id || frame.request_id != job.start.request_id {
                    return Err(WorkerError::Interrupted("工作进程消息不属于当前运行".into()));
                }
                if frame.kind == "run/finished" {
                    let valid = frame.run_only() && match frame.status.as_str() {
                        "cancelled" => cancel_sent,
                        "succeeded" => running.is_none() && failure.is_none() && job.driver.next_request(&job.start).is_none(),
                        "waiting-approval" => running.is_none() && failure == Some(WorkerError::WaitingApproval),
                        "failed" => running.is_none() && failure.is_some() && failure != Some(WorkerError::WaitingApproval),
                        _ => false,
                    };
                    if !valid {
                        return Err(WorkerError::Interrupted("工作进程结束状态与父侧执行事实不符".into()));
                    }
                    finished = true;
                    continue;
                }

                let expected = job.driver.next_request(&job.start).filter(|expected| {
                    !requested && failure.is_none() && Driver::accepts(frame, expected)
                }).ok_or_else(|| WorkerError::Interrupted("工作进程操作与父侧计划不符或越序".into()))?;
                requested = true;
                if grace.is_none() && !job.cancel.is_cancelled() {
                    let token = job.cancel.clone();
                    let callback = job.callback.clone();
                    let request = expected.clone();
                    running = Some((expected, tokio::spawn(async move { callback(token, request).await })));
                }
            }
            result = wait_for_callback(&mut running) => {
                let (request, _) = running.take().expect("有已完成的父侧调用");
                if grace.is_some() || job.cancel.is_cancelled() {
                    continue;
                }
                let result = result.unwrap_or_else(|_| job.driver.callback_panicked());
                let (reply, error) = job.driver.reply(&request, result).map_err(WorkerError::Interrupted)?;
                failure = error;
                send_during_run(pipes, &job.cancel, &reply, &mut grace).await?;
                requested = false;
            }
        }
    }
}

async fn wait_for_callback(
    running: &mut Option<(Frame, JoinHandle<CallbackReply>)>,
) -> Result<CallbackReply, tokio::task::JoinError> {
    match running {
        Some((_, callback)) => callback.await,
        None => pending().await,
    }
}

async fn wait_for_deadline(grace: Option<Instant>) {
    match grace {
        Some(deadline) => tokio::time::sleep_until(deadline).await,
        None => pending().await,
    }
}

fn cancel_timeout() -> WorkerError {
    WorkerError::Interrupted("取消后工作进程或父侧操作未在 5 秒内收尾".into())
}

async fn send_during_run(
    pipes: &mut Pipes,
    cancel: &CancellationToken,
    bytes: &[u8],
    grace: &mut Option<Instant>,
) -> Outcome {
    let write = pipes.send(bytes);
    tokio::pin!(write);
    tokio::select! {
        biased;
        result = &mut write => result.map_err(WorkerError::Interrupted),
        _ = cancel.cancelled() => {
            let deadline = *grace.get_or_insert_with(|| Instant::now() + CANCEL_GRACE);
            timeout_at(deadline, write).await.map_err(|_| cancel_timeout())?
                .map_err(WorkerError::Interrupted)
        }
    }
}
