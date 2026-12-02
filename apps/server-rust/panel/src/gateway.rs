use axum::{
    Router,
    body::Body,
    extract::{ConnectInfo, Request, State},
    http::{
        HeaderMap, HeaderName, HeaderValue, Method, StatusCode, Uri, Version, header,
        uri::Authority,
    },
    response::{IntoResponse, Response},
};
use http_body_util::BodyExt;
use hyper::{server::conn::http1, service::service_fn, upgrade};
use hyper_util::{
    client::legacy::{Client, connect::HttpConnector},
    rt::{TokioExecutor, TokioIo, TokioTimer},
};
use socket2::{Domain, Protocol, Socket, Type};
use std::{
    convert::Infallible,
    io,
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};
use subtle::ConstantTimeEq;
use tokio::{net::TcpListener, task::JoinSet, time::timeout};
use tokio_util::{sync::CancellationToken, task::TaskTracker};
use tower::ServiceExt;

#[cfg(test)]
mod tests;
mod write_timeout;

use write_timeout::WriteTimeout;

const TOKEN: &str = "x-elysian-gateway-token";
const PEER: &str = "x-elysian-gateway-peer";
const HEADER_TIMEOUT: Duration = Duration::from_secs(255);
const DOCKER_STREAM_WRITE_TIMEOUT: Duration = Duration::from_secs(30);
const SECURITY_TIMEOUT: Duration = Duration::from_secs(65);
const SECURITY_TIMEOUT_BODY: &str = r#"{"error":"安全请求超时，操作结果尚未确认，请重新读取状态"}"#;

#[derive(Clone, Copy)]
pub(crate) struct TrustedPeer {
    pub addr: SocketAddr,
    pub frontend_port: u16,
}

#[derive(Clone)]
pub(crate) struct Gateway {
    token: HeaderValue,
    frontend_port: u16,
    backend: Authority,
    client: Client<HttpConnector, Body>,
    security_timeout: Duration,
    stop: CancellationToken,
    tunnels: TaskTracker,
}

impl Gateway {
    pub(crate) fn new(
        frontend_port: u16,
        backend: SocketAddr,
        stop: CancellationToken,
    ) -> io::Result<Self> {
        let mut token = [0_u8; 32];
        getrandom::fill(&mut token).map_err(|error| io::Error::other(error.to_string()))?;
        let mut token: HeaderValue = format!(
            "{:032x}{:032x}",
            u128::from_be_bytes(token[..16].try_into().unwrap()),
            u128::from_be_bytes(token[16..].try_into().unwrap())
        )
        .parse()
        .unwrap();
        token.set_sensitive(true);
        let mut connector = HttpConnector::new();
        connector.set_connect_timeout(Some(Duration::from_secs(30)));
        let client = Client::builder(TokioExecutor::new())
            .pool_timer(TokioTimer::new())
            .pool_idle_timeout(Duration::from_secs(90))
            .pool_max_idle_per_host(2)
            .retry_canceled_requests(false)
            .set_host(false)
            .build(connector);
        Ok(Self {
            token,
            frontend_port,
            backend: backend.to_string().parse().unwrap(),
            client,
            security_timeout: SECURITY_TIMEOUT,
            stop,
            tunnels: TaskTracker::new(),
        })
    }

    pub(crate) fn public(&self) -> Router {
        Router::new()
            .fallback(Self::forward)
            .with_state(self.clone())
    }

    pub(crate) fn accept_private(&self, request: &mut Request) {
        let headers = request.headers();
        let trusted = request
            .extensions()
            .get::<ConnectInfo<SocketAddr>>()
            .filter(|addr| addr.0.ip().to_canonical().is_loopback())
            .and_then(|_| headers.get(TOKEN))
            .filter(|token| bool::from(token.as_bytes().ct_eq(self.token.as_bytes())))
            .and_then(|_| headers.get(PEER)?.to_str().ok()?.parse().ok())
            .map(|addr| TrustedPeer {
                addr,
                frontend_port: self.frontend_port,
            });
        if let Some(trusted) = trusted {
            request.extensions_mut().insert(trusted);
        }
        strip_source_headers(request.headers_mut());
    }

    pub(crate) async fn finish(&self) {
        self.tunnels.close();
        self.tunnels.wait().await;
    }

    async fn forward(State(gateway): State<Self>, mut request: Request) -> Response {
        let host_value = request.headers().get(header::HOST).cloned();
        let Some(host_value) = host_value.filter(|value| {
            value
                .to_str()
                .is_ok_and(|host| panel_ip_host(host, gateway.frontend_port))
        }) else {
            return (
                StatusCode::FORBIDDEN,
                axum::Json(serde_json::json!({"error":"面板仅允许通过 IP 地址或本机地址访问"})),
            )
                .into_response();
        };
        let Some(peer) = request.extensions().get::<ConnectInfo<SocketAddr>>() else {
            return StatusCode::BAD_GATEWAY.into_response();
        };
        let peer = SocketAddr::new(peer.0.ip().to_canonical(), peer.0.port());
        let uri = request.uri();
        let path_and_query = uri
            .path_and_query()
            .cloned()
            .unwrap_or_else(|| "/".parse().unwrap());
        let path = percent_encoding::percent_decode_str(uri.path()).decode_utf8_lossy();
        let bounded = path == "/api/security" || path.starts_with("/api/security/");
        *request.uri_mut() = Uri::builder()
            .scheme("http")
            .authority(gateway.backend.clone())
            .path_and_query(path_and_query)
            .build()
            .unwrap();
        let requested_upgrade = upgrade_protocol(request.headers());
        let downstream = requested_upgrade
            .as_ref()
            .map(|_| upgrade::on(&mut request));
        let headers = request.headers_mut();
        strip_hop_headers(headers);
        strip_source_headers(headers);
        headers.insert(header::HOST, host_value);
        headers.insert(TOKEN, gateway.token.clone());
        headers.insert(PEER, HeaderValue::from_str(&peer.to_string()).unwrap());
        if let Some(protocol) = &requested_upgrade {
            headers.insert(header::CONNECTION, HeaderValue::from_static("Upgrade"));
            headers.insert(header::UPGRADE, protocol.clone());
        }
        *request.version_mut() = Version::HTTP_11;

        let response = gateway.client.request(request);
        if bounded {
            return match timeout(gateway.security_timeout, async {
                let response = response.await.map_err(|_| ())?;
                let (parts, body) = response.into_parts();
                let body = body.collect().await.map_err(|_| ())?;
                let mut response = Response::from_parts(parts, Body::from(body.to_bytes()));
                strip_hop_headers(response.headers_mut());
                Ok(response)
            })
            .await
            {
                Ok(Ok(response)) => response,
                Ok(Err(())) => StatusCode::BAD_GATEWAY.into_response(),
                Err(_) => (StatusCode::SERVICE_UNAVAILABLE, SECURITY_TIMEOUT_BODY).into_response(),
            };
        }
        let Ok(mut response) = response.await else {
            return StatusCode::BAD_GATEWAY.into_response();
        };
        let upgraded = if response.status() == StatusCode::SWITCHING_PROTOCOLS {
            match (
                requested_upgrade,
                downstream,
                upgrade_protocol(response.headers()),
            ) {
                (Some(requested), Some(downstream), Some(actual))
                    if requested.as_bytes().eq_ignore_ascii_case(actual.as_bytes()) =>
                {
                    let upstream = upgrade::on(&mut response);
                    let stop = gateway.stop;
                    gateway.tunnels.spawn(async move {
                        tokio::select! {
                            _ = stop.cancelled() => {}
                            _ = async {
                                if let Ok((downstream, upstream)) = tokio::try_join!(downstream, upstream) {
                                    let _ = tokio::io::copy_bidirectional(
                                        &mut TokioIo::new(downstream),
                                        &mut TokioIo::new(upstream),
                                    ).await;
                                }
                            } => {}
                        }
                    });
                    Some(actual)
                }
                _ => return StatusCode::BAD_GATEWAY.into_response(),
            }
        } else {
            None
        };
        strip_hop_headers(response.headers_mut());
        if let Some(protocol) = upgraded {
            response
                .headers_mut()
                .insert(header::CONNECTION, HeaderValue::from_static("Upgrade"));
            response.headers_mut().insert(header::UPGRADE, protocol);
        }
        response.map(Body::new)
    }
}

pub(crate) async fn serve(
    listener: TcpListener,
    router: Router,
    stop: CancellationToken,
) -> io::Result<()> {
    let mut connections = JoinSet::new();
    loop {
        tokio::select! {
            biased;
            _ = stop.cancelled() => break,
            _ = connections.join_next(), if !connections.is_empty() => {}
            accepted = listener.accept() => {
                let (stream, peer) = accepted?;
                let router = router.clone();
                let stop = stop.clone();
                connections.spawn(async move {
                    let limit_write = Arc::new(AtomicBool::new(false));
                    let stream = WriteTimeout::new(stream, limit_write.clone(), DOCKER_STREAM_WRITE_TIMEOUT);
                    let connection = http1::Builder::new()
                        .timer(TokioTimer::new())
                        .header_read_timeout(HEADER_TIMEOUT)
                        .serve_connection(TokioIo::new(stream), service_fn(move |request| {
                            let router = router.clone();
                            let limit_write = limit_write.clone();
                            async move {
                                let mut request = request.map(Body::new);
                                let docker_stream = matches!(
                                    (request.method(), request.uri().path().trim_end_matches('/')),
                                    (&Method::GET, "/api/docker/events")
                                        | (&Method::POST, "/api/docker/images/pull/stream")
                                );
                                if let Some(authority) = request.uri().authority() {
                                    // HTTP/1 absolute-form uses the target authority as Host.
                                    let host = HeaderValue::from_str(authority.as_str()).unwrap();
                                    request.headers_mut().insert(header::HOST, host);
                                }
                                request.extensions_mut().insert(ConnectInfo(peer));
                                let response = router.oneshot(request).await.unwrap();
                                limit_write.store(docker_stream && response.status().is_success(), Ordering::Relaxed);
                                Ok::<_, Infallible>(response)
                            }
                        }))
                        .with_upgrades();
                    tokio::pin!(connection);
                    tokio::select! {
                        _ = &mut connection => {}
                        _ = stop.cancelled() => {
                            connection.as_mut().graceful_shutdown();
                            let _ = connection.await;
                        }
                    }
                });
            }
        }
    }
    drop(listener);
    while connections.join_next().await.is_some() {}
    Ok(())
}

pub(crate) fn panel_ip_host(host: &str, port: u16) -> bool {
    let Ok(authority) = host.parse::<Authority>() else {
        return false;
    };
    if host.contains('@') {
        return false;
    }
    let hostname = authority.host();
    let correct_port = match host.strip_prefix(hostname) {
        Some("") => port == 80,
        Some(suffix) => suffix
            .strip_prefix(':')
            .is_some_and(|value| value == port.to_string()),
        None => false,
    };
    correct_port
        && (hostname == "localhost" || hostname.trim_matches(['[', ']']).parse::<IpAddr>().is_ok())
}

pub(crate) fn strip_source_headers(headers: &mut HeaderMap) {
    for name in [
        TOKEN,
        PEER,
        "x-forwarded-for",
        "x-forwarded-host",
        "x-forwarded-proto",
        "forwarded",
    ] {
        headers.remove(name);
    }
}

fn connection_tokens(headers: &HeaderMap) -> impl Iterator<Item = &str> {
    headers
        .get_all(header::CONNECTION)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(',').map(str::trim))
}

fn upgrade_protocol(headers: &HeaderMap) -> Option<HeaderValue> {
    connection_tokens(headers)
        .any(|token| token.eq_ignore_ascii_case("upgrade"))
        .then(|| headers.get(header::UPGRADE).cloned())
        .flatten()
}

fn strip_hop_headers(headers: &mut HeaderMap) {
    let named: Vec<_> = connection_tokens(headers)
        .filter_map(|name| HeaderName::from_bytes(name.as_bytes()).ok())
        .collect();
    for name in named {
        headers.remove(name);
    }
    for name in [
        "connection",
        "proxy-connection",
        "keep-alive",
        "proxy-authenticate",
        "proxy-authorization",
        "te",
        "trailer",
        "transfer-encoding",
        "upgrade",
    ] {
        headers.remove(name);
    }
}

pub(crate) async fn bind_public(port: u16) -> io::Result<TcpListener> {
    match bind_dual_stack(port) {
        Err(error)
            if matches!(
                error.raw_os_error().map(nix::errno::Errno::from_raw),
                Some(nix::errno::Errno::EAFNOSUPPORT | nix::errno::Errno::EADDRNOTAVAIL)
            ) =>
        {
            TcpListener::bind((Ipv4Addr::UNSPECIFIED, port)).await
        }
        result => result,
    }
}

fn bind_dual_stack(port: u16) -> io::Result<TcpListener> {
    let socket = Socket::new(Domain::IPV6, Type::STREAM, Some(Protocol::TCP))?;
    socket.set_only_v6(false)?;
    socket.set_reuse_address(true)?;
    socket.bind(&SocketAddr::from((Ipv6Addr::UNSPECIFIED, port)).into())?;
    socket.listen(1024)?;
    socket.set_nonblocking(true)?;
    TcpListener::from_std(socket.into())
}
