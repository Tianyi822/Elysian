use super::*;
use axum::{Router, body::Body, extract::Request, http::StatusCode, response::IntoResponse};
use std::{
    io::Write,
    sync::atomic::{AtomicUsize, Ordering},
};

#[test]
fn normalization_and_dns_only_allow_pinned_public_targets() {
    for raw in [
        "",
        "/relative",
        "file:///etc/passwd",
        "http://user:secret@example.org",
        "http://example.org:",
        "http://example.org:0",
        "http://example.org:65536",
        "http://localhost",
        "http://metadata.google.internal",
        "http://127.0.0.1",
        "http://[::ffff:127.0.0.1]",
        "http://[64:ff9b::7f00:1]",
        "http://[fe80::1%25lo0]",
    ] {
        assert!(Target::parse(raw).is_err(), "{raw}");
    }
    let target = Target::parse("HTTP://DOCS.Example.org.:80/guide?q=1#intro").unwrap();
    assert_eq!(target.display, "http://docs.example.org:80/guide?q=1");
    assert_eq!(
        target.join("../next#section").unwrap().display,
        "http://docs.example.org:80/next"
    );
    assert_eq!(
        Target::parse("https://例子.中国#section").unwrap().display,
        "https://xn--fsqu00a.xn--fiqs8s"
    );
    assert_eq!(
        Target::parse("https://[2606:4700:4700::1111]")
            .unwrap()
            .display,
        "https://[2606:4700:4700::1111]"
    );
    let public = "8.8.8.8:80".parse().unwrap();
    assert_eq!(
        checked_address([public, "1.1.1.1:80".parse().unwrap()]).unwrap(),
        public
    );
    assert_eq!(
        checked_address([public; 33]).unwrap_err().code,
        "web-dns-failed"
    );
    for denied in [
        "10.0.0.1:80",
        "127.0.0.1:80",
        "169.254.169.254:80",
        "192.0.2.1:80",
        "[fc00::1]:80",
        "[::ffff:127.0.0.1]:80",
        "[fec0::1]:80",
    ] {
        assert_eq!(
            checked_address([public, denied.parse().unwrap()])
                .unwrap_err()
                .code,
            "web-address-denied"
        );
    }
}

#[test]
fn encodings_and_budget_preserve_frozen_projection() {
    let target = Target::parse("https://example.com").unwrap();
    let mut page = Page {
        url: target.display.clone(),
        final_url: target.display.clone(),
        status_code: 200,
        content_type: String::new(),
        title: String::new(),
        text: String::new(),
        links: Vec::new(),
        fetched_at: "2026-10-26T00:00:00Z".into(),
        truncated: false,
    };
    for (kind, bytes, expected) in [
        (
            "text/html; charset=GBK",
            b"<p>\xd6\xd0\xce\xc4</p>".as_slice(),
            "中文",
        ),
        (
            "text/html",
            b"<meta charset=gbk><p>\xd6\xd0\xce\xc4</p>",
            "中文",
        ),
        ("text/plain; charset=gbk", b"\xd6\xd0\xce\xc4", "中文"),
        ("application/json", b"\xef\xbb\xbf{}", "{}"),
        (
            "text/markdown",
            b"# Heading\r\n\n- item",
            "# Heading\n\n- item",
        ),
    ] {
        extract::extract(&mut page, &target, &kind.parse().unwrap(), bytes).unwrap();
        assert_eq!(page.text, expected);
    }
    for (kind, bytes, expected) in [
        ("text/plain", b"\xff\xff".as_slice(), "web-invalid-encoding"),
        (
            "text/plain; charset=unknown-encoding",
            b"abc",
            "web-invalid-encoding",
        ),
        ("application/json", b"{", "web-invalid-json"),
        ("application/pdf", b"%PDF", "web-unsupported-content"),
        ("text/html", b"<script>code()</script>", "web-empty-content"),
    ] {
        assert_eq!(
            extract::extract(&mut page, &target, &kind.parse().unwrap(), bytes)
                .unwrap_err()
                .code,
            expected
        );
    }
    page.text = "中<&".repeat(20000);
    page.links = (0..20)
        .map(|i| Link {
            url: format!("https://example.com/{i}?{}", "&".repeat(3800)),
            text: "文".repeat(170),
        })
        .collect();
    page.bound().unwrap();
    assert!(page.truncated && page.text.len() <= 32 << 10 && page.links.len() < 20);
    assert!(
        elysian_go_compat::escape_json_for_go(&serde_json::to_string(&page).unwrap()).len()
            <= RESULT_BYTES
    );
}

#[tokio::test]
async fn projects_html_after_checked_redirects_and_rejects_oversized_gzip() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let hits = std::sync::Arc::new(AtomicUsize::new(0));
    let counted = hits.clone();
    let router = Router::new().fallback(move |request: Request| {
        let counted = counted.clone();
        async move {
            counted.fetch_add(1, Ordering::Relaxed);
            assert_eq!(request.method(), "GET");
            assert_eq!(request.headers()[header::USER_AGENT], "Elysian-WebFetch/1.0");
            assert!(!request.headers().contains_key(header::AUTHORIZATION));
            assert!(!request.headers().contains_key(header::COOKIE));
            match request.uri().path() {
                "/start" => (StatusCode::FOUND, [(header::LOCATION, "/guide"), (header::SET_COOKIE, "probe=secret")]).into_response(),
                "/private" => (StatusCode::FOUND, [(header::LOCATION, "http://127.0.0.1/")]).into_response(),
                "/loop" => (StatusCode::FOUND, [(header::LOCATION, "/loop")]).into_response(),
                "/error" => (StatusCode::FORBIDDEN, "fixture-private-upstream-body").into_response(),
                "/compressed" => {
                    let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
                    encoder.write_all(&vec![b'x'; RESPONSE_BYTES + 1]).unwrap();
                    ([(header::CONTENT_ENCODING, "gzip"), (header::CONTENT_TYPE, "text/plain")], Body::from(encoder.finish().unwrap())).into_response()
                }
                _ => ([(header::CONTENT_TYPE, "text/html; charset=utf-8")], r#"<html><head><title>中文 &amp; 文档</title></head><body><nav>导航</nav><article>忽略文章</article><main><h1>安装指南</h1><p>你好 <strong>世界</strong>。</p><ul><li>第一步</li><li>第二步</li></ul><pre>    code</pre><script>忽略脚本</script><div hidden>隐藏</div><a href="../next#section">下一页</a><a href="/next">重复链接</a><a href="javascript:alert(1)">脚本链接</a></main></body></html>"#).into_response(),
            }
        }
    });
    let task = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    let base = format!("http://docs.example.org:{}", address.port());
    let route = |path| Target::parse(&format!("{base}{path}")).unwrap();
    let send = |target| super::send(target, Some(address));
    let page = fetch_with(route("/start"), send).await.unwrap();
    assert_eq!(page.url, format!("{base}/start"));
    assert_eq!(page.final_url, format!("{base}/guide"));
    assert_eq!(page.title, "中文 & 文档");
    assert!(
        page.text
            .contains("安装指南\n你好 世界。\n- 第一步\n- 第二步\n    code")
    );
    assert!(
        !page.text.contains("隐藏") && !page.text.contains("忽略") && !page.text.contains("导航")
    );
    assert_eq!(page.links.len(), 1);
    assert_eq!(page.links[0].url, format!("{base}/next"));
    assert_eq!(page.links[0].text, "下一页");
    assert_eq!(hits.load(Ordering::Relaxed), 2);
    for (path, code, count) in [
        ("/private", "web-address-denied", 1),
        ("/loop", "web-redirect-limit", 6),
        ("/compressed", "web-response-too-large", 1),
        ("/error", "web-http-error", 1),
    ] {
        let before = hits.load(Ordering::Relaxed);
        let error = fetch_with(route(path), send)
            .await
            .err()
            .expect("request must fail");
        assert_eq!(error.code, code);
        assert!(!error.message.contains("fixture-private-upstream-body"));
        assert_eq!(hits.load(Ordering::Relaxed) - before, count);
    }
    task.abort();
}
