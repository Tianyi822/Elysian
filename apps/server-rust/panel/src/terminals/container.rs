use super::{
    protocol::{Close, DATA_BYTES},
    session::{Pty, Session},
};
use crate::docker::terminal::{Exec, ProcessIdentity, Started, Status, Terminal};
use std::{io, sync::Arc, time::Duration};
use tokio::io::{AsyncRead, AsyncReadExt};

pub(super) async fn run(session: &Session, terminal: Arc<Terminal>) {
    let setup = tokio::select! {
        biased;
        _ = session.cancelled().cancelled() => {
            session.reaped.cancel();
            return;
        }
        setup = terminal.create() => setup,
    };
    let Ok((exec, nonce)) = setup else {
        session.end(Close(1011, "终端进程启动失败"));
        session.reaped.cancel();
        return;
    };
    if session.cancelled().is_cancelled() {
        session.reaped.cancel();
        return;
    }
    // Once start can reach the Engine, keep ownership of the original exec
    // until exit is proven, even if the opening socket or HTTP request leaves.
    let identity = match exec.start(&nonce).await {
        Ok(Started {
            mut output,
            input,
            identity,
        }) => {
            let io = Pty::Container(input.clone());
            let streamed = if session.cancelled().is_cancelled() {
                false
            } else if session.install(io.clone()).await.is_err() {
                session.end(Close(1011, "终端进程启动失败"));
                false
            } else {
                tokio::select! {
                    biased;
                    _ = session.cancelled().cancelled() => false,
                    result = drain(&mut output, session) => result.is_ok(),
                    _ = session.write_input(&io) => {
                        session.end(Close(1011, "终端输入写入失败"));
                        false
                    },
                }
            };
            session.release_io();
            drop(output);
            input.shutdown().await;
            if streamed && let Some(code) = natural_exit(&exec).await {
                session.exit(code);
                session.reaped.cancel();
                return;
            }
            session.end(Close(1011, "终端进程异常"));
            Some(identity)
        }
        Err(_) => {
            session.end(Close(1011, "终端进程启动失败"));
            None
        }
    };
    confirm_exit(&exec, identity.as_ref()).await;
    session.reaped.cancel();
}

async fn natural_exit(exec: &Exec) -> Option<i32> {
    for attempt in 0..5 {
        if let Status::Exited(code) = exec.inspect().await {
            return Some(code);
        }
        if attempt < 4 {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }
    None
}

async fn confirm_exit(exec: &Exec, identity: Option<&ProcessIdentity>) {
    let mut cleanup = identity;
    loop {
        match exec.inspect().await {
            Status::Exited(_) => return,
            Status::Running => {
                if let Some(process) = cleanup.take() {
                    exec.cleanup(process).await;
                    continue;
                }
            }
            Status::Unknown => {}
        }
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
}

async fn drain(output: &mut (impl AsyncRead + Unpin), session: &Session) -> io::Result<()> {
    let mut bytes = vec![0; DATA_BYTES];
    loop {
        let count = output.read(&mut bytes).await?;
        if count == 0 {
            return Ok(());
        }
        session.output(&bytes[..count]);
    }
}
