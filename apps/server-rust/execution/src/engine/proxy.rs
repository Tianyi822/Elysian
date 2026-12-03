use super::{FailureKind, Result, valid_identity};
use crate::{
    network::{Endpoint, Scope},
    protocol::{CHUNK_BYTES, Frame},
};
use std::{
    collections::HashMap,
    sync::{
        Arc,
        atomic::{
            AtomicBool, AtomicUsize,
            Ordering::{AcqRel, Acquire, Release},
        },
    },
    time::Duration,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpStream, lookup_host},
    sync::{mpsc, oneshot},
    task::{AbortHandle, JoinSet},
    time::timeout,
};

const ACTIVE: usize = 4;
const CONNECTIONS: usize = 64;
const BYTES: usize = 16 << 20;
const DIAL_LIMIT: Duration = Duration::from_secs(10);
const WRITE_LIMIT: Duration = Duration::from_secs(10);
const TUNNEL_LIMIT: Duration = Duration::from_secs(60);

pub(super) struct Request(Frame, oneshot::Sender<()>);

pub(super) async fn forward(requests: &mpsc::Sender<Request>, frame: Frame) -> Result<()> {
    let (finished, wait) = oneshot::channel();
    requests
        .send(Request(frame, finished))
        .await
        .map_err(|_| FailureKind::Protocol)?;
    wait.await.map_err(|_| FailureKind::Protocol)?;
    Ok(())
}

struct Tunnel {
    input: mpsc::Sender<Vec<u8>>,
    task: AbortHandle,
}

pub(super) async fn run<F>(
    scope: Scope,
    mut requests: mpsc::Receiver<Request>,
    reply: mpsc::Sender<Frame>,
    bytes: Arc<AtomicUsize>,
    dial: impl Fn(Arc<Scope>, Endpoint) -> F,
) -> Result<()>
where
    F: Future<Output = Option<TcpStream>> + Send + 'static,
{
    let scope = Arc::new(scope);
    let mut attempts = HashMap::<String, Arc<AtomicBool>>::new();
    let mut tasks = JoinSet::new();
    let mut tunnels = HashMap::<String, Tunnel>::new();
    loop {
        let Request(frame, finished) = tokio::select! {
            biased;
            Some(result) = tasks.join_next() => {
                match result {
                    Ok((id, result)) => { tunnels.remove(&id); result?; }
                    Err(error) if error.is_cancelled() => {}
                    Err(_) => return Err(FailureKind::Protocol.into()),
                }
                continue;
            }
            Some(request) = requests.recv() => request,
            else => std::future::pending().await,
        };
        match frame.kind.as_str() {
            "proxy-open" => {
                let endpoint = Endpoint {
                    scheme: frame.scheme,
                    host: frame.host,
                    port: frame.port,
                };
                if !valid_identity(&frame.id)
                    || tunnels.len() >= ACTIVE
                    || attempts.len() >= CONNECTIONS
                    || attempts.contains_key(&frame.id)
                {
                    opened(&reply, &frame.id, false).await?;
                } else {
                    // Supervisor identifiers are unique for the lifetime of the execution.
                    let live = Arc::new(AtomicBool::new(false));
                    attempts.insert(frame.id.clone(), live.clone());
                    if scope.permits(&endpoint) {
                        let (input, reads) = mpsc::channel(16);
                        let reply = reply.clone();
                        let bytes = bytes.clone();
                        let connection = dial(scope.clone(), endpoint);
                        let id = frame.id.clone();
                        let task = tasks.spawn(async move {
                            let result = tunnel(connection, &id, live, reads, &reply, &bytes).await;
                            (id, result)
                        });
                        tunnels.insert(frame.id, Tunnel { input, task });
                    } else {
                        opened(&reply, &frame.id, false).await?;
                    }
                }
            }
            "proxy-data" => {
                let data = frame.bytes();
                if data.len() > CHUNK_BYTES
                    || !attempts
                        .get(&frame.id)
                        .is_some_and(|live| live.load(Acquire))
                {
                    return Err(FailureKind::Protocol.into());
                }
                account(&bytes, data.len())?;
                if let Some(tunnel) = tunnels.get(&frame.id) {
                    // A final write may arrive while the peer's close is in flight.
                    let _ = tunnel.input.send(data).await;
                }
            }
            "proxy-close" => {
                if let Some(tunnel) = tunnels.remove(&frame.id) {
                    tunnel.task.abort();
                }
            }
            _ => return Err(FailureKind::Protocol.into()),
        }
        let _ = finished.send(());
    }
}

pub(super) async fn dial(scope: Arc<Scope>, endpoint: Endpoint) -> Option<TcpStream> {
    let port = u16::try_from(endpoint.port).ok()?;
    let hosts = lookup_host((endpoint.host.as_str(), port)).await.ok()?;
    let address = scope.checked_address(&endpoint, hosts)?;
    TcpStream::connect(address).await.ok()
}

async fn tunnel(
    connection: impl Future<Output = Option<TcpStream>>,
    id: &str,
    live: Arc<AtomicBool>,
    reads: mpsc::Receiver<Vec<u8>>,
    reply: &mpsc::Sender<Frame>,
    bytes: &AtomicUsize,
) -> Result<()> {
    let Ok(Some(socket)) = timeout(DIAL_LIMIT, connection).await else {
        return opened(reply, id, false).await;
    };
    live.store(true, Release);
    opened(reply, id, true).await?;
    if let Ok(result) = timeout(TUNNEL_LIMIT, relay(socket, id, reads, reply, bytes)).await {
        result?;
    }
    closed(reply, id).await
}

async fn relay(
    socket: TcpStream,
    id: &str,
    mut reads: mpsc::Receiver<Vec<u8>>,
    reply: &mpsc::Sender<Frame>,
    bytes: &AtomicUsize,
) -> Result<()> {
    let (mut reader, mut writer) = socket.into_split();
    let incoming = async {
        let mut buffer = vec![0; CHUNK_BYTES];
        while let Ok(count @ 1..) = reader.read(&mut buffer).await {
            account(bytes, count)?;
            send(reply, Frame::chunk("proxy-data", id, &buffer[..count])).await?;
        }
        Ok(())
    };
    let outgoing = async {
        while let Some(data) = reads.recv().await {
            if !matches!(
                timeout(WRITE_LIMIT, writer.write_all(&data)).await,
                Ok(Ok(()))
            ) {
                break;
            }
        }
        Ok(())
    };
    tokio::select! { result = incoming => result, result = outgoing => result }
}

pub(super) fn checked_exit(bytes: &AtomicUsize, exit: (i32, usize)) -> Result<(i32, usize)> {
    if bytes.load(Acquire) > BYTES {
        return Err(FailureKind::NetworkLimit.into());
    }
    Ok(exit)
}

fn account(bytes: &AtomicUsize, length: usize) -> Result<()> {
    if bytes.fetch_add(length, AcqRel) + length > BYTES {
        return Err(FailureKind::NetworkLimit.into());
    }
    Ok(())
}

async fn opened(reply: &mpsc::Sender<Frame>, id: &str, allowed: bool) -> Result<()> {
    let mut frame = Frame::new("proxy-opened");
    frame.id = id.into();
    if !allowed {
        frame.error = "网络目标未获准或连接失败".into();
    }
    send(reply, frame).await
}

async fn closed(reply: &mpsc::Sender<Frame>, id: &str) -> Result<()> {
    let mut frame = Frame::new("proxy-close");
    frame.id = id.into();
    send(reply, frame).await
}

async fn send(reply: &mpsc::Sender<Frame>, frame: Frame) -> Result<()> {
    reply
        .send(frame)
        .await
        .map_err(|_| FailureKind::Protocol.into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::Ordering::Relaxed;
    use tokio::net::TcpListener;

    fn target() -> Endpoint {
        Endpoint {
            scheme: "http".into(),
            host: "fixture.example.com".into(),
            port: 80,
        }
    }

    fn open(id: &str, endpoint: &Endpoint) -> Frame {
        let mut frame = Frame::new("proxy-open");
        frame.id = id.into();
        frame.scheme = endpoint.scheme.clone();
        frame.host = endpoint.host.clone();
        frame.port = endpoint.port;
        frame
    }

    #[tokio::test]
    async fn relays_an_exact_authorized_tunnel_and_reaps_it_on_abort() {
        timeout(Duration::from_secs(5), async {
            let endpoint = target();
            let scope = Scope::new(vec![endpoint.clone()], Vec::new()).unwrap();
            let server = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let address = server.local_addr().unwrap();
            let dials = Arc::new(AtomicUsize::new(0));
            let (requests, receive) = mpsc::channel(1);
            let (reply, mut replies) = mpsc::channel(16);
            let task = tokio::spawn(run(scope, receive, reply, Arc::new(AtomicUsize::new(0)), {
                let dials = dials.clone();
                move |_, _| {
                    dials.fetch_add(1, Relaxed);
                    async move { TcpStream::connect(address).await.ok() }
                }
            }));

            let wrong = Endpoint {
                port: 81,
                ..endpoint.clone()
            };
            forward(&requests, open("wrong", &wrong)).await.unwrap();
            assert!(!replies.recv().await.unwrap().error.is_empty());
            assert_eq!(dials.load(Relaxed), 0);

            forward(&requests, open("good", &endpoint)).await.unwrap();
            let (mut peer, _) = server.accept().await.unwrap();
            let opened = replies.recv().await.unwrap();
            assert_eq!(opened.id, "good");
            assert_eq!(opened.kind, "proxy-opened");
            assert!(opened.error.is_empty());

            forward(&requests, Frame::chunk("proxy-data", "good", b"out"))
                .await
                .unwrap();
            let mut received = [0; 3];
            peer.read_exact(&mut received).await.unwrap();
            assert_eq!(&received, b"out");
            peer.write_all(b"in").await.unwrap();
            let data = replies.recv().await.unwrap();
            assert_eq!(data.id, "good");
            assert_eq!(data.kind, "proxy-data");
            assert_eq!(data.bytes(), b"in");

            task.abort();
            assert!(task.await.unwrap_err().is_cancelled());
            assert_eq!(peer.read(&mut received).await.unwrap(), 0);
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn denied_opens_count_toward_the_per_execution_limit() {
        let endpoint = target();
        let scope = Scope::new(vec![endpoint.clone()], Vec::new()).unwrap();
        let wrong = Endpoint {
            port: 81,
            ..endpoint.clone()
        };
        let (requests, receive) = mpsc::channel(1);
        let (reply, mut replies) = mpsc::channel(16);
        let task = tokio::spawn(run(
            scope,
            receive,
            reply,
            Arc::new(AtomicUsize::new(0)),
            |_, _| async {
                panic!("the transport must never dial");
            },
        ));
        for index in 0..CONNECTIONS {
            forward(&requests, open(&format!("wrong-{index}"), &wrong))
                .await
                .unwrap();
            assert!(!replies.recv().await.unwrap().error.is_empty());
        }
        forward(&requests, open("good", &endpoint)).await.unwrap();
        assert!(!replies.recv().await.unwrap().error.is_empty());
        task.abort();
        assert!(task.await.unwrap_err().is_cancelled());
    }

    #[test]
    fn byte_limit_is_shared_across_directions() {
        let shared = AtomicUsize::new(BYTES - 4);
        assert!(account(&shared, 2).is_ok());
        assert!(account(&shared, 2).is_ok());
        assert_eq!(
            account(&shared, 1).unwrap_err().kind,
            FailureKind::NetworkLimit
        );
    }
}
