use super::{Ingress, error, json_reply, read_json, same_origin};
use crate::{
    docker::{Docker, Mode, PublishedPort},
    firewall::{GuardStatus, Kind, Mutation, ScanChange, Service, guard_status},
    logs::AuditSummary,
    maintenance::Permit,
};
use axum::{
    extract::Request,
    http::{Method, StatusCode},
    response::Response,
};
use percent_encoding::percent_decode_str;
use serde::Serialize;
use serde_json::Value;

#[derive(Serialize)]
struct DockerPorts {
    inventory: &'static str,
    ports: Vec<PublishedPort>,
    guard: GuardStatus,
}

pub(super) async fn route(
    docker: Option<&Docker>,
    service: Option<&Service>,
    request: Request,
    path: &str,
    ingress: Ingress,
    permit: Option<Permit>,
) -> Response {
    let Some(docker) = docker.filter(|docker| docker.mode() != Mode::Demo) else {
        return error(
            StatusCode::SERVICE_UNAVAILABLE,
            "真实防火墙仅在 Docker 容器内可用",
        );
    };
    let method = request.method().clone();
    if !matches!(method, Method::GET | Method::HEAD) && !same_origin(request.headers(), ingress) {
        return error(StatusCode::FORBIDDEN, "请求来源不允许");
    }
    if method == Method::GET && path == "/docker-ports" {
        return docker_ports(docker).await;
    }
    let path = if path.is_empty() { "/" } else { path };
    let Some(service) = service else {
        return unknown(&method, path);
    };
    if method == Method::GET && path == "/scan" {
        return reply(service.scan_status().await);
    }
    if let Some(endpoint) = ScanEndpoint::from_path(&method, path) {
        let body = match read_json(request).await {
            Ok(body) => body,
            Err(response) => return *response,
        };
        let (change, summary) = endpoint.change(body);
        return with_summary(
            reply(service.mutate(Mutation::Scan(change), permit).await),
            summary,
        );
    }
    let endpoint = path.strip_prefix('/').unwrap_or(path);
    let (collection, id) = match endpoint.split_once('/') {
        Some((collection, id)) if !id.is_empty() && !id.contains('/') => (
            collection,
            Some(percent_decode_str(id).decode_utf8_lossy().into_owned()),
        ),
        _ => (endpoint, None),
    };
    let kind = match collection {
        "rules" => Some(Kind::Port),
        "ip-rules" => Some(Kind::Ip),
        "forwards" => Some(Kind::Forward),
        _ => None,
    };
    if method == Method::GET {
        let read = match path {
            "/" => Kind::Port,
            "/ip-rules" => Kind::Ip,
            "/forwards" => Kind::Forward,
            _ => return unknown(&method, path),
        };
        return reply(service.list(read).await);
    }

    let mut summary = None;
    let mutation = match (&method, path, kind, id) {
        (&Method::POST, "/sync", _, _) => Mutation::Sync,
        (&Method::DELETE, _, Some(kind), Some(id)) => Mutation::Delete(kind, id),
        (&Method::PUT, "/toggles", _, _) => {
            let body = match read_json(request).await {
                Ok(body) => body,
                Err(response) => return *response,
            };
            let state = |key| {
                if body[key] == true { "开" } else { "关" }
            };
            summary = Some(format!(
                "防火墙 {}，禁 Ping {}",
                state("firewallEnabled"),
                state("pingBlocked")
            ));
            Mutation::Toggles(body)
        }
        (&Method::POST, _, Some(kind), id @ None) | (&Method::PUT, _, Some(kind), id @ Some(_)) => {
            let body = match read_json(request).await {
                Ok(body) => body,
                Err(response) => return *response,
            };
            summary = rule_summary(kind, &body);
            Mutation::Upsert(kind, id, body)
        }
        _ => return unknown(&method, path),
    };
    with_summary(reply(service.mutate(mutation, permit).await), summary)
}

fn with_summary(mut response: Response, summary: Option<String>) -> Response {
    if let Some(summary) = summary {
        response.extensions_mut().insert(AuditSummary(summary));
    }
    response
}

enum ScanEndpoint {
    Toggle,
    Configure,
    Rule(String),
    Unblock,
}

impl ScanEndpoint {
    fn from_path(method: &Method, path: &str) -> Option<Self> {
        match (method, path) {
            (&Method::POST, "/scan/toggle") => Some(Self::Toggle),
            (&Method::PUT, "/scan/config") => Some(Self::Configure),
            (&Method::POST, "/scan/unblock") => Some(Self::Unblock),
            (&Method::PUT, _) => {
                let id = path.strip_prefix("/rules/")?.strip_suffix("/scan")?;
                (!id.is_empty() && !id.contains('/'))
                    .then(|| Self::Rule(percent_decode_str(id).decode_utf8_lossy().into_owned()))
            }
            _ => None,
        }
    }

    fn change(self, body: Value) -> (ScanChange, Option<String>) {
        match self {
            Self::Toggle => {
                let summary = if body["enabled"] == true {
                    "已开启"
                } else {
                    "已关闭"
                };
                (ScanChange::Toggle(body), Some(summary.into()))
            }
            Self::Configure => {
                let summary = (|| {
                    Some(format!(
                        "窗口 {}s，命中 {} 次，封禁 {}s",
                        body["windowSeconds"].as_number()?,
                        body["hitCount"].as_number()?,
                        body["banSeconds"].as_number()?
                    ))
                })();
                (ScanChange::Configure(body), summary)
            }
            Self::Rule(id) => {
                let state = if body["enabled"] == true {
                    "开"
                } else {
                    "关"
                };
                (ScanChange::Rule(id, body), Some(format!("防扫描：{state}")))
            }
            Self::Unblock => {
                let summary = body["ip"]
                    .as_str()
                    .map(str::trim)
                    .filter(|ip| !ip.is_empty())
                    .map(|ip| format!("IP {ip}"));
                (ScanChange::Unblock(body), summary)
            }
        }
    }
}

fn unknown(method: &Method, path: &str) -> Response {
    error(
        StatusCode::NOT_FOUND,
        &format!("未知防火墙端点：{method} {path}"),
    )
}

fn reply(result: Result<Value, crate::firewall::Error>) -> Response {
    match result {
        Ok(value) => json_reply(StatusCode::OK, value),
        Err(failure) => error(failure.status, &failure.message),
    }
}

fn rule_summary(kind: Kind, body: &Value) -> Option<String> {
    let field = |key: &str| value_text(&body[key]);
    let policy = || match body["policy"].as_str() {
        Some("allow") => Some("放行"),
        Some("deny") => Some("拒绝"),
        Some("limit") => Some("限连"),
        _ => None,
    };
    match kind {
        Kind::Port => {
            let protocol = if body["protocol"] == "udp" {
                "udp"
            } else {
                "tcp"
            };
            Some(format!("{protocol}/{} {}", field("port")?, policy()?))
        }
        Kind::Ip => Some(format!(
            "来源 {} {}",
            body["source"].as_str()?.trim(),
            policy()?
        )),
        Kind::Forward => Some(format!(
            "{} → {}:{}",
            field("port")?,
            body["targetHost"].as_str()?,
            field("targetPort")?
        )),
    }
}

fn value_text(value: &Value) -> Option<String> {
    match value {
        Value::Number(number) => Some(number.to_string()),
        Value::String(text) => Some(text.clone()),
        Value::Bool(value) => Some(value.to_string()),
        _ => None,
    }
}

async fn docker_ports(docker: &Docker) -> Response {
    let (ports, guard) = tokio::join!(
        docker.published_ports(),
        guard_status(docker.mode() == Mode::Host)
    );
    let (inventory, ports) = match ports {
        Ok(ports) => ("ready", ports),
        Err(_) => ("unavailable", Vec::new()),
    };
    json_reply(
        StatusCode::OK,
        DockerPorts {
            inventory,
            ports,
            guard,
        },
    )
}
