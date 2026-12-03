use ipnet::IpNet;
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeSet,
    net::{IpAddr, SocketAddr},
    sync::LazyLock,
};

#[derive(Clone, Debug, Default, Deserialize, Eq, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct Endpoint {
    pub scheme: String,
    pub host: String,
    pub port: i64,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Invalid {
    Count,
    Endpoint,
    ForbiddenHost,
    Literal,
    Domain,
    Label,
    DuplicateEndpoint,
    Prefix,
    DuplicatePrefix,
}

impl Invalid {
    pub fn code(self) -> &'static str {
        match self {
            Self::Count => "execution_invalid_grant",
            Self::ForbiddenHost => "execution_forbidden_endpoint",
            Self::DuplicateEndpoint | Self::DuplicatePrefix => "execution_duplicate_grant",
            Self::Prefix => "execution_invalid_cidr",
            _ => "execution_invalid_endpoint",
        }
    }

    pub fn message(self) -> &'static str {
        match self {
            Self::Count => "授权名称无效或授权条目数量超过上限",
            Self::Endpoint => "网络授权必须指定 HTTP 或 HTTPS、精确域名及有效端口",
            Self::ForbiddenHost => "回环与实例元数据地址禁止授权",
            Self::Literal => "网络授权必须使用精确域名，不能直接指定 IP 地址",
            Self::Domain => "网络授权必须使用完整域名",
            Self::Label => "网络授权域名无效，不允许通配符",
            Self::DuplicateEndpoint => "网络授权存在重复目标",
            Self::Prefix => "私网授权必须是规范的私有地址网段，不能包含回环、链路本地或元数据地址",
            Self::DuplicatePrefix => "私网授权存在重复网段",
        }
    }
}

impl Endpoint {
    fn validate(&self) -> Result<(), Invalid> {
        let host = self.host.as_str();
        if !matches!(self.scheme.as_str(), "http" | "https")
            || !(1..=65535).contains(&self.port)
            || host.len() > 253
            || host != host.to_lowercase()
        {
            return Err(Invalid::Endpoint);
        }
        if host == "localhost" || host.ends_with(".localhost") || host == "metadata.google.internal"
        {
            return Err(Invalid::ForbiddenHost);
        }
        if host.parse::<IpAddr>().is_ok() {
            return Err(Invalid::Literal);
        }
        if !host.contains('.') {
            return Err(Invalid::Domain);
        }
        if host.split('.').any(|label| {
            label.is_empty()
                || label.len() > 63
                || label.starts_with('-')
                || label.ends_with('-')
                || !label
                    .bytes()
                    .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-')
        }) {
            return Err(Invalid::Label);
        }
        Ok(())
    }
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct Scope {
    endpoints: Vec<Endpoint>,
    private_cidrs: Vec<String>,
}

impl Scope {
    pub fn new(endpoints: Vec<Endpoint>, private_cidrs: Vec<String>) -> Result<Self, Invalid> {
        validate(&endpoints, &private_cidrs)?;
        Ok(Self {
            endpoints,
            private_cidrs,
        })
    }

    pub fn endpoints(&self) -> &[Endpoint] {
        &self.endpoints
    }

    pub fn private_cidrs(&self) -> &[String] {
        &self.private_cidrs
    }

    pub(crate) fn permits(&self, endpoint: &Endpoint) -> bool {
        self.endpoints.contains(endpoint)
    }

    pub(crate) fn checked_address(
        &self,
        endpoint: &Endpoint,
        resolved: impl IntoIterator<Item = SocketAddr>,
    ) -> Option<SocketAddr> {
        if !self.permits(endpoint) {
            return None;
        }
        let mut first = None;
        let private: Vec<IpNet> = self
            .private_cidrs
            .iter()
            .filter_map(|raw| raw.parse().ok())
            .collect();
        for (index, address) in resolved.into_iter().enumerate() {
            let ip = address.ip().to_canonical();
            if index >= 32
                || i64::from(address.port()) != endpoint.port
                || matches!(address, SocketAddr::V6(address) if address.scope_id() != 0)
                || forbidden(ip)
                || (PRIVATE.iter().any(|range| range.contains(&ip))
                    && !private.iter().any(|range| range.contains(&ip)))
            {
                return None;
            }
            first.get_or_insert_with(|| SocketAddr::new(ip, address.port()));
        }
        first
    }
}

pub fn validate(endpoints: &[Endpoint], private_cidrs: &[String]) -> Result<(), Invalid> {
    if endpoints.len() > 64 || private_cidrs.len() > 32 {
        return Err(Invalid::Count);
    }
    let mut seen = BTreeSet::new();
    for endpoint in endpoints {
        endpoint.validate()?;
        if !seen.insert(endpoint) {
            return Err(Invalid::DuplicateEndpoint);
        }
    }
    let mut seen = BTreeSet::new();
    for raw in private_cidrs {
        let prefix: IpNet = raw.parse().map_err(|_| Invalid::Prefix)?;
        let (_, width) = raw.rsplit_once('/').ok_or(Invalid::Prefix)?;
        if width != prefix.prefix_len().to_string()
            || prefix.addr() != prefix.network()
            || !PRIVATE.iter().any(|range| {
                prefix.prefix_len() >= range.prefix_len() && range.contains(&prefix.addr())
            })
            || SPECIAL
                .iter()
                .any(|range| range.contains(&prefix.addr()) || prefix.contains(&range.addr()))
        {
            return Err(Invalid::Prefix);
        }
        if !seen.insert(raw) {
            return Err(Invalid::DuplicatePrefix);
        }
    }
    Ok(())
}

static PRIVATE: LazyLock<Vec<IpNet>> =
    LazyLock::new(|| prefixes(&["10.0.0.0/8", "172.16.0.0/12", "192.168.0.0/16", "fc00::/7"]));
static SPECIAL: LazyLock<Vec<IpNet>> = LazyLock::new(|| {
    prefixes(&[
        "0.0.0.0/8",
        "100.64.0.0/10",
        "168.63.129.16/32",
        "192.0.0.0/24",
        "192.0.2.0/24",
        "198.18.0.0/15",
        "198.51.100.0/24",
        "203.0.113.0/24",
        "240.0.0.0/4",
        "2001:db8::/32",
        "2002::/16",
        "64:ff9b::/96",
        "64:ff9b:1::/48",
        "2001::/32",
        "fd00:ec2::254/128",
    ])
});

fn prefixes(values: &[&str]) -> Vec<IpNet> {
    values
        .iter()
        .map(|value| value.parse().expect("fixed network prefix"))
        .collect()
}

fn forbidden(address: IpAddr) -> bool {
    address.is_unspecified()
        || address.is_loopback()
        || address.is_multicast()
        || match address {
            IpAddr::V4(address) => address.is_link_local() || address.is_broadcast(),
            IpAddr::V6(address) => address.is_unicast_link_local(),
        }
        || SPECIAL.iter().any(|range| range.contains(&address))
}

/// Public-only callers share the execution proxy's address restrictions.
pub fn public_address(address: IpAddr) -> bool {
    let address = address.to_canonical();
    !forbidden(address)
        && !PRIVATE.iter().any(|prefix| prefix.contains(&address))
        && !matches!(address, IpAddr::V6(ip) if ip.segments()[0] & 0xe000 != 0x2000)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn endpoint() -> Endpoint {
        Endpoint {
            scheme: "https".into(),
            host: "registry.example.com".into(),
            port: 443,
        }
    }

    #[test]
    fn validates_go_grant_shapes() {
        let endpoint = endpoint();
        for (host, expected) in [
            ("localhost", Invalid::ForbiddenHost),
            ("registry.localhost", Invalid::ForbiddenHost),
            ("metadata.google.internal", Invalid::ForbiddenHost),
            ("127.0.0.1", Invalid::Literal),
            ("registry", Invalid::Domain),
            ("registry.example.com.", Invalid::Label),
            ("*.example.com", Invalid::Label),
            ("Registry.example.com", Invalid::Endpoint),
        ] {
            let target = Endpoint {
                host: host.into(),
                ..endpoint.clone()
            };
            assert_eq!(validate(&[target], &[]), Err(expected), "{host}");
        }
        assert_eq!(
            validate(&[endpoint.clone(), endpoint], &[]),
            Err(Invalid::DuplicateEndpoint)
        );
        for cidr in [
            "10.0.0.1/8",
            "10.0.0.0/08",
            "::ffff:10.0.0.0/104",
            "172.0.0.0/8",
            "127.0.0.0/8",
            "fd00::/8",
            "fd00:ec2::/64",
            "fd00:ec2::254/128",
        ] {
            assert_eq!(
                validate(&[], &[cidr.into()]),
                Err(Invalid::Prefix),
                "{cidr}"
            );
        }
        assert!(validate(&[], &["10.0.0.0/8".into(), "fd01::/16".into()]).is_ok());
        assert_eq!(
            validate(&[], &["10.0.0.0/8".into(), "10.0.0.0/8".into()]),
            Err(Invalid::DuplicatePrefix)
        );
    }

    #[test]
    fn pins_first_address_only_if_every_answer_is_authorized() {
        let target = endpoint();
        let scope = Scope::new(
            vec![target.clone()],
            vec!["10.1.0.0/16".into(), "fd01::/16".into()],
        )
        .unwrap();
        let public = "93.184.215.14:443".parse().unwrap();
        for good in [
            "10.1.1.1:443",
            "[::ffff:10.1.2.3]:443",
            "[fd01::1]:443",
            "[2606:4700::1]:443",
        ] {
            assert_eq!(
                scope.checked_address(&target, [public, good.parse().unwrap()]),
                Some(public)
            );
        }
        for bad in [
            "10.2.0.1:443",
            "[fc00::1]:443",
            "[::ffff:127.0.0.1]:443",
            "169.254.169.254:443",
            "[fd00:ec2::254]:443",
            "[fe80::1%1]:443",
            "168.63.129.16:443",
            "100.64.0.1:443",
            "203.0.113.1:443",
            "[64:ff9b::808:808]:443",
            "93.184.215.14:80",
        ] {
            assert_eq!(
                scope.checked_address(&target, [public, bad.parse().unwrap()]),
                None,
                "{bad}"
            );
        }
        assert_eq!(scope.checked_address(&target, []), None);
        assert_eq!(scope.checked_address(&target, [public; 33]), None);
        assert_eq!(scope.checked_address(&target, [public; 32]), Some(public));
        let other_port = Endpoint { port: 80, ..target };
        assert_eq!(
            scope.checked_address(&other_port, ["93.184.215.14:80".parse().unwrap()]),
            None
        );
    }
}
