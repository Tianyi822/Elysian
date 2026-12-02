use super::{Result, Service, query, registry};
use reqwest::{RequestBuilder, StatusCode, Url, header};
use serde::Serialize;
use serde_json::Value;
use std::{error::Error as _, io, sync::LazyLock, time::Duration};
use tokio::time::{Instant, timeout_at};

const LIMIT: Duration = Duration::from_secs(10);
const SAMPLE: usize = 1024 * 1024;
const MANIFEST_LIMIT: usize = 512 * 1024;
const TOKEN_LIMIT: usize = 16 * 1024;
const MANIFEST: &str = "/v2/library/alpine/manifests/";
const ACCEPT: &str = concat!(
    "application/vnd.docker.distribution.manifest.v2+json, ",
    "application/vnd.oci.image.manifest.v1+json"
);
const NO_LAYER: &str = "镜像清单没有可下载层";
const TOKEN_FAILED: &str = "无法取得镜像源访问令牌";
const REQUEST_FAILED: &str = "镜像源测速请求失败";
const TIMED_OUT: &str = "测速超时：10 秒内未完成 1 MiB 样本";

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Probe {
    ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    elapsed_ms: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    bytes: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    reason: Option<String>,
}

impl Probe {
    fn failed(reason: impl Into<String>) -> Self {
        Self {
            ok: false,
            elapsed_ms: None,
            bytes: None,
            reason: Some(reason.into()),
        }
    }
}

impl Service {
    pub(crate) async fn check_registry_host(&self, host: &str) -> Result<()> {
        registry::validate(host).await.map(|_| ())
    }

    pub(crate) async fn probe_registry(&self, source: &str) -> Result<Probe> {
        let deadline = Instant::now() + LIMIT;
        let target = registry::validate(source).await?;
        let result = probe(&target, deadline).await;
        Ok(result.unwrap_or_else(Probe::failed))
    }
}

type ProbeResult<T> = std::result::Result<T, String>;

async fn probe(target: &registry::Target, deadline: Instant) -> ProbeResult<Probe> {
    let client = timeout_at(deadline, registry::client(Some(target), LIMIT))
        .await
        .map_err(|_| TIMED_OUT)?
        .map_err(|_| REQUEST_FAILED)?;
    let origin = format!("https://{}", target.authority);
    let manifest = |reference: &str, token: Option<&str>| {
        let request = client
            .get(format!("{origin}{MANIFEST}{reference}"))
            .header(header::ACCEPT, ACCEPT);
        document(authorize(request, token), MANIFEST_LIMIT, deadline)
    };

    let mut token = None;
    let mut reply = manifest("latest", None).await?;
    if reply.status == StatusCode::UNAUTHORIZED {
        token = Some(
            timeout_at(deadline, token_for(&reply.headers, deadline))
                .await
                .ok()
                .flatten()
                .ok_or(TOKEN_FAILED)?,
        );
        reply = manifest("latest", token.as_deref()).await?;
    }
    let mut entry = manifest_entry(reply)?;
    if let Entry::Child(digest) = entry {
        let child = manifest(&digest, token.as_deref()).await?;
        if child.status != StatusCode::OK {
            return Err(manifest_failed(child.status));
        }
        entry = registry::json(&child.body)
            .as_ref()
            .and_then(|body| first_digest(body, "layers"))
            .map_or(Entry::Missing, |value| Entry::Layer(value.into()));
    }
    let Entry::Layer(digest) = entry else {
        return Err(NO_LAYER.into());
    };

    let request = client
        .get(format!("{origin}/v2/library/alpine/blobs/{digest}"))
        .header(header::ACCEPT, "*/*")
        .header(header::RANGE, format!("bytes=0-{}", SAMPLE - 1));
    timeout_at(deadline, sample(authorize(request, token.as_deref())))
        .await
        .map_err(|_| TIMED_OUT)?
}

struct Document {
    status: StatusCode,
    headers: header::HeaderMap,
    body: Vec<u8>,
}

async fn document(
    request: RequestBuilder,
    limit: usize,
    deadline: Instant,
) -> ProbeResult<Document> {
    timeout_at(deadline, async {
        let mut response = request.send().await.map_err(transfer_error)?;
        let status = response.status();
        let headers = response.headers().clone();
        let mut body = Vec::new();
        while let Some(chunk) = response.chunk().await.map_err(transfer_error)? {
            if chunk.len() > limit - body.len() {
                return Err("镜像源测速响应超过大小上限".into());
            }
            body.extend_from_slice(&chunk);
        }
        Ok(Document {
            status,
            headers,
            body,
        })
    })
    .await
    .map_err(|_| TIMED_OUT)?
}

async fn sample(request: RequestBuilder) -> ProbeResult<Probe> {
    let mut response = request.send().await.map_err(transfer_error)?;
    let status = response.status();
    let start = Instant::now();
    let mut bytes = 0;
    while bytes < SAMPLE {
        let Some(chunk) = response.chunk().await.map_err(transfer_error)? else {
            break;
        };
        bytes += chunk.len().min(SAMPLE - bytes);
    }
    if !matches!(status, StatusCode::OK | StatusCode::PARTIAL_CONTENT) {
        return Err(format!("无法下载测速样本（HTTP {}）", status.as_u16()));
    }
    if bytes == 0 {
        return Err(NO_LAYER.into());
    }
    let elapsed = start.elapsed().as_millis() as u64;
    Ok(Probe {
        ok: true,
        elapsed_ms: (elapsed != 0).then_some(elapsed),
        bytes: Some(bytes),
        reason: None,
    })
}

fn transfer_error(error: reqwest::Error) -> String {
    if error.is_timeout() {
        return TIMED_OUT.into();
    }
    let mut source = error.source();
    while let Some(error) = source {
        if error
            .downcast_ref::<hyper::Error>()
            .is_some_and(hyper::Error::is_incomplete_message)
            || error
                .downcast_ref::<io::Error>()
                .is_some_and(|error| error.kind() == io::ErrorKind::UnexpectedEof)
        {
            return format!("{REQUEST_FAILED}：连接中断");
        }
        source = error.source();
    }
    REQUEST_FAILED.into()
}

async fn token_for(headers: &header::HeaderMap, deadline: Instant) -> Option<String> {
    let challenge = headers.get(header::WWW_AUTHENTICATE)?.to_str().ok()?;
    let (authority, path) = token_endpoint(challenge)?;
    let target = registry::validate(&authority).await.ok()?;
    let client = registry::client(Some(&target), LIMIT).await.ok()?;
    let reply = document(
        client.get(format!("https://{}{path}", target.authority)),
        TOKEN_LIMIT,
        deadline,
    )
    .await
    .ok()?;
    if reply.status != StatusCode::OK {
        return None;
    }
    let body = registry::json(&reply.body)?;
    registry::anonymous_token(&body).map(str::to_owned)
}

fn token_endpoint(challenge: &str) -> Option<(String, String)> {
    static BEARER: LazyLock<regex::Regex> =
        LazyLock::new(|| regex::Regex::new(r"(?i-u:^bearer\s+)").unwrap());
    static PARAM: LazyLock<regex::Regex> =
        LazyLock::new(|| regex::Regex::new(r#"(?i-u:\b(realm|service))="([^"]*)""#).unwrap());
    if !BEARER.is_match(challenge.trim()) {
        return None;
    }
    let (mut realm, mut service) = ("", "");
    for field in PARAM.captures_iter(challenge) {
        let (_, [key, value]) = field.extract();
        if key.eq_ignore_ascii_case("realm") {
            realm = value;
        } else {
            service = value;
        }
    }
    let (scheme, authority) = realm.split_once("://")?;
    if !scheme.eq_ignore_ascii_case("https") || authority.starts_with(['/', '\\']) {
        return None;
    }
    let address = Url::parse(realm).ok()?;
    let host = address.host_str()?;
    let authority = address
        .port()
        .map_or_else(|| host.to_owned(), |port| format!("{host}:{port}"));
    let mut fields = vec![("scope", "repository:library/alpine:pull")];
    if !service.is_empty() {
        fields.push(("service", service));
    }
    Some((authority, format!("{}?{}", address.path(), query(&fields))))
}

fn authorize(request: RequestBuilder, token: Option<&str>) -> RequestBuilder {
    if let Some(token) = token {
        request.bearer_auth(token)
    } else {
        request
    }
}

enum Entry {
    Layer(String),
    Child(String),
    Missing,
}

fn manifest_entry(reply: Document) -> ProbeResult<Entry> {
    if reply.status != StatusCode::OK {
        return Err(manifest_failed(reply.status));
    }
    if let Some(body) = registry::json(&reply.body) {
        if let Some(digest) = first_digest(&body, "layers") {
            return Ok(Entry::Layer(digest.into()));
        }
        if let Some(digest) = first_digest(&body, "manifests") {
            return Ok(Entry::Child(digest.into()));
        }
    }
    Ok(Entry::Missing)
}

fn manifest_failed(status: StatusCode) -> String {
    format!("无法读取镜像清单（HTTP {}）", status.as_u16())
}

fn first_digest<'a>(body: &'a Value, key: &str) -> Option<&'a str> {
    static DIGEST: LazyLock<regex::Regex> = LazyLock::new(|| {
        regex::Regex::new(r"^[a-z0-9]+(?:[+._-][a-z0-9]+)*:[a-zA-Z0-9=_-]+$").unwrap()
    });
    body[key][0]["digest"]
        .as_str()
        .filter(|digest| DIGEST.is_match(digest))
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{Router, body::Body, response::IntoResponse};
    use serde_json::json;

    #[test]
    fn anonymous_challenge_keeps_the_realm_path_and_limits_scope_to_the_sample() {
        let (host, path) = token_endpoint(
            r#"bEaReR REALM="https://auth.example.org:8443/v1/%74oken?old=1",service="public catalog",scope="repository:other:push""#,
        )
        .unwrap();
        assert_eq!(host, "auth.example.org:8443");
        assert_eq!(
            path,
            "/v1/%74oken?scope=repository%3Alibrary%2Falpine%3Apull&service=public+catalog"
        );
        for challenge in [
            r#"Basic realm="https://auth.example.org/token""#,
            r#"Bearer realm="http://auth.example.org/token""#,
            r#"Bearer realm="https:///auth.example.org/token""#,
            r#"Bearer service="without realm""#,
        ] {
            assert!(token_endpoint(challenge).is_none(), "{challenge}");
        }
    }

    #[test]
    fn download_accepts_only_the_first_layer_or_a_single_index_child() {
        let reply = |status, body: Value| Document {
            status,
            headers: header::HeaderMap::new(),
            body: serde_json::to_vec(&body).unwrap(),
        };
        let index = json!({"manifests":[{"digest":"sha256:index"}, {"digest":"sha256:ignored"}]});
        assert!(matches!(
            manifest_entry(reply(StatusCode::OK, index)),
            Ok(Entry::Child(digest)) if digest == "sha256:index"
        ));
        let manifest =
            json!({"layers":[{"digest":"sha256:../other"}, {"digest":"sha256:ignored"}]});
        assert!(matches!(
            manifest_entry(reply(StatusCode::OK, manifest)),
            Ok(Entry::Missing)
        ));
        assert!(matches!(
            manifest_entry(reply(StatusCode::FOUND, Value::Null)),
            Err(reason) if reason == "无法读取镜像清单（HTTP 302）"
        ));
    }

    #[tokio::test]
    async fn streamed_documents_reject_overflow_and_layer_sampling_stops_at_one_mib() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let router = Router::new().fallback(|request: axum::extract::Request| async move {
            if request.uri().path() == "/manifest" {
                return Body::from(vec![b' '; MANIFEST_LIMIT + 1]).into_response();
            }
            assert_eq!(request.headers()[header::RANGE], "bytes=0-1048575");
            (
                StatusCode::PARTIAL_CONTENT,
                Body::from(vec![0; SAMPLE + 8192]),
            )
                .into_response()
        });
        let server = tokio_util::task::AbortOnDropHandle::new(tokio::spawn(async move {
            axum::serve(listener, router).await.unwrap();
        }));
        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        let manifest = document(
            client.get(format!("{origin}/manifest")),
            MANIFEST_LIMIT,
            Instant::now() + LIMIT,
        )
        .await;
        assert!(matches!(manifest, Err(reason) if reason == "镜像源测速响应超过大小上限"));
        let result = sample(
            client
                .get(format!("{origin}/layer"))
                .header(header::RANGE, "bytes=0-1048575"),
        )
        .await
        .unwrap();
        assert!(result.ok);
        assert_eq!(result.bytes, Some(SAMPLE));
        drop(server);
    }
}
