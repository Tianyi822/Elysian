use super::*;
use axum::{
    body::{Bytes, to_bytes},
    http::Method,
    middleware::{Next, from_fn},
};
use futures_util::{StreamExt, stream};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::TcpStream,
    sync::Notify,
    task::JoinHandle,
};

struct Servers {
    front: SocketAddr,
    back: SocketAddr,
    stop: CancellationToken,
    front_task: JoinHandle<io::Result<()>>,
    back_task: JoinHandle<io::Result<()>>,
    gateway: Gateway,
}

impl Servers {
    async fn start(router: Router) -> Self {
        let back = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let front = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let stop = CancellationToken::new();
        let front_addr = front.local_addr().unwrap();
        let back_addr = back.local_addr().unwrap();
        let mut gateway = Gateway::new(front_addr.port(), back_addr, stop.clone()).unwrap();
        gateway.security_timeout = Duration::from_millis(250);
        let private = gateway.clone();
        let router = router.layer(from_fn(move |mut req: Request, next: Next| {
            private.accept_private(&mut req);
            next.run(req)
        }));
        Self {
            front: front_addr,
            back: back_addr,
            front_task: tokio::spawn(serve(front, gateway.public(), stop.clone())),
            back_task: tokio::spawn(serve(back, router, stop.clone())),
            stop,
            gateway,
        }
    }

    async fn finish(self) {
        self.stop.cancel();
        timeout(Duration::from_secs(2), async {
            self.front_task.await.unwrap().unwrap();
            self.back_task.await.unwrap().unwrap();
            self.gateway.finish().await;
        })
        .await
        .unwrap();
    }
}

async fn read_headers(connection: &mut BufReader<TcpStream>) -> String {
    timeout(Duration::from_secs(2), async {
        let mut headers = String::new();
        loop {
            let start = headers.len();
            assert_ne!(connection.read_line(&mut headers).await.unwrap(), 0);
            if &headers[start..] == "\r\n" {
                break headers;
            }
        }
    })
    .await
    .unwrap()
}

#[tokio::test]
async fn proxy_preserves_upload_and_only_marks_the_real_peer_as_trusted() {
    let router = Router::new().fallback(|request: Request| async move {
        let Some(peer) = request.extensions().get::<TrustedPeer>().copied() else {
            return StatusCode::FORBIDDEN.into_response();
        };
        assert_eq!(request.method(), Method::POST);
        assert_eq!(
            request.uri().path_and_query().unwrap().as_str(),
            "/upload?name=a%2Fb"
        );
        assert_eq!(
            request.headers()[header::HOST],
            format!("192.0.2.20:{}", peer.frontend_port)
        );
        assert_eq!(
            request.headers()[header::ORIGIN],
            format!("http://192.0.2.20:{}", peer.frontend_port)
        );
        assert_eq!(request.headers()[header::COOKIE], "elysian_session=fixture");
        for name in [TOKEN, PEER, "forwarded", "x-forwarded-for", "x-hop"] {
            assert!(!request.headers().contains_key(name));
        }
        let body = to_bytes(request.into_body(), 32).await.unwrap();
        assert_eq!(body.as_ref(), b"test\0\xff");
        peer.addr.to_string().into_response()
    });
    let servers = Servers::start(router).await;
    let mut connection = TcpStream::connect(servers.front).await.unwrap();
    let original_peer = connection.local_addr().unwrap();
    let host = format!("192.0.2.20:{}", servers.front.port());
    connection
        .write_all(format!(
            "POST /upload?name=a%2Fb HTTP/1.1\r\nHost: {host}\r\nOrigin: http://{host}\r\nCookie: elysian_session=fixture\r\nConnection: close, X-Hop\r\nX-Hop: removed\r\nX-Elysian-Gateway-Token: forged\r\nX-Elysian-Gateway-Peer: 192.0.2.30:1\r\nForwarded: for=192.0.2.30\r\nX-Forwarded-For: 192.0.2.30\r\nTransfer-Encoding: chunked\r\n\r\n"
        ).as_bytes())
        .await
        .unwrap();
    connection
        .write_all(b"2\r\nte\r\n4\r\nst\0\xff\r\n0\r\n\r\n")
        .await
        .unwrap();
    let mut connection = BufReader::new(connection);
    assert!(
        read_headers(&mut connection)
            .await
            .starts_with("HTTP/1.1 200 ")
    );
    let mut response = String::new();
    timeout(
        Duration::from_secs(2),
        connection.read_to_string(&mut response),
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(response, original_peer.to_string());

    let mut private = BufReader::new(TcpStream::connect(servers.back).await.unwrap());
    private.get_mut().write_all(format!(
        "POST /upload HTTP/1.1\r\nHost: {host}\r\nX-Elysian-Gateway-Token: forged\r\nX-Elysian-Gateway-Peer: {original_peer}\r\nContent-Length: 0\r\n\r\n"
    ).as_bytes()).await.unwrap();
    assert!(
        read_headers(&mut private)
            .await
            .starts_with("HTTP/1.1 403 ")
    );
    servers.finish().await;
}

#[tokio::test]
async fn proxy_flushes_sse_and_cancels_a_stalled_security_response() {
    struct BodyDropped(std::sync::Arc<Notify>);
    impl Drop for BodyDropped {
        fn drop(&mut self) {
            self.0.notify_one();
        }
    }
    let dropped = std::sync::Arc::new(Notify::new());
    let drop_signal = dropped.clone();
    let router = Router::new().fallback(move |request: Request| {
        let drop_signal = drop_signal.clone();
        async move {
            let security = request.uri().path().starts_with("/api/security");
            let first = if security {
                "partial-security-body"
            } else {
                "data: ready\n\n"
            };
            let drop_body = security.then(|| BodyDropped(drop_signal));
            let body = stream::iter([Ok::<_, io::Error>(Bytes::from_static(first.as_bytes()))])
                .chain(stream::once(async move {
                    let _drop_body = drop_body;
                    std::future::pending().await
                }));
            let content_type = if security {
                "application/json"
            } else {
                "text/event-stream"
            };
            (
                [(header::CONTENT_TYPE, content_type)],
                Body::from_stream(body),
            )
        }
    });
    let servers = Servers::start(router).await;
    let request = |path| {
        format!(
            "GET {path} HTTP/1.1\r\nHost: {}\r\nConnection: close\r\n\r\n",
            servers.front
        )
    };
    let mut sse = BufReader::new(TcpStream::connect(servers.front).await.unwrap());
    sse.get_mut()
        .write_all(request("/api/events").as_bytes())
        .await
        .unwrap();
    let headers = read_headers(&mut sse).await;
    assert!(headers.starts_with("HTTP/1.1 200 "));
    assert!(headers.contains("content-type: text/event-stream"));
    timeout(Duration::from_secs(2), async {
        let mut size = String::new();
        sse.read_line(&mut size).await.unwrap();
        assert_eq!(usize::from_str_radix(size.trim(), 16).unwrap(), 13);
        let mut frame = [0; 15];
        sse.read_exact(&mut frame).await.unwrap();
        assert_eq!(&frame, b"data: ready\n\n\r\n");
    })
    .await
    .unwrap();
    drop(sse);

    let mut security = BufReader::new(TcpStream::connect(servers.front).await.unwrap());
    security
        .get_mut()
        .write_all(request("/api/security/firewall/").as_bytes())
        .await
        .unwrap();
    assert!(
        read_headers(&mut security)
            .await
            .starts_with("HTTP/1.1 503 ")
    );
    let mut body = String::new();
    timeout(Duration::from_secs(2), security.read_to_string(&mut body))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(body, SECURITY_TIMEOUT_BODY);
    timeout(Duration::from_secs(2), dropped.notified())
        .await
        .unwrap();
    servers.finish().await;
}

#[tokio::test]
async fn proxy_tunnels_upgrade_bytes_and_closes_the_tunnel_at_shutdown() {
    let router = Router::new().fallback(|mut request: Request| async move {
        assert!(request.extensions().get::<TrustedPeer>().is_some());
        assert_eq!(upgrade_protocol(request.headers()).unwrap(), "websocket");
        let upgrade = upgrade::on(&mut request);
        tokio::spawn(async move {
            let mut stream = TokioIo::new(upgrade.await.unwrap());
            let mut bytes = [0; 4];
            stream.read_exact(&mut bytes).await.unwrap();
            stream.write_all(&bytes).await.unwrap();
            assert_eq!(stream.read(&mut bytes).await.unwrap(), 0);
        });
        (
            StatusCode::SWITCHING_PROTOCOLS,
            [
                (header::CONNECTION, "Upgrade"),
                (header::UPGRADE, "websocket"),
            ],
        )
    });
    let servers = Servers::start(router).await;
    let mut client = BufReader::new(TcpStream::connect(servers.front).await.unwrap());
    client.get_mut().write_all(format!(
        "GET /ws HTTP/1.1\r\nHost: {}\r\nConnection: keep-alive, Upgrade\r\nUpgrade: websocket\r\n\r\n",
        servers.front,
    ).as_bytes()).await.unwrap();
    let headers = read_headers(&mut client).await;
    assert!(headers.starts_with("HTTP/1.1 101 "));
    assert!(headers.contains("upgrade: websocket"));
    client.get_mut().write_all(b"ab\0\xff").await.unwrap();
    let mut bytes = [0; 4];
    timeout(Duration::from_secs(2), client.read_exact(&mut bytes))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(&bytes, b"ab\0\xff");
    servers.finish().await;
    assert_eq!(
        timeout(Duration::from_secs(2), client.read(&mut bytes))
            .await
            .unwrap()
            .unwrap(),
        0
    );
}

#[test]
fn public_host_requires_ip_or_localhost_on_the_configured_port() {
    for host in [
        "127.0.0.1:48100",
        "192.0.2.20:48100",
        "[2001:db8::1]:48100",
        "localhost:48100",
    ] {
        assert!(panel_ip_host(host, 48100), "{host}");
    }
    for host in [
        "evil.example:48100",
        "127.0.0.1:48101",
        "127.0.0.1:48100@evil.example",
        "127.0.0.1:48100/path",
        "localhost:048100",
    ] {
        assert!(!panel_ip_host(host, 48100), "{host}");
    }
    assert!(panel_ip_host("localhost", 80));
    assert!(!panel_ip_host("localhost:65536", 80));
}
