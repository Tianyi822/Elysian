use super::{RuntimeCatalog, registry};
use crate::{caddy, docker::Docker};
use rustls_pki_types::{CertificateDer, pem::PemObject};
use serde::Serialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    collections::HashSet,
    fmt::Write,
    path::{Path, PathBuf},
};

#[derive(Clone)]
pub(crate) struct Websites {
    registry: PathBuf,
    socket: PathBuf,
    docker: Docker,
    pub(crate) runtimes: RuntimeCatalog,
}

#[derive(Serialize)]
pub(crate) struct List {
    projects: Vec<Value>,
    proxy: Proxy,
}

#[derive(Serialize)]
struct Proxy {
    state: &'static str,
    detail: Option<String>,
}

pub(crate) enum Error {
    InvalidContainerId,
    NotFound(String),
    NoContainer,
    Failed(String),
}

impl Websites {
    pub(crate) fn new(root: &Path, socket: PathBuf, docker: Docker) -> Self {
        Self {
            registry: root.join("config/websites.json"),
            socket,
            docker,
            runtimes: RuntimeCatalog::new(root),
        }
    }

    pub(crate) fn available(&self) -> bool {
        self.docker.service().is_some()
    }

    async fn read_registry(&self) -> Result<Vec<registry::Record>, Error> {
        let path = self.registry.clone();
        tokio::task::spawn_blocking(move || registry::list(&path))
            .await
            .map_err(|_| Error::Failed("无法读取网站登记".into()))?
            .map_err(|error| Error::Failed(error.to_string()))
    }

    pub(crate) async fn logs(&self, id: &str) -> Result<Vec<String>, Error> {
        let row = self
            .read_registry()
            .await?
            .into_iter()
            .find(|row| row.id == id)
            .ok_or_else(|| Error::NotFound(id.into()))?;
        let container = row.container_id.as_deref().ok_or(Error::NoContainer)?;
        if !container_id(container) {
            return Err(Error::InvalidContainerId);
        }
        let docker = self.docker.service().expect("website service is available");
        let body = docker
            .container_log_tail(container)
            .await
            .map_err(|error| Error::Failed(error.to_string()))?;
        Ok(log_lines(&body))
    }

    pub(crate) async fn list(&self) -> Result<List, Error> {
        let docker = self.docker.service().expect("website service is available");
        let rows = self.read_registry().await?;
        let config = caddy::current_config(&self.socket).await;
        let fingerprints = config.as_ref().ok().map(fingerprints).unwrap_or_default();
        let routes = config
            .as_ref()
            .ok()
            .and_then(managed_routes)
            .unwrap_or_default();
        let mut expected = HashSet::new();
        let mut applied = HashSet::new();
        let mut projects = Vec::with_capacity(rows.len());
        for row in &rows {
            let mut running = false;
            let mut pid = None;
            if let Some(id) = &row.container_id {
                if !container_id(id) {
                    return Err(Error::InvalidContainerId);
                }
                let info = docker
                    .inspect_container(id)
                    .await
                    .map_err(|error| Error::Failed(error.to_string()))?;
                if let Some(info) = info {
                    running = info["State"]["Running"].as_bool().unwrap_or(false);
                    pid = info["State"]["Pid"]
                        .as_f64()
                        .filter(|pid| *pid > 0.0)
                        .map(|pid| pid as i64);
                }
            }
            let route_applied = if let Some(domain) = &row.domain
                && row.access_mode == "domain"
            {
                expected.insert(domain.as_str());
                let matched = site_applied(routes, domain, row.port);
                if matched {
                    applied.insert(domain.as_str());
                }
                matched
            } else {
                false
            };
            projects.push(project(row, running, pid, route_applied, &fingerprints));
        }
        let proxy = match config {
            Ok(_) => {
                let missing = expected.difference(&applied).count();
                Proxy {
                    state: "active",
                    detail: (missing > 0).then(|| format!("{missing} 个站点的路由未下发")),
                }
            }
            Err(error) => Proxy {
                state: "unavailable",
                detail: Some(error.detail()),
            },
        };
        Ok(List { projects, proxy })
    }
}

fn log_lines(mut body: &[u8]) -> Vec<String> {
    let mut stripped = Vec::with_capacity(body.len());
    while let Some((header, rest)) = body.split_first_chunk::<8>() {
        let size = u32::from_be_bytes(header[4..].try_into().unwrap()) as usize;
        let Some((payload, next)) = rest.split_at_checked(size) else {
            break;
        };
        stripped.extend_from_slice(payload);
        body = next;
    }
    stripped.extend_from_slice(body);
    elysian_go_compat::repair_utf8(&stripped)
        .split('\n')
        .filter(|line| !line.is_empty())
        .map(str::to_owned)
        .collect()
}

fn project(
    row: &registry::Record,
    running: bool,
    pid: Option<i64>,
    route_applied: bool,
    fingerprints: &HashSet<String>,
) -> Value {
    let certificate = row.certificate.as_ref().map(|cert| {
        json!({
            "issuer": cert.issuer,
            "notAfter": cert.not_after,
            "fingerprint256": cert.fingerprint256,
            "applied": fingerprints.contains(&cert.fingerprint256),
        })
    });
    let mut project = json!({
        "id":row.id, "kind":row.kind, "name":row.name, "pid":pid,
        "containerId":row.container_id, "port":row.port, "runtimeVersion":row.runtime_version,
        "rootDir":row.root_dir, "runState":if running { "running" } else { "stopped" },
        "accessMode":row.access_mode, "domain":row.domain, "routeApplied":route_applied,
        "expiryAt":row.expiry_at, "note":row.note, "certificate":certificate, "category":row.category,
        "deployCommand":row.deploy_command, "gitUrl":row.git_url,
        "traffic":{"todayMb":0,"totalGb":0},
    });
    if let Some(release) = &row.current_release {
        let mut release = json!(release);
        release["containerId"] = json!(row.container_id.as_deref().unwrap_or_default());
        release["containerName"] = json!(row.container_name.as_deref().unwrap_or_default());
        release["command"] = json!(row.deploy_command.as_deref().unwrap_or_default());
        project["currentRelease"] = release;
    }
    if let Some(release) = &row.previous_release {
        project["previousRelease"] = json!(release);
    }
    if !row.build_runtime_version.is_empty() {
        project["buildRuntimeVersion"] = json!(row.build_runtime_version);
    }
    if !row.deployment_target.is_empty() {
        project["deploymentTarget"] = json!(row.deployment_target);
    }
    project
}

fn container_id(id: &str) -> bool {
    id.len() == 64
        && id
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

fn managed_routes(config: &Value) -> Option<&[Value]> {
    let server = &config["apps"]["http"]["servers"]["elysian"];
    let listeners = server["listen"].as_array()?;
    if !listeners.iter().any(|item| item == ":443") || listeners.iter().any(|item| item == ":80") {
        return None;
    }
    server["routes"].as_array().map(Vec::as_slice)
}

fn site_applied(routes: &[Value], domain: &str, port: i64) -> bool {
    let mut matches = routes.iter().flat_map(|route| {
        route["match"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(move |matcher| {
                let hosts = matcher["host"].as_array()?;
                hosts
                    .iter()
                    .any(|host| host == domain)
                    .then_some((route, hosts))
            })
    });
    let Some((route, hosts)) = matches.next() else {
        return false;
    };
    if matches.next().is_some() || hosts.len() != 1 || route["match"].as_array().unwrap().len() != 1
    {
        return false;
    }
    let Some([handle]) = route["handle"].as_array().map(Vec::as_slice) else {
        return false;
    };
    let Some([upstream]) = handle["upstreams"].as_array().map(Vec::as_slice) else {
        return false;
    };
    handle["handler"] == "reverse_proxy" && upstream["dial"] == format!("127.0.0.1:{port}")
}

fn fingerprints(config: &Value) -> HashSet<String> {
    config["apps"]["tls"]["certificates"]["load_pem"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|row| fingerprint(row["certificate"].as_str()?))
        .collect()
}

fn fingerprint(pem: &str) -> Option<String> {
    const BEGIN: &str = "-----BEGIN CERTIFICATE-----";
    const END: &str = "-----END CERTIFICATE-----";
    let start = pem.find(BEGIN)?;
    let leaf = &pem[start..];
    let end = leaf.find(END)? + END.len();
    let der = CertificateDer::from_pem_slice(&leaf.as_bytes()[..end]).ok()?;
    webpki::anchor_from_trusted_cert(&der).ok()?;
    let mut value = String::with_capacity(95);
    for (index, byte) in Sha256::digest(der.as_ref()).iter().enumerate() {
        if index != 0 {
            value.push(':');
        }
        write!(&mut value, "{byte:02X}").expect("formatting certificate fingerprint");
    }
    Some(value)
}
