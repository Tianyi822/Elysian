use super::{Engine, Kind, LIST_TIMEOUT, MAX_JSON, encode_id, inventory::text, views};
use crate::{http::Ports, task_records::hex_id};
use axum::http::StatusCode;
use futures_util::{StreamExt, TryStreamExt, stream};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{collections::HashSet, io, net::IpAddr, path::Path, time::Duration};
use tokio::time::timeout;

#[derive(Clone, Debug, Deserialize, Serialize, Eq, Hash, PartialEq)]
#[serde(rename_all = "camelCase")]
pub(crate) struct PublishedPort {
    pub(crate) container_id: String,
    pub(crate) container_name: String,
    pub(crate) host_ip: String,
    pub(crate) host_port: u16,
    pub(crate) container_port: u16,
    pub(crate) protocol: String,
}

pub(super) fn inspect(id: &str, raw: &Value, configured: bool) -> io::Result<Vec<PublishedPort>> {
    if !hex_id(id) || raw["Id"] != id {
        return Err(io::Error::other("无法确认 Docker 容器身份"));
    }
    let (section, field) = if configured {
        ("HostConfig", "PortBindings")
    } else {
        ("NetworkSettings", "Ports")
    };
    let section = raw[section]
        .as_object()
        .ok_or_else(|| io::Error::other("无法确认 Docker 端口映射"))?;
    let Some(bindings) = section.get(field).filter(|value| !value.is_null()) else {
        return Ok(Vec::new());
    };
    let invalid = || io::Error::other("Docker 端口映射无效");
    let mut ports = Vec::new();
    for (key, rows) in bindings.as_object().ok_or_else(invalid)? {
        let (container_port, protocol) = views::port_key(key).map_err(io::Error::other)?;
        if rows.is_null() {
            continue;
        }
        for row in rows.as_array().ok_or_else(invalid)? {
            let (Some(ip), Some(raw_port)) = (row["HostIp"].as_str(), row["HostPort"].as_str())
            else {
                return Err(io::Error::other("Docker 宿主机端口绑定无效"));
            };
            if configured && matches!(raw_port, "" | "0") {
                continue;
            }
            let host_ip = if configured && ip.is_empty() {
                "".into()
            } else {
                address(ip)?
            };
            let host_port = raw_port
                .strip_prefix('+')
                .unwrap_or(raw_port)
                .parse::<u16>()
                .ok()
                .filter(|port| *port != 0)
                .ok_or_else(|| io::Error::other("Docker 宿主机端口绑定无效"))?;
            ports.push(PublishedPort {
                container_id: id.into(),
                container_name: String::new(),
                host_ip,
                host_port,
                container_port,
                protocol: protocol.into(),
            });
        }
    }
    Ok(ports)
}

fn address(raw: &str) -> io::Result<String> {
    raw.parse::<IpAddr>()
        .map(|ip| ip.to_string())
        .map_err(|_| io::Error::other("Docker 宿主机端口地址无效"))
}

pub(crate) async fn check_install_ports(socket: &Path, ports: Ports) -> io::Result<()> {
    match tokio::fs::metadata(socket).await {
        Ok(_) => (),
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(io::Error::other(format!("无法核对 Docker 端口：{error}"))),
    }
    Engine(socket.to_owned()).check_install_ports(ports).await
}

impl Engine {
    async fn check_install_ports(&self, ports: Ports) -> io::Result<()> {
        let invalid = || io::Error::other("无法核对 Docker 端口：容器清单无效");
        let response = timeout(LIST_TIMEOUT, self.json(Kind::Container.list(), MAX_JSON))
            .await
            .map_err(|_| io::Error::other("无法核对 Docker 端口：读取容器清单超时"))?
            .map_err(|error| io::Error::other(format!("无法核对 Docker 端口：{error}")))?;
        let rows = response
            .value
            .as_array()
            .filter(|rows| response.status == StatusCode::OK && rows.len() <= super::MAX_LIST)
            .ok_or_else(invalid)?;
        let selected = [ports.frontend_port, ports.backend_port];
        let mut ids = HashSet::with_capacity(rows.len());
        for row in rows {
            let id = text(&row["Id"]);
            if !hex_id(id) || !ids.insert(id) {
                return Err(invalid());
            }
            if !row["Ports"].is_null() {
                for mapping in row["Ports"].as_array().ok_or_else(invalid)? {
                    let mapping = mapping.as_object().ok_or_else(invalid)?;
                    let port = mapping.get("PublicPort").filter(|value| !value.is_null());
                    let port = port
                        .map(|value| value.as_i64().ok_or_else(invalid))
                        .transpose()?;
                    if let Some(port) = port
                        .and_then(|port| u16::try_from(port).ok())
                        .filter(|port| selected.contains(port))
                    {
                        return Err(io::Error::other(format!("端口 {port} 已被容器或网站占用")));
                    }
                }
            }
        }
        stream::iter(ids)
            .map(|id| async move {
                let detail = self.port_detail(id, LIST_TIMEOUT).await?;
                for binding in inspect(id, &detail, true)? {
                    if selected.contains(&binding.host_port) {
                        return Err(io::Error::other(format!(
                            "端口 {} 已由容器预留",
                            binding.host_port
                        )));
                    }
                }
                Ok(())
            })
            .buffer_unordered(super::INSPECT_CONCURRENCY)
            .try_for_each(|()| async { Ok(()) })
            .await
    }

    async fn port_detail(&self, id: &str, wait: Duration) -> io::Result<Value> {
        let response = timeout(
            wait,
            self.json(&format!("/containers/{}/json", encode_id(id)), MAX_JSON),
        )
        .await
        .map_err(|_| io::Error::other("无法核实容器端口"))?
        .map_err(io::Error::other)?;
        if response.status != StatusCode::OK {
            return Err(io::Error::other("无法核实容器端口"));
        }
        Ok(response.value)
    }

    pub(crate) async fn running_ports(&self) -> io::Result<Vec<PublishedPort>> {
        let response = timeout(LIST_TIMEOUT, self.json("/containers/json", MAX_JSON))
            .await
            .map_err(|_| io::Error::other("Docker Engine 无法返回容器清单"))?
            .map_err(io::Error::other)?;
        if response.status != StatusCode::OK {
            return Err(io::Error::other("Docker Engine 无法返回容器清单"));
        }
        #[derive(Deserialize)]
        #[serde(rename_all = "PascalCase")]
        struct Entry {
            id: String,
            #[serde(default)]
            names: Option<Vec<String>>,
            #[serde(default)]
            ports: Option<Vec<Port>>,
        }
        #[derive(Deserialize)]
        #[serde(rename_all = "PascalCase")]
        struct Port {
            public_port: Option<u16>,
            private_port: u16,
            #[serde(rename = "IP", default)]
            ip: String,
            #[serde(rename = "Type")]
            protocol: String,
        }
        let rows: Vec<Entry> = serde_json::from_value(response.value)?;
        if rows.len() > super::MAX_LIST {
            return Err(io::Error::other("Docker 容器清单超过上限"));
        }
        let mut ports = Vec::new();
        let mut seen = HashSet::new();
        for row in rows {
            let name = row
                .names
                .as_ref()
                .and_then(|names| names.first())
                .map_or(row.id.as_str(), |name| {
                    name.strip_prefix('/').unwrap_or(name)
                });
            for port in row.ports.into_iter().flatten() {
                let Some(host_port) = port.public_port.filter(|port| *port != 0) else {
                    continue;
                };
                if !hex_id(&row.id)
                    || name.is_empty()
                    || port.private_port == 0
                    || port.protocol.is_empty()
                {
                    return Err(io::Error::other("Docker 返回了无效的宿主机端口绑定"));
                }
                let binding = PublishedPort {
                    container_id: row.id.clone(),
                    container_name: name.into(),
                    host_ip: address(&port.ip)?,
                    host_port,
                    container_port: port.private_port,
                    protocol: port.protocol,
                };
                if seen.insert(binding.clone()) {
                    ports.push(binding);
                }
            }
        }
        ports.sort_by(|left, right| {
            (
                left.host_port,
                &left.protocol,
                &left.host_ip,
                &left.container_id,
                left.container_port,
            )
                .cmp(&(
                    right.host_port,
                    &right.protocol,
                    &right.host_ip,
                    &right.container_id,
                    right.container_port,
                ))
        });
        Ok(ports)
    }

    pub(crate) async fn firewall_inventory(
        &self,
        with_bindings: bool,
    ) -> io::Result<(HashSet<String>, Vec<PublishedPort>)> {
        let response = timeout(LIST_TIMEOUT, self.json(Kind::Container.list(), MAX_JSON))
            .await
            .map_err(|_| io::Error::other("无法确认完整 Docker 容器清单"))?
            .map_err(io::Error::other)?;
        let rows = response
            .value
            .as_array()
            .filter(|rows| response.status == StatusCode::OK && rows.len() <= super::MAX_LIST)
            .ok_or_else(|| io::Error::other("Docker 容器清单无效"))?;
        let mut ids = HashSet::with_capacity(rows.len());
        for row in rows {
            let id = text(&row["Id"]);
            if !hex_id(id) || !ids.insert(id.to_owned()) {
                return Err(io::Error::other("Docker 容器清单身份无效"));
            }
        }
        let bindings = if with_bindings {
            stream::iter(ids.clone())
                .map(|id| async move {
                    let detail = self.port_detail(&id, Duration::from_secs(30)).await?;
                    let mut bindings = inspect(&id, &detail, true)?;
                    bindings.extend(inspect(&id, &detail, false)?);
                    Ok::<_, io::Error>(bindings)
                })
                .buffer_unordered(super::INSPECT_CONCURRENCY)
                .try_fold(Vec::new(), |mut all, bindings| async {
                    all.extend(bindings);
                    Ok(all)
                })
                .await?
        } else {
            Vec::new()
        };
        Ok((ids, bindings))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use tokio::{
        io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
        net::UnixListener,
    };

    #[tokio::test]
    async fn install_preflight_detects_stopped_container_port_reservations() {
        let dir = Path::new("/tmp").join(format!(
            "ely-ports-{}",
            crate::random_id::uuid_v4().unwrap()
        ));
        tokio::fs::create_dir(&dir).await.unwrap();
        let path = dir.join("d.sock");
        let socket = UnixListener::bind(&path).unwrap();
        let id = "d".repeat(64);
        let fixture = tokio::spawn(async move {
            for (route, body) in [
                (
                    "/v1.41/containers/json?all=1".to_owned(),
                    json!([{"Id":id,"Ports":[]}]),
                ),
                (
                    format!("/v1.41/containers/{id}/json"),
                    json!({
                        "Id": id, "State":{"Running":false},
                        "HostConfig":{"PortBindings":{"80/tcp":[{"HostIp":"","HostPort":"48101"}]}}
                    }),
                ),
            ] {
                let (stream, _) = socket.accept().await.unwrap();
                let mut request = BufReader::new(stream);
                let mut line = String::new();
                request.read_line(&mut line).await.unwrap();
                assert_eq!(line.split_whitespace().nth(1), Some(route.as_str()));
                loop {
                    line.clear();
                    if request.read_line(&mut line).await.unwrap() == 0 || line == "\r\n" {
                        break;
                    }
                }
                let body = body.to_string();
                request.into_inner().write_all(format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                ).as_bytes()).await.unwrap();
            }
        });
        let result = check_install_ports(
            &path,
            Ports {
                frontend_port: 48100,
                backend_port: 48101,
            },
        )
        .await;
        tokio::fs::remove_dir_all(dir).await.unwrap();
        let error = result.unwrap_err().to_string();
        assert!(error.contains("48101 已由容器预留"), "{error}");
        fixture.await.unwrap();
    }
}
