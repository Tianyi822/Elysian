use super::{FailureKind, Output, Result, archive::WORKSPACE_LIMIT, proxy};
use crate::network::Scope;
use crate::protocol::{Frame, MAX_FRAME_BYTES};
use std::sync::{Arc, atomic::AtomicUsize};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader},
    net::UnixStream,
    sync::mpsc,
};

const STREAM_LIMIT: usize = 2 << 20;

pub(super) async fn write_frame(
    socket: &mut (impl AsyncWrite + Unpin),
    frame: Frame,
) -> Result<()> {
    let mut data = serde_json::to_vec(&frame).map_err(|_| FailureKind::Protocol)?;
    if data.len() > MAX_FRAME_BYTES {
        return Err(FailureKind::Protocol.into());
    }
    data.push(b'\n');
    socket
        .write_all(&data)
        .await
        .map_err(|_| FailureKind::Protocol.into())
}

pub(super) async fn exchange(
    socket: BufReader<UnixStream>,
    mut input: mpsc::Receiver<Frame>,
    output: mpsc::Sender<Output>,
    script: bool,
    network: Scope,
) -> Result<(i32, usize)> {
    let (reader, mut writer) = tokio::io::split(socket);
    let (control, mut reply) = mpsc::channel(16);
    let (requests, proxy_requests) = mpsc::channel(1);
    let write = async {
        loop {
            let frame = tokio::select! {
                biased;
                Some(frame) = reply.recv() => frame,
                Some(frame) = input.recv() => frame,
                else => std::future::pending().await,
            };
            write_frame(&mut writer, frame).await?;
        }
    };
    let read = read_output(reader, output, requests, script);
    let bytes = Arc::new(AtomicUsize::new(0));
    let proxy = proxy::run(network, proxy_requests, control, bytes.clone(), proxy::dial);
    tokio::pin!(write);
    tokio::pin!(read);
    tokio::pin!(proxy);
    tokio::select! {
        biased;
        result = &mut proxy => result.and(Err(FailureKind::Protocol.into())),
        result = &mut read => result.and_then(|exit| proxy::checked_exit(&bytes, exit)),
        result = &mut write => result,
    }
}

async fn read_output(
    reader: impl AsyncRead + Unpin,
    output: mpsc::Sender<Output>,
    proxy: mpsc::Sender<proxy::Request>,
    script: bool,
) -> Result<(i32, usize)> {
    let mut mux = Multiplex::new(reader);
    let (mut combined, mut workspace) = (0, 0);
    loop {
        let frame = mux.next_frame().await?;
        let data = match frame.kind.as_str() {
            "stdout" | "stderr" => {
                let bytes = frame.bytes();
                combined += bytes.len();
                if combined > STREAM_LIMIT {
                    return Err(FailureKind::OutputLimit.into());
                }
                if frame.kind == "stdout" {
                    Output::Stdout(bytes)
                } else {
                    Output::Stderr(bytes)
                }
            }
            "workspace" => {
                let bytes = frame.bytes();
                workspace += bytes.len();
                if !script || workspace > WORKSPACE_LIMIT {
                    return Err(FailureKind::WorkspaceLimit.into());
                }
                Output::Workspace(bytes)
            }
            "proxy-open" | "proxy-data" | "proxy-close" => {
                proxy::forward(&proxy, frame).await?;
                continue;
            }
            "exit" => {
                let code = i32::try_from(frame.exit_code).map_err(|_| FailureKind::Protocol)?;
                return Ok((code, workspace));
            }
            _ => return Err(FailureKind::Protocol.into()),
        };
        output
            .send(data)
            .await
            .map_err(|_| FailureKind::Cancelled)?;
    }
}

struct Multiplex<R> {
    input: R,
    line: Vec<u8>,
    chunk: Vec<u8>,
    cursor: usize,
    diagnostics: usize,
}

impl<R: AsyncRead + Unpin> Multiplex<R> {
    fn new(input: R) -> Self {
        Self {
            input,
            line: Vec::new(),
            chunk: Vec::new(),
            cursor: 0,
            diagnostics: 0,
        }
    }

    async fn next_frame(&mut self) -> Result<Frame> {
        loop {
            let tail = &self.chunk[self.cursor..];
            let line_end = tail.iter().position(|byte| *byte == b'\n');
            let count = line_end.unwrap_or(tail.len());
            if self.line.len() + count > MAX_FRAME_BYTES + 1 {
                return Err(FailureKind::Protocol.into());
            }
            self.line.extend_from_slice(&tail[..count]);
            self.cursor += count;
            if line_end.is_some() {
                self.cursor += 1;
                let raw = self.line.strip_suffix(b"\r").unwrap_or(&self.line);
                let frame = Frame::decode(raw).map_err(|_| FailureKind::Protocol)?;
                self.line.clear();
                return Ok(frame);
            }
            self.read_packet().await?;
        }
    }

    async fn read_packet(&mut self) -> Result<()> {
        self.chunk.clear();
        self.cursor = 0;
        loop {
            let mut header = [0; 8];
            self.input
                .read_exact(&mut header)
                .await
                .map_err(|_| FailureKind::Protocol)?;
            let length = u32::from_be_bytes(header[4..].try_into().unwrap()) as usize;
            if header[1..4] != [0; 3] || length > 2 * MAX_FRAME_BYTES {
                return Err(FailureKind::Protocol.into());
            }
            match header[0] {
                1 => {}
                2 => {
                    self.diagnostics += length;
                    if self.diagnostics > 4096 {
                        return Err(FailureKind::Protocol.into());
                    }
                }
                _ => return Err(FailureKind::Protocol.into()),
            }
            self.chunk.resize(length, 0);
            self.input
                .read_exact(&mut self.chunk)
                .await
                .map_err(|_| FailureKind::Protocol)?;
            if header[0] == 1 {
                return Ok(());
            }
            self.chunk.clear();
        }
    }
}
