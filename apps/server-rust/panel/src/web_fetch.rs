mod extract;

use reqwest::{Client, Response, header};
use serde::Serialize;
use std::{future::Future, net::SocketAddr, time::Duration};
use time::{OffsetDateTime, format_description::well_known::Rfc3339};
use tokio::{net::lookup_host, time::timeout};
use url::{Host, Url};

const URL_BYTES: usize = 4096;
const RESPONSE_BYTES: usize = 2 << 20;
const RESULT_BYTES: usize = 256 << 10;
const MAX_REDIRECTS: usize = 5;
const ACCEPT: &str =
    "text/html, application/xhtml+xml, text/plain, text/markdown, application/json";

#[derive(Debug)]
pub(crate) struct Error {
    pub(crate) code: &'static str,
    pub(crate) message: String,
}

impl Error {
    fn new(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Page {
    url: String,
    final_url: String,
    status_code: u16,
    content_type: String,
    title: String,
    text: String,
    links: Vec<Link>,
    fetched_at: String,
    truncated: bool,
}

#[derive(Serialize)]
struct Link {
    url: String,
    text: String,
}

#[derive(Clone)]
struct Target {
    url: Url,
    authority: String,
    display: String,
}

impl Target {
    fn parse(raw: &str) -> Result<Self, Error> {
        let invalid = || {
            Error::new(
                "web-invalid-url",
                "请输入不含登录凭据的完整 HTTP 或 HTTPS 网址",
            )
        };
        if raw.len() > URL_BYTES {
            return Err(Error::new("web-invalid-url", "网址无效或超过 4096 字节"));
        }
        let raw = raw.trim();
        let (scheme, remainder) = raw.split_once("://").ok_or_else(invalid)?;
        if !scheme.eq_ignore_ascii_case("http") && !scheme.eq_ignore_ascii_case("https") {
            return Err(Error::new("web-invalid-url", "只支持 HTTP 或 HTTPS 网址"));
        }
        let end = remainder.find(['/', '?', '#']).unwrap_or(remainder.len());
        let authority = &remainder[..end];
        if authority.is_empty()
            || authority.contains('@')
            || raw.bytes().any(|b| b.is_ascii_control())
        {
            return Err(invalid());
        }
        if authority.contains(['%', '\\']) || authority.ends_with(':') {
            return Err(Error::new("web-invalid-url", "网址的主机或端口无效"));
        }
        let port = authority
            .rsplit_once(':')
            .filter(|(_, port)| !port.contains(']'))
            .map(|(_, port)| {
                port.parse::<u16>()
                    .ok()
                    .filter(|port| *port != 0)
                    .ok_or_else(|| Error::new("web-invalid-url", "网址端口必须为 1 到 65535"))
            })
            .transpose()?;
        let mut url = Url::parse(raw).map_err(|_| invalid())?;
        let host = match url.host().ok_or_else(invalid)? {
            Host::Domain(host) => {
                let host = host.strip_suffix('.').unwrap_or(host);
                if host.is_empty()
                    || host.len() > 253
                    || host == "localhost"
                    || host.ends_with(".localhost")
                    || host == "metadata.google.internal"
                {
                    return Err(Error::new(
                        "web-address-denied",
                        "网址主机无效或属于禁止访问的地址",
                    ));
                }
                host.to_owned()
            }
            Host::Ipv4(ip) => public_literal(ip.into())?,
            Host::Ipv6(ip) => public_literal(ip.into())?,
        };
        url.set_host(Some(&host)).map_err(|_| invalid())?;
        url.set_fragment(None);
        let authority = port.map_or_else(|| host.clone(), |port| format!("{host}:{port}"));
        let path = if remainder[end..].starts_with('/') {
            url.path()
        } else {
            ""
        };
        let mut display = format!("{}://{authority}{path}", url.scheme());
        if let Some(query) = url.query() {
            display.push('?');
            display.push_str(query);
        }
        if display.len() > URL_BYTES {
            return Err(Error::new(
                "web-invalid-url",
                "规范化后的网址超过 4096 字节",
            ));
        }
        Ok(Self {
            url,
            authority,
            display,
        })
    }

    fn join(&self, reference: &str) -> Result<Self, Error> {
        let reference = reference.trim();
        if reference.starts_with("//") {
            return Self::parse(&format!("{}:{reference}", self.url.scheme()));
        }
        if reference
            .split(['/', '?', '#'])
            .next()
            .is_some_and(|part| part.contains(':'))
        {
            return Self::parse(reference);
        }
        if reference.is_empty() || reference.starts_with('#') {
            return Ok(self.clone());
        }
        let url = self
            .url
            .join(reference)
            .map_err(|_| Error::new("web-invalid-url", "网址无法构造为 HTTP 请求"))?;
        if url.host() != self.url.host()
            || url.scheme() != self.url.scheme()
            || url.port() != self.url.port()
        {
            return Self::parse(url.as_str());
        }
        let end = url::Position::AfterPort;
        Self::parse(&format!(
            "{}://{}{}",
            url.scheme(),
            self.authority,
            &url[end..]
        ))
    }
}

fn public_literal(ip: std::net::IpAddr) -> Result<String, Error> {
    let ip = ip.to_canonical();
    if !elysian_execution::network::public_address(ip) {
        return Err(Error::new(
            "web-address-denied",
            "只允许公网网址，禁止访问私网、回环、元数据或特殊地址",
        ));
    }
    Ok(match ip {
        std::net::IpAddr::V4(ip) => ip.to_string(),
        std::net::IpAddr::V6(ip) => format!("[{ip}]"),
    })
}

fn checked_address(resolved: impl IntoIterator<Item = SocketAddr>) -> Result<SocketAddr, Error> {
    let mut answers = resolved.into_iter().take(33).collect::<Vec<_>>();
    if answers.is_empty() || answers.len() > 32 {
        return Err(dns_error());
    }
    if answers.iter().any(|address| {
        matches!(address, SocketAddr::V6(addr) if addr.scope_id() != 0)
            || !elysian_execution::network::public_address(address.ip())
    }) {
        return Err(Error::new(
            "web-address-denied",
            "网址解析到私网、回环、元数据或特殊地址，已拒绝访问",
        ));
    }
    let first = answers.swap_remove(0);
    Ok(SocketAddr::new(first.ip().to_canonical(), first.port()))
}

fn dns_error() -> Error {
    Error::new("web-dns-failed", "网址的 DNS 解析失败或结果超限")
}

async fn request(target: Target) -> Result<Response, Error> {
    let port = target
        .url
        .port_or_known_default()
        .expect("HTTP or HTTPS port");
    let pinned = if let Some(Host::Domain(host)) = target.url.host() {
        Some(checked_address(
            lookup_host((host, port)).await.map_err(|_| dns_error())?,
        )?)
    } else {
        None
    };
    send(target, pinned).await
}

async fn send(target: Target, pinned: Option<SocketAddr>) -> Result<Response, Error> {
    let http_url = target.url.clone();
    let client = tokio::task::spawn_blocking(move || {
        let mut builder = Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .retry(reqwest::retry::never())
            .referer(false)
            .http1_only()
            .pool_max_idle_per_host(0)
            .connect_timeout(Duration::from_secs(10));
        if let Some(Host::Domain(host)) = http_url.host() {
            builder = builder.resolve_to_addrs(host, &[pinned.ok_or_else(dns_error)?]);
        }
        builder.build().map_err(|_| request_error())
    })
    .await
    .map_err(|_| request_error())??;
    let request = client
        .get(target.url)
        .header(header::HOST, target.authority)
        .header(header::USER_AGENT, "Elysian-WebFetch/1.0")
        .header(header::ACCEPT, ACCEPT)
        .send();
    timeout(Duration::from_secs(15), request)
        .await
        .map_err(|_| Error::new("web-timeout", "网址连接、TLS 握手或响应等待超时，已停止"))?
        .map_err(response_error)
}

#[cfg(test)]
mod tests;

fn request_error() -> Error {
    Error::new(
        "web-request-failed",
        "读取网址失败，请检查网络、TLS 证书或目标服务",
    )
}

fn response_error(error: reqwest::Error) -> Error {
    if error.is_timeout() {
        Error::new("web-timeout", "网址连接、TLS 握手或响应等待超时，已停止")
    } else if error.is_connect()
        && std::error::Error::source(&error).is_some_and(|source| {
            let mut cause = Some(source);
            while let Some(error) = cause {
                if error.downcast_ref::<std::io::Error>().is_some_and(|error| {
                    matches!(
                        error.kind(),
                        std::io::ErrorKind::ConnectionRefused
                            | std::io::ErrorKind::ConnectionReset
                            | std::io::ErrorKind::NetworkUnreachable
                            | std::io::ErrorKind::HostUnreachable
                    )
                }) {
                    return true;
                }
                cause = error.source();
            }
            false
        })
    {
        Error::new("web-connect-failed", "无法连接网址，请检查网络或目标服务")
    } else {
        request_error()
    }
}

pub(crate) async fn fetch(raw: &str) -> Result<Page, Error> {
    let target = Target::parse(raw)?;
    timeout(Duration::from_secs(20), fetch_with(target, request))
        .await
        .map_err(|_| Error::new("web-timeout", "读取网址超过 20 秒，已停止"))?
}

async fn fetch_with<F>(
    mut target: Target,
    send_request: impl Fn(Target) -> F,
) -> Result<Page, Error>
where
    F: Future<Output = Result<Response, Error>>,
{
    let url = target.display.clone();
    let mut redirects = 0;
    let mut response = loop {
        let response = send_request(target.clone()).await?;
        let header_bytes = response
            .headers()
            .iter()
            .fold(0_usize, |size, (name, value)| {
                size.saturating_add(name.as_str().len() + value.len() + 4)
            });
        if header_bytes > (64 << 10) {
            return Err(request_error());
        }
        if matches!(response.status().as_u16(), 301 | 302 | 303 | 307 | 308)
            && let Some(location) = response.headers().get(header::LOCATION)
        {
            if redirects == MAX_REDIRECTS {
                return Err(Error::new("web-redirect-limit", "网址重定向超过 5 次"));
            }
            target = target.join(location.to_str().map_err(|_| request_error())?)?;
            redirects += 1;
        } else {
            break response;
        }
    };
    let status_code = response.status().as_u16();
    if !response.status().is_success() {
        return Err(Error::new(
            "web-http-error",
            format!("网址返回 HTTP {status_code}，未读取错误正文"),
        ));
    }
    let content_type = response
        .headers()
        .get(header::CONTENT_TYPE)
        .map(|value| {
            value
                .to_str()
                .map(str::to_owned)
                .map_err(|_| Error::new("web-unsupported-content", "网址返回的内容类型无效"))
        })
        .transpose()?;
    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(response_error)? {
        if chunk.len() > RESPONSE_BYTES - body.len() {
            return Err(Error::new(
                "web-response-too-large",
                "网页解压后的响应超过 2 MiB，已停止读取",
            ));
        }
        body.extend_from_slice(&chunk);
    }
    tokio::task::spawn_blocking(move || {
        let content_type = content_type
            .as_deref()
            .filter(|value| !value.is_empty())
            .unwrap_or_else(|| extract::sniff(&body));
        let media_type: mime::Mime = content_type
            .parse()
            .map_err(|_| Error::new("web-unsupported-content", "网址返回的内容类型无效"))?;
        let mut page = Page {
            url,
            final_url: target.display.clone(),
            status_code,
            content_type: media_type.essence_str().into(),
            title: String::new(),
            text: String::new(),
            links: Vec::new(),
            fetched_at: OffsetDateTime::now_utc()
                .format(&Rfc3339)
                .map_err(|_| request_error())?,
            truncated: false,
        };
        extract::extract(&mut page, &target, &media_type, &body)?;
        page.bound()?;
        Ok(page)
    })
    .await
    .map_err(|_| request_error())?
}

fn clip(value: &mut String, limit: usize) -> bool {
    if value.len() <= limit {
        return false;
    }
    value.truncate(value.floor_char_boundary(limit));
    true
}

impl Page {
    fn bound(&mut self) -> Result<(), Error> {
        clip(&mut self.title, 2048);
        self.truncated = clip(&mut self.text, 32 << 10);
        loop {
            let raw = serde_json::to_string(self).map_err(|_| request_error())?;
            if elysian_go_compat::escape_json_for_go(&raw).len() <= RESULT_BYTES {
                return Ok(());
            }
            if self.links.pop().is_none() {
                self.truncated = true;
                let half = self.text.len() / 2;
                clip(&mut self.text, half);
            }
        }
    }
}
