use std::{
    future::Future,
    io::{self, IoSlice},
    pin::Pin,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    task::{Context, Poll},
    time::Duration,
};
use tokio::{
    io::{AsyncRead, AsyncWrite, ReadBuf},
    time::{Sleep, sleep},
};

pub(super) struct WriteTimeout<T> {
    inner: T,
    enabled: Arc<AtomicBool>,
    timeout: Duration,
    blocked: Option<Pin<Box<Sleep>>>,
}

impl<T> WriteTimeout<T> {
    pub(super) fn new(inner: T, enabled: Arc<AtomicBool>, timeout: Duration) -> Self {
        Self {
            inner,
            enabled,
            timeout,
            blocked: None,
        }
    }

    fn check(
        &mut self,
        cx: &mut Context<'_>,
        result: Poll<io::Result<usize>>,
        attempted: usize,
    ) -> Poll<io::Result<usize>> {
        if !self.enabled.load(Ordering::Relaxed)
            || matches!(result, Poll::Ready(Err(_)))
            || matches!(result, Poll::Ready(Ok(written)) if written == attempted)
        {
            self.blocked = None;
        } else if result.is_pending() || self.blocked.is_some() {
            let timer = self
                .blocked
                .get_or_insert_with(|| Box::pin(sleep(self.timeout)));
            if timer.as_mut().poll(cx).is_ready() {
                return Poll::Ready(Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "stream write timed out",
                )));
            }
        }
        result
    }
}

impl<T: AsyncRead + Unpin> AsyncRead for WriteTimeout<T> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buffer: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_read(cx, buffer)
    }
}

impl<T: AsyncWrite + Unpin> AsyncWrite for WriteTimeout<T> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bytes: &[u8],
    ) -> Poll<io::Result<usize>> {
        let result = Pin::new(&mut self.inner).poll_write(cx, bytes);
        self.check(cx, result, bytes.len())
    }

    fn poll_write_vectored(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buffers: &[IoSlice<'_>],
    ) -> Poll<io::Result<usize>> {
        let result = Pin::new(&mut self.inner).poll_write_vectored(cx, buffers);
        self.check(cx, result, buffers.iter().map(|buffer| buffer.len()).sum())
    }

    fn is_write_vectored(&self) -> bool {
        self.inner.is_write_vectored()
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_shutdown(cx)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt, duplex},
        time::timeout,
    };

    #[tokio::test]
    async fn only_protected_socket_writes_time_out_when_the_peer_stops_reading() {
        let (socket, mut peer) = duplex(1);
        let enabled = Arc::new(AtomicBool::new(true));
        let mut socket = WriteTimeout::new(socket, enabled.clone(), Duration::from_millis(20));
        socket.write_all(b"a").await.unwrap();
        let error = timeout(Duration::from_secs(2), socket.write_all(b"b"))
            .await
            .unwrap()
            .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::TimedOut);
        enabled.store(false, Ordering::Relaxed);
        assert!(
            timeout(Duration::from_millis(40), socket.write_all(b"b"))
                .await
                .is_err()
        );
        assert_eq!(peer.read_u8().await.unwrap(), b'a');
        socket.write_all(b"c").await.unwrap();
        assert_eq!(peer.read_u8().await.unwrap(), b'c');
    }
}
