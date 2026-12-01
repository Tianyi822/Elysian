use super::{Supervisor, Tunnel};
use crate::{
    Result,
    protocol::{CHUNK_BYTES, Frame},
    protocol_error,
};
use http_body_util::{BodyExt, Full, combinators::BoxBody};
use hyper::{
    Method, Request, Response, StatusCode,
    body::{Bytes, Incoming},
    header::{CONNECTION, HOST, PROXY_AUTHORIZATION, UPGRADE},
    service::service_fn,
};
use hyper_util::rt::{TokioIo, TokioTimer};
use std::{convert::Infallible, sync::Arc, time::Duration};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt, DuplexStream},
    net::TcpListener,
    sync::{mpsc, oneshot},
    task::JoinSet,
};

type Body = BoxBody<Bytes, hyper::Error>;

pub(super) async fn listen(shared: Arc<Supervisor>, listener: TcpListener) {
    let mut connections = JoinSet::new();
    loop {
        tokio::select! {
            _ = shared.stop.cancelled() => break,
            Some(_) = connections.join_next(), if !connections.is_empty() => {}
            result = listener.accept() => {
                let Ok((socket, _)) = result else { break; };
                let state = shared.clone();
                connections.spawn(async move {
                    let service = service_fn(move |request| handle(state.clone(), request));
                    let _ = hyper::server::conn::http1::Builder::new()
                        .timer(TokioTimer::new()).header_read_timeout(Duration::from_secs(10))
                        .max_buf_size(32 << 10)
                        .serve_connection(TokioIo::new(socket), service).with_upgrades().await;
                });
            }
        }
    }
    connections.shutdown().await;
}

fn response(status: StatusCode, message: &str) -> Response<Body> {
    let mut response = Response::new(
        Full::new(Bytes::copy_from_slice(message.as_bytes()))
            .map_err(|never| match never {})
            .boxed(),
    );
    *response.status_mut() = status;
    response
        .headers_mut()
        .insert(CONNECTION, "close".parse().unwrap());
    response
}

async fn handle(
    shared: Arc<Supervisor>,
    mut request: Request<Incoming>,
) -> std::result::Result<Response<Body>, Infallible> {
    let connect = request.method() == Method::CONNECT;
    let uri = request.uri();
    let Some(authority) = uri.authority() else {
        return Ok(response(StatusCode::FORBIDDEN, "目标无效\n"));
    };
    let host = authority
        .host()
        .trim_start_matches('[')
        .trim_end_matches(']')
        .to_lowercase();
    let authority_text = authority.as_str().to_owned();
    let explicit_port = authority_text
        .rsplit_once(':')
        .filter(|(_, tail)| !tail.contains(']'))
        .map(|(_, port)| port.parse::<i64>());
    let port = match explicit_port {
        Some(Ok(port)) => port,
        Some(Err(_)) => return Ok(response(StatusCode::FORBIDDEN, "目标无效\n")),
        None if connect => return Ok(response(StatusCode::FORBIDDEN, "目标无效\n")),
        None => 80,
    };
    if authority.as_str().contains('@')
        || host.is_empty()
        || (connect && !(1..=65535).contains(&port))
        || (!connect && uri.scheme_str() != Some("http"))
    {
        return Ok(response(StatusCode::FORBIDDEN, "目标无效\n"));
    }
    if !connect
        && request
            .headers()
            .get(UPGRADE)
            .is_some_and(|value| !value.is_empty())
    {
        return Ok(response(StatusCode::FORBIDDEN, "代理不支持升级\n"));
    }
    let scheme = if connect { "https" } else { "http" };
    let opened = shared.open_tunnel(scheme, &host, port).await;
    let Ok((id, mut stream)) = opened else {
        return Ok(response(StatusCode::FORBIDDEN, ""));
    };
    if connect {
        let upgrade = hyper::upgrade::on(&mut request);
        let state = shared.clone();
        shared.spawn_tunnel_task(async move {
            if let Ok(connection) = upgrade.await {
                let mut connection = TokioIo::new(connection);
                tokio::select! {
                    _ = state.stop.cancelled() => {},
                    _ = tokio::time::timeout(Duration::from_secs(60), tokio::io::copy_bidirectional(&mut connection, &mut stream)) => {},
                }
            }
            state.close_tunnel(&id).await;
        }).await;
        return Ok(Response::new(
            Full::new(Bytes::new())
                .map_err(|never| match never {})
                .boxed(),
        ));
    }
    request.headers_mut().remove(PROXY_AUTHORIZATION);
    request.headers_mut().remove("proxy-connection");
    request
        .headers_mut()
        .insert(HOST, authority_text.parse().unwrap());
    request
        .headers_mut()
        .insert(CONNECTION, "close".parse().unwrap());
    *request.uri_mut() = request
        .uri()
        .path_and_query()
        .map_or("/", |part| part.as_str())
        .parse()
        .unwrap();
    let connection = hyper::client::conn::http1::handshake(TokioIo::new(stream)).await;
    let Ok((mut sender, driver)) = connection else {
        shared.close_tunnel(&id).await;
        return Ok(response(StatusCode::BAD_GATEWAY, "代理不可用\n"));
    };
    let state = shared.clone();
    shared
        .spawn_tunnel_task(async move {
            tokio::select! {
                _ = state.stop.cancelled() => {},
                _ = driver => {},
            }
            state.close_tunnel(&id).await;
        })
        .await;
    let result = tokio::select! {
        _ = shared.stop.cancelled() => Err(()),
        result = sender.send_request(request) => result.map_err(|_| ()),
    };
    Ok(match result {
        Ok(response) => response.map(BodyExt::boxed),
        Err(()) => response(StatusCode::BAD_GATEWAY, "代理不可用\n"),
    })
}

impl Supervisor {
    async fn spawn_tunnel_task(
        &self,
        task: impl std::future::Future<Output = ()> + Send + 'static,
    ) {
        let mut tasks = self.tunnel_tasks.lock().await;
        while tasks.try_join_next().is_some() {}
        tasks.spawn(task);
    }

    async fn open_tunnel(
        self: &Arc<Self>,
        scheme: &str,
        host: &str,
        port: i64,
    ) -> Result<(String, DuplexStream)> {
        let mut random = [0u8; 16];
        getrandom::fill(&mut random).map_err(|_| protocol_error())?;
        let id = format!(
            "proxy-{}",
            random
                .iter()
                .map(|byte| format!("{byte:02x}"))
                .collect::<String>()
        );
        let (opened_tx, opened_rx) = oneshot::channel();
        let (data_tx, mut data_rx) = mpsc::channel::<(Vec<u8>, oneshot::Sender<()>)>(1);
        let stop = self.stop.child_token();
        {
            let mut tunnels = self.tunnels.lock().unwrap();
            if tunnels.len() >= 4 {
                return Err(protocol_error());
            }
            tunnels.insert(
                id.clone(),
                Tunnel {
                    opened: Some(opened_tx),
                    data: data_tx,
                    stop: stop.clone(),
                },
            );
        }
        let mut pending = PendingTunnel {
            state: self.clone(),
            id: Some(id.clone()),
        };
        let mut frame = Frame::new("proxy-open");
        frame.id = id.clone();
        frame.scheme = scheme.into();
        frame.host = host.into();
        frame.port = port;
        let opened = async {
            self.send(frame).await?;
            let reply = opened_rx.await.map_err(|_| protocol_error())?;
            if !reply.error.is_empty() {
                return Err(protocol_error());
            }
            Ok(())
        };
        let success = tokio::select! {
            _ = stop.cancelled() => false,
            result = tokio::time::timeout(Duration::from_secs(10), opened) => matches!(result, Ok(Ok(()))),
        };
        if !success {
            self.close_tunnel(&id).await;
            return Err(protocol_error());
        }
        let (stream, remote) = tokio::io::duplex(64 << 10);
        let state = self.clone();
        let tunnel_id = id.clone();
        self.spawn_tunnel_task(async move {
            let (mut reader, mut writer) = tokio::io::split(remote);
            let outgoing = async {
                let deadline = tokio::time::Instant::now() + Duration::from_secs(60);
                let mut buffer = [0u8; CHUNK_BYTES];
                loop {
                    let count =
                        tokio::time::timeout_at(deadline, reader.read(&mut buffer)).await??;
                    if count == 0 {
                        break;
                    }
                    state
                        .send(Frame::chunk("proxy-data", &tunnel_id, &buffer[..count]))
                        .await?;
                }
                Ok::<_, crate::Error>(())
            };
            let incoming = async {
                while let Some((bytes, ack)) = data_rx.recv().await {
                    tokio::time::timeout(Duration::from_secs(10), writer.write_all(&bytes))
                        .await??;
                    let _ = ack.send(());
                }
                Ok::<_, crate::Error>(())
            };
            tokio::select! {
                _ = stop.cancelled() => {},
                _ = outgoing => {},
                _ = incoming => {},
            }
            state.close_tunnel(&tunnel_id).await;
            let mut frame = Frame::new("proxy-close");
            frame.id = tunnel_id;
            let _ = state.send(frame).await;
        })
        .await;
        pending.id = None;
        Ok((id, stream))
    }
}

// Dropping an HTTP request while its approval is pending must release its slot.
struct PendingTunnel {
    state: Arc<Supervisor>,
    id: Option<String>,
}
impl Drop for PendingTunnel {
    fn drop(&mut self) {
        if let Some(id) = &self.id
            && let Some(tunnel) = self.state.tunnels.lock().unwrap().remove(id)
        {
            tunnel.stop.cancel();
        }
    }
}
