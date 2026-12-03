use super::{Error, Result};
use reqwest::Client;
use serde_json::Value;
use std::{
    net::{IpAddr, Ipv4Addr, SocketAddr},
    time::Duration,
};
use tokio::{net::lookup_host, time::timeout};

const BAD_HOST: &str = "镜像源主机名不合法";
const NOT_PUBLIC: &str = "镜像源无法解析为公网地址";

pub(super) async fn allow_image_registry(raw: &str) -> Result<String> {
    Ok(validate(raw).await?.authority)
}

pub(super) struct Target {
    pub(super) authority: String,
    pub(super) hostname: String,
    pub(super) address: SocketAddr,
}

pub(super) async fn client(target: Option<&Target>, limit: Duration) -> Result<Client> {
    let pin = target.map(|target| (target.hostname.clone(), target.address));
    tokio::task::spawn_blocking(move || {
        let mut builder = Client::builder()
            .https_only(true)
            .no_proxy()
            .referer(false)
            .retry(reqwest::retry::never())
            .redirect(reqwest::redirect::Policy::none())
            .pool_max_idle_per_host(0)
            .timeout(limit);
        if let Some((hostname, address)) = pin {
            builder = builder.resolve(&hostname, address);
        }
        builder
            .build()
            .map_err(|_| Error::message("镜像源客户端无法初始化"))
    })
    .await
    .map_err(|_| Error::message("镜像源客户端无法初始化"))?
}

pub(super) fn json(bytes: &[u8]) -> Option<Value> {
    serde_json::from_slice(&elysian_go_compat::repair_json(bytes)).ok()
}

pub(super) fn anonymous_token(document: &Value) -> Option<&str> {
    document["token"]
        .as_str()
        .or_else(|| document["access_token"].as_str())
        .filter(|token| !token.is_empty() && token.len() <= 12_000)
}

pub(super) fn official(raw: &str) -> bool {
    raw.trim().is_empty()
        || parse(raw).is_ok_and(|(authority, _, _)| {
            matches!(
                canonical(authority).as_str(),
                "registry-1.docker.io" | "docker.io" | "index.docker.io"
            )
        })
}

pub(super) fn canonical(authority: &str) -> String {
    authority
        .strip_suffix(":443")
        .unwrap_or(authority)
        .to_ascii_lowercase()
}

pub(super) async fn validate(raw: &str) -> Result<Target> {
    let (authority, host, port) = parse(raw)?;
    let addresses = timeout(Duration::from_secs(3), lookup_host((host, port)))
        .await
        .ok()
        .and_then(std::result::Result::ok)
        .ok_or_else(|| Error::invalid_request(NOT_PUBLIC))?;
    let mut addresses = addresses;
    let address = addresses
        .next()
        .ok_or_else(|| Error::invalid_request(NOT_PUBLIC))?;
    if !is_public(address.ip()) || !addresses.all(|address| is_public(address.ip())) {
        return Err(Error::invalid_request(NOT_PUBLIC));
    }
    Ok(Target {
        authority: authority.into(),
        hostname: host.to_ascii_lowercase(),
        address,
    })
}

pub(super) fn parse(raw: &str) -> Result<(&str, &str, u16)> {
    let text = raw.trim();
    if text.starts_with("http://") {
        return Err(Error::invalid_request("镜像源须使用 https 协议或省略协议"));
    }
    let authority = text
        .strip_prefix("https://")
        .unwrap_or(text)
        .trim_end_matches('/');
    let (host, port) = match authority.split_once(':') {
        Some((host, value))
            if (1..=5).contains(&value.len())
                && value.bytes().all(|byte| byte.is_ascii_digit()) =>
        {
            let port = value
                .parse::<u16>()
                .ok()
                .filter(|&port| port != 0)
                .ok_or_else(|| Error::invalid_request(BAD_HOST))?;
            (host, port)
        }
        Some(_) => return Err(Error::invalid_request(BAD_HOST)),
        None => (authority, 443),
    };
    let lower = host.to_ascii_lowercase();
    if !host.contains('.')
        || host.parse::<IpAddr>().is_ok()
        || [".local", ".internal", ".lan", ".home.arpa"]
            .iter()
            .any(|suffix| lower.ends_with(suffix))
        || !host.split('.').all(|label| {
            let label = label.as_bytes();
            label.first().is_some_and(u8::is_ascii_alphanumeric)
                && label.last().is_some_and(u8::is_ascii_alphanumeric)
                && label
                    .iter()
                    .all(|byte| byte.is_ascii_alphanumeric() || *byte == b'-')
        })
    {
        return Err(Error::invalid_request(BAD_HOST));
    }
    Ok((authority, host, port))
}

fn is_public(address: IpAddr) -> bool {
    match address.to_canonical() {
        IpAddr::V4(address) => {
            const BLOCKED: [(Ipv4Addr, u32); 12] = [
                (Ipv4Addr::new(0, 0, 0, 0), 8),
                (Ipv4Addr::new(10, 0, 0, 0), 8),
                (Ipv4Addr::new(100, 64, 0, 0), 10),
                (Ipv4Addr::new(127, 0, 0, 0), 8),
                (Ipv4Addr::new(169, 254, 0, 0), 16),
                (Ipv4Addr::new(172, 16, 0, 0), 12),
                (Ipv4Addr::new(192, 0, 0, 0), 24),
                (Ipv4Addr::new(192, 0, 2, 0), 24),
                (Ipv4Addr::new(192, 168, 0, 0), 16),
                (Ipv4Addr::new(198, 18, 0, 0), 15),
                (Ipv4Addr::new(224, 0, 0, 0), 4),
                (Ipv4Addr::new(240, 0, 0, 0), 4),
            ];
            !BLOCKED.iter().any(|(network, bits)| {
                let shift = 32 - bits;
                address.to_bits() >> shift == network.to_bits() >> shift
            })
        }
        IpAddr::V6(address) => {
            !address.is_unspecified()
                && !address.is_loopback()
                && !address.is_unicast_link_local()
                && !address.is_unique_local()
                && !address.is_multicast()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn registry_host_and_resolution_require_a_public_target() {
        assert_eq!(
            parse(" https://Mirror.Example.com:0443// ").unwrap(),
            ("Mirror.Example.com:0443", "Mirror.Example.com", 443)
        );
        for raw in [
            "localhost",
            "a.internal",
            "127.0.0.1",
            "[::1]",
            "example.com:0",
            "example.com:65536",
            "a..example.com",
            "a.example.com/path",
            "user@example.com",
            "example.com?x=1",
        ] {
            assert_eq!(parse(raw).unwrap_err().to_string(), BAD_HOST, "{raw}");
        }
        assert_eq!(
            parse("http://example.com").unwrap_err().to_string(),
            "镜像源须使用 https 协议或省略协议"
        );
        for raw in [
            "0.0.0.0",
            "100.64.1.2",
            "192.0.2.9",
            "198.18.0.2",
            "::",
            "::ffff:192.168.1.1",
            "fc00::1",
            "fe80::1",
            "ff01::1",
        ] {
            assert!(!is_public(raw.parse().unwrap()), "{raw}");
        }
        for raw in ["1.1.1.1", "8.8.8.8", "::ffff:1.1.1.1", "2606:4700::1"] {
            assert!(is_public(raw.parse().unwrap()), "{raw}");
        }
    }
}
