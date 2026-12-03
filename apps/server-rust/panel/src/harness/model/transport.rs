use super::Problem;
use reqwest::{Client, Method, RequestBuilder, Response, Url, header};
use serde::Deserialize;
use std::{
    sync::Arc,
    time::{Duration, SystemTime},
};
use tokio::sync::OnceCell;

pub(super) const BASE_RESPONSE_LIMIT: usize = 512 * 1024;
const ERROR_BODY_LIMIT: usize = 8192;

#[derive(Clone, Default)]
pub(super) struct Transport {
    https: Arc<OnceCell<Client>>,
    http: Arc<OnceCell<Client>>,
}

impl Transport {
    pub(super) async fn request(
        &self,
        method: Method,
        url: &str,
        credential: &str,
        anthropic: bool,
        timeout: Duration,
    ) -> Result<RequestBuilder, Problem> {
        let url = Url::parse(url)
            .map_err(|_| Problem::new(400, "invalid-model-request", "模型请求地址无效"))?;
        let plain = url.scheme() == "http";
        let client = self.client(plain).await?;
        let (name, value) = if anthropic {
            (
                header::HeaderName::from_static("x-api-key"),
                credential.to_owned(),
            )
        } else {
            (header::AUTHORIZATION, format!("Bearer {credential}"))
        };
        let mut value = header::HeaderValue::from_str(&value).map_err(|_| unavailable())?;
        value.set_sensitive(true);
        let mut request = client
            .request(method, url)
            .timeout(timeout)
            .header(name, value);
        if anthropic {
            request = request.header("anthropic-version", "2023-06-01");
        }
        Ok(request)
    }

    async fn client(&self, plain: bool) -> Result<&Client, Problem> {
        let slot = if plain { &self.http } else { &self.https };
        // TLS trust loading may access the OS certificate store.
        slot.get_or_try_init(|| async move {
            tokio::task::spawn_blocking(move || {
                let builder = Client::builder()
                    .redirect(reqwest::redirect::Policy::none())
                    .retry(reqwest::retry::never())
                    .referer(false)
                    .connect_timeout(Duration::from_secs(30))
                    .read_timeout(Duration::from_secs(120));
                let builder = if plain {
                    builder
                        .no_proxy()
                        .tls_built_in_native_certs(false)
                        .resolve_to_addrs(
                            "localhost",
                            &[
                                std::net::SocketAddr::from(([127, 0, 0, 1], 0)),
                                std::net::SocketAddr::from((std::net::Ipv6Addr::LOCALHOST, 0)),
                            ],
                        )
                } else {
                    builder.https_only(true)
                };
                builder.build().map_err(|_| unavailable())
            })
            .await
            .map_err(|_| unavailable())?
        })
        .await
    }
}

pub(super) async fn send(request: RequestBuilder) -> Result<Response, Problem> {
    let mut response = request.send().await.map_err(transport_error)?;
    let status = response.status().as_u16();
    if status == 200 {
        return Ok(response);
    }
    let mut problem = status_error(status);
    if problem.retryable {
        problem.retry_after_seconds = response
            .headers()
            .get(header::RETRY_AFTER)
            .and_then(|value| value.to_str().ok())
            .map_or(0, |value| retry_after(value, SystemTime::now()));
    }
    if matches!(status, 400 | 422) {
        let mut body = Vec::new();
        while body.len() < ERROR_BODY_LIMIT {
            match response.chunk().await {
                Ok(Some(chunk)) => {
                    body.extend_from_slice(&chunk[..chunk.len().min(ERROR_BODY_LIMIT - body.len())])
                }
                Ok(None) => break,
                Err(_) => return Err(problem),
            }
        }
        if let Some(diagnostic) = thinking_continuation(status, &body) {
            return Err(diagnostic);
        }
    }
    Err(problem)
}

pub(super) async fn read(mut response: Response, limit: usize) -> Result<Vec<u8>, Problem> {
    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(transport_error)? {
        if chunk.len() > limit - body.len() {
            return Err(too_large());
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}

pub(super) fn too_large() -> Problem {
    Problem::new(502, "model-response-too-large", "模型响应超过允许的大小")
}

pub(super) fn unavailable() -> Problem {
    let mut error = Problem::new(
        502,
        "model-unavailable",
        "模型请求失败，结果未确认，请检查模型服务",
    );
    error.retryable = true;
    error
}

pub(super) fn transport_error(error: reqwest::Error) -> Problem {
    if error.is_timeout() {
        let mut problem = Problem::new(504, "model-timeout", "模型请求超过时间限制");
        problem.retryable = true;
        problem
    } else {
        unavailable()
    }
}

fn status_error(status: u16) -> Problem {
    let mut problem = match status {
        300..=399 => Problem::new(
            502,
            "model-redirect-refused",
            "模型服务要求跳转，已阻止请求以保护凭据",
        ),
        401 | 403 => Problem::new(502, "model-auth-failed", "模型服务鉴权失败，请检查配置凭据"),
        429 => Problem::new(
            502,
            "model-rate-limited",
            "模型服务请求受到限流，请稍后重试",
        ),
        _ => {
            let guidance = match status {
                400 | 422 => "模型服务拒绝请求参数，请检查协议、模型能力与请求配置",
                404 => "模型接口或模型不存在，请检查服务地址、协议与模型名称",
                408 => "模型服务处理请求超时，请稍后重试",
                413 => "模型服务拒绝过大的请求，请减少消息或附件内容",
                500.. => "模型服务或其网关暂时异常，请稍后重试",
                _ => "请检查模型服务和请求配置",
            };
            Problem::new(
                502,
                "model-http-failed",
                format!("模型服务返回异常状态（HTTP {status}）：{guidance}"),
            )
        }
    };
    problem.retryable = matches!(status, 408 | 429 | 500..);
    problem
}

fn retry_after(value: &str, now: SystemTime) -> u64 {
    let seconds = value
        .parse::<i64>()
        .map(|value| value.max(0) as u64)
        .unwrap_or_else(|_| {
            httpdate::parse_http_date(value)
                .ok()
                .and_then(|time| time.duration_since(now).ok())
                .map_or(0, |duration| {
                    duration
                        .as_secs()
                        .saturating_add(u64::from(duration.subsec_nanos() > 0))
                })
        });
    seconds.min(i64::MAX as u64 / 1_000_000_000)
}

fn thinking_continuation(status: u16, body: &[u8]) -> Option<Problem> {
    #[derive(Deserialize)]
    struct Envelope {
        error: UpstreamError,
    }
    #[derive(Deserialize)]
    struct UpstreamError {
        message: String,
    }
    let value: Envelope = serde_json::from_slice(body).ok()?;
    for field in ["content[].thinking", "reasoning_content"] {
        let prefix = format!("The `{field}` in the thinking mode must be passed back to the API.");
        let Some(remainder) = value.error.message.strip_prefix(&prefix) else {
            continue;
        };
        if !remainder.is_empty() && !remainder.starts_with(" (request_id: ") {
            continue;
        }
        let mut message = format!(
            "模型服务返回异常状态（HTTP {status}）：思考模式的工具续接缺少思考字段，请检查模型协议适配"
        );
        if let Some(id) = remainder
            .trim()
            .strip_prefix("(request_id: ")
            .and_then(|value| value.strip_suffix(')'))
            && id.len() == 36
            && id.bytes().enumerate().all(|(index, byte)| {
                if matches!(index, 8 | 13 | 18 | 23) {
                    byte == b'-'
                } else {
                    byte.is_ascii_hexdigit()
                }
            })
        {
            message.push_str(&format!("（请求编号：{id}）"));
        }
        return Some(Problem::new(
            502,
            "model-thinking-continuation-required",
            message,
        ));
    }
    None
}
