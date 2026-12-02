use super::{
    API_PREFIX, Docker, Engine, Error, MAX_JSON, Result, encode_id, valid_web_id,
    validate_object_id,
};
use axum::{
    body::Bytes,
    http::{Method, StatusCode},
};
use serde_json::json;
use std::{
    io::{self, Cursor},
    sync::Arc,
    time::Duration,
};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader, Chain},
    net::{
        UnixStream,
        unix::{OwnedReadHalf, OwnedWriteHalf},
    },
    sync::Mutex,
    time::timeout,
};

const REQUEST_TIME: Duration = Duration::from_secs(10);
const HEADER_LIMIT: usize = 16 * 1024;
const SHELL_PROBE: &str =
    "if [ -x /bin/bash ]; then echo bash=yes; elif [ -x /bin/sh ]; then echo bash=no; fi";
// Record the Linux process start time as well as PID, so a recycled PID cannot
// be mistaken for the original shell after an Engine or transport failure.
const LAUNCHER: &str = r#"read -r stat < "/proc/$$/stat" || exit 1
set -- "$1" "$2" ${stat##*) }
printf '\001ELYSIAN:%s:%s:%s\002' "$1" "$$" "${22}"
exec "$2" -i"#;
const CLEANUP: &str = r#"set -eu
target=$1
birth=$2
same_process() {
  read -r stat < "/proc/$target/stat" || return 1
  set -- ${stat##*) }
  [ "${20:-}" = "$birth" ]
}
same_process || exit 0
kids=""
for file in /proc/[0-9]*/stat; do
  read -r stat < "$file" 2>/dev/null || continue
  set -- ${stat##*) }
  [ "${2:-}" = "$target" ] || continue
  p=${file#/proc/}; p=${p%/stat}
  kids="$kids $p:${20}"
done
for pass in HUP KILL; do
  for kid in $kids; do
    p=${kid%:*}
    read -r stat < "/proc/$p/stat" 2>/dev/null || continue
    set -- ${stat##*) }
    [ "${20:-}" = "${kid#*:}" ] || continue
    kill "-$pass" "$p" 2>/dev/null || true
  done
  if same_process; then kill "-$pass" "$target" 2>/dev/null || true; fi
  if [ "$pass" = HUP ]; then sleep 1; fi
done"#;

pub(crate) struct Terminal {
    engine: Engine,
    pub(crate) requested: String,
    container: String,
}

#[derive(Clone)]
pub(crate) struct Exec {
    terminal: Arc<Terminal>,
    id: String,
}

pub(crate) struct ProcessIdentity {
    pid: String,
    birth: String,
}

pub(crate) struct Started {
    pub(crate) output: BufReader<Chain<Cursor<Bytes>, OwnedReadHalf>>,
    pub(crate) input: Input,
    pub(crate) identity: ProcessIdentity,
}

#[derive(Clone)]
pub(crate) struct Input {
    exec: Exec,
    writer: Arc<Mutex<OwnedWriteHalf>>,
}

pub(crate) enum Status {
    Running,
    Exited(i32),
    Unknown,
}

impl Docker {
    pub(crate) async fn terminal(&self, id: &str) -> Result<Arc<Terminal>> {
        if !valid_web_id(id) {
            return Err(Error::invalid_request("容器 ID 格式无效"));
        }
        let service = self.service().ok_or_else(|| {
            Error::http(
                StatusCode::SERVICE_UNAVAILABLE,
                self.unavailable().unwrap_or_default(),
            )
        })?;
        let response = timeout(
            REQUEST_TIME,
            service
                .engine
                .json(&format!("/containers/{}/json", encode_id(id)), MAX_JSON),
        )
        .await
        .map_err(|_| Error::message("Docker 请求超时"))??;
        if response.status == StatusCode::NOT_FOUND {
            return Err(Error::http(StatusCode::NOT_FOUND, "容器不存在"));
        }
        if !response.status.is_success() || !response.value.is_object() {
            return Err(Error::message(format!(
                "获取容器详情失败（HTTP {}）",
                response.status.as_u16()
            )));
        }
        if response.value["State"]["Status"] != "running" {
            return Err(Error::http(
                StatusCode::CONFLICT,
                "只有运行中的容器可以打开终端",
            ));
        }
        let container = response.value["Id"]
            .as_str()
            .filter(|id| validate_object_id(id).is_ok())
            .ok_or_else(|| Error::message("容器详情缺少完整 ID"))?
            .to_owned();
        Ok(Arc::new(Terminal {
            engine: service.engine.clone(),
            requested: id.into(),
            container,
        }))
    }
}

impl Terminal {
    pub(crate) async fn create(self: &Arc<Self>) -> io::Result<(Exec, String)> {
        let probe = self.command(&["/bin/sh", "-c", SHELL_PROBE]).await?;
        let shell = if probe.windows(8).any(|value| value == b"bash=yes") {
            "/bin/bash"
        } else if probe.windows(7).any(|value| value == b"bash=no") {
            "/bin/sh"
        } else {
            return Err(io::Error::other("该容器内没有可用的 shell"));
        };
        let nonce = crate::random_id::uuid_v4()?;
        let id = self
            .create_exec(
                &["/bin/sh", "-c", LAUNCHER, "--", &nonce, shell],
                true,
                &[
                    "TERM=xterm-256color",
                    "LANG=C.UTF-8",
                    "COLORTERM=truecolor",
                    "HISTFILE=/dev/null",
                ],
            )
            .await?;
        Ok((
            Exec {
                terminal: self.clone(),
                id,
            },
            nonce,
        ))
    }

    async fn create_exec(&self, command: &[&str], tty: bool, env: &[&str]) -> io::Result<String> {
        let body = json!({
            "AttachStdin":tty, "AttachStdout":true, "AttachStderr":true,
            "Tty":tty, "Cmd":command, "Env":env
        });
        let response = timeout(
            REQUEST_TIME,
            self.engine.json_request_body(
                Method::POST,
                &format!("/containers/{}/exec", self.container),
                64 * 1024,
                Some(body.to_string().into()),
            ),
        )
        .await
        .map_err(io::Error::other)?
        .map_err(io::Error::other)?;
        if !response.status.is_success() {
            return Err(io::Error::other("创建容器 exec 失败"));
        }
        response.value["Id"]
            .as_str()
            .filter(|id| validate_object_id(id).is_ok())
            .map(str::to_owned)
            .ok_or_else(|| io::Error::other("创建容器 exec 响应无效"))
    }

    async fn command(&self, command: &[&str]) -> io::Result<Vec<u8>> {
        let id = self.create_exec(command, false, &[]).await?;
        let (status, bytes) = timeout(
            REQUEST_TIME,
            self.engine.request_body(
                Method::POST,
                &format!("/exec/{id}/start"),
                8 * 1024,
                Some(Bytes::from_static(br#"{"Detach":false,"Tty":false}"#)),
            ),
        )
        .await
        .map_err(io::Error::other)?
        .map_err(io::Error::other)?;
        if !status.is_success() {
            return Err(io::Error::other("执行容器命令失败"));
        }
        stdout(&bytes)
    }
}

impl Exec {
    pub(crate) async fn start(&self, nonce: &str) -> io::Result<Started> {
        timeout(REQUEST_TIME, async {
            let Handshake(socket, pending) = self.attach().await?;
            let (read, writer) = socket.into_split();
            // The HTTP parser may already have buffered the first PTY bytes.
            // Consume those before reading from the split socket.
            let mut output = BufReader::new(Cursor::new(pending).chain(read));
            let mut header = Vec::new();
            (&mut output).take(128).read_until(2, &mut header).await?;
            let identity = metadata(&header, nonce)?;
            Ok(Started {
                output,
                input: Input {
                    exec: self.clone(),
                    writer: Arc::new(Mutex::new(writer)),
                },
                identity,
            })
        })
        .await
        .map_err(io::Error::other)?
    }

    async fn attach(&self) -> io::Result<Handshake> {
        let path = format!("{API_PREFIX}/exec/{}/start", self.id);
        let mut socket = self
            .terminal
            .engine
            .connect(&path)
            .await
            .map_err(io::Error::other)?;
        let payload = r#"{"Detach":false,"Tty":true}"#;
        let request = format!(
            "POST {path} HTTP/1.1\r\nHost: localhost\r\nConnection: Upgrade\r\nUpgrade: tcp\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{payload}",
            payload.len()
        );
        socket.write_all(request.as_bytes()).await?;
        let mut head = Vec::new();
        let mut chunk = [0; 1024];
        loop {
            let count = socket.read(&mut chunk).await?;
            if count == 0 {
                return Err(io::ErrorKind::UnexpectedEof.into());
            }
            head.extend_from_slice(&chunk[..count]);
            let mut headers = [httparse::EMPTY_HEADER; 64];
            let mut response = httparse::Response::new(&mut headers);
            match response.parse(&head).map_err(io::Error::other)? {
                httparse::Status::Complete(boundary) if boundary <= HEADER_LIMIT => {
                    if !matches!(response.code, Some(101 | 200)) {
                        return Err(io::Error::other("容器终端未建立双向连接"));
                    }
                    return Ok(Handshake(socket, Bytes::copy_from_slice(&head[boundary..])));
                }
                _ if head.len() >= HEADER_LIMIT => {
                    return Err(io::Error::other("Docker 响应头过大"));
                }
                _ => {}
            }
        }
    }

    pub(crate) async fn inspect(&self) -> Status {
        let Ok(Ok(response)) = timeout(
            REQUEST_TIME,
            self.terminal
                .engine
                .json(&format!("/exec/{}/json", self.id), 64 * 1024),
        )
        .await
        else {
            return Status::Unknown;
        };
        if response.status != StatusCode::OK
            || response.value["ID"] != self.id
            || response.value["ContainerID"] != self.terminal.container
        {
            return Status::Unknown;
        }
        match response.value["Running"].as_bool() {
            Some(true) => Status::Running,
            Some(false) => response.value["ExitCode"]
                .as_i64()
                .and_then(|code| i32::try_from(code).ok())
                .map_or(Status::Unknown, Status::Exited),
            None => Status::Unknown,
        }
    }

    pub(crate) async fn cleanup(&self, process: &ProcessIdentity) {
        let _ = self
            .terminal
            .command(&["/bin/sh", "-c", CLEANUP, "--", &process.pid, &process.birth])
            .await;
    }
}

impl Input {
    pub(crate) async fn resize(&self, [cols, rows]: [u16; 2]) -> io::Result<()> {
        let result = timeout(
            REQUEST_TIME,
            self.exec.terminal.engine.request(
                Method::POST,
                &format!("/exec/{}/resize?h={rows}&w={cols}", self.exec.id),
                8192,
            ),
        )
        .await
        .map_err(io::Error::other)?
        .map_err(io::Error::other)?;
        if result.0.is_success() {
            Ok(())
        } else {
            Err(io::Error::other("容器终端窗口调整失败"))
        }
    }

    pub(crate) async fn write(&self, bytes: &[u8]) -> io::Result<()> {
        self.writer.lock().await.write_all(bytes).await
    }

    pub(crate) async fn shutdown(&self) {
        let _ = self.writer.lock().await.shutdown().await;
    }
}

struct Handshake(UnixStream, Bytes);

pub(super) fn stdout(mut mux: &[u8]) -> io::Result<Vec<u8>> {
    let mut output = Vec::new();
    while let Some(header) = mux.get(..8) {
        let count = u32::from_be_bytes(header[4..8].try_into().unwrap()) as usize;
        if !matches!(header[0], 1 | 2) || header[1..4] != [0; 3] {
            return Err(io::ErrorKind::InvalidData.into());
        }
        mux = &mux[8..];
        let chunk = mux
            .get(..count)
            .ok_or_else(|| io::Error::from(io::ErrorKind::UnexpectedEof))?;
        if header[0] == 1 {
            output.extend_from_slice(chunk);
        }
        mux = &mux[count..];
    }
    if mux.is_empty() {
        Ok(output)
    } else {
        Err(io::ErrorKind::UnexpectedEof.into())
    }
}

fn metadata(header: &[u8], nonce: &str) -> io::Result<ProcessIdentity> {
    let invalid = || io::Error::other("容器终端启动握手无效");
    let header = std::str::from_utf8(header).map_err(io::Error::other)?;
    let header = header
        .strip_prefix("\x01ELYSIAN:")
        .and_then(|header| header.strip_suffix('\x02'))
        .ok_or_else(invalid)?;
    let (received, numbers) = header.split_once(':').ok_or_else(invalid)?;
    let (pid, birth) = numbers.split_once(':').ok_or_else(invalid)?;
    if received != nonce
        || !pid.parse::<i32>().is_ok_and(|number| number > 1)
        || !pid.bytes().all(|byte| byte.is_ascii_digit())
        || pid.starts_with('0')
        || !birth.parse::<u64>().is_ok_and(|number| number > 0)
        || !birth.bytes().all(|byte| byte.is_ascii_digit())
    {
        return Err(invalid());
    }
    Ok(ProcessIdentity {
        pid: pid.into(),
        birth: birth.into(),
    })
}
