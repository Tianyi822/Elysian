use super::{FailureKind, Lifetime, Profile, Result, archive::Bundle};
use futures_util::TryStreamExt;
use http_body_util::{BodyExt, Full, Limited, StreamBody, combinators::UnsyncBoxBody};
use hyper::{
    Method, Request, StatusCode,
    body::{Bytes, Frame, Incoming},
    header,
};
use hyper_util::rt::TokioIo;
use percent_encoding::{NON_ALPHANUMERIC, utf8_percent_encode};
use serde_json::{Value, json};
use std::{collections::BTreeMap, io, path::PathBuf, time::Duration};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::UnixStream,
    time::timeout,
};
use tokio_util::io::{ReaderStream, SyncIoBridge};
use tokio_util::task::AbortOnDropHandle;

const API: &str = "/v1.41";
const ENGINE_LIMIT: usize = 1 << 20;
const REQUEST_TIMEOUT: Duration = Duration::from_secs(15);
pub(super) const MANAGED: &str = "elysian.agent.execution";
pub(super) const IDENTITY: &str = "elysian.agent.execution.id";

pub(super) fn valid_profile(profile: &Profile) -> bool {
    digest_image(&profile.image)
        && (Duration::from_secs(1)..=Duration::from_secs(300)).contains(&profile.timeout)
        && (1..=1000).contains(&profile.cpu_millis)
        && (1..=512 << 20).contains(&profile.memory_bytes)
        && (1..=128).contains(&profile.pids)
}

pub(super) fn digest_image(image: &str) -> bool {
    image.rsplit_once("@").is_some_and(|(name, digest)| {
        name.as_bytes()
            .first()
            .is_some_and(u8::is_ascii_alphanumeric)
            && name
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b"._:/-".contains(&byte))
            && valid_digest(digest)
    })
}

pub(super) fn valid_digest(digest: &str) -> bool {
    digest.strip_prefix("sha256:").is_some_and(object_id)
}

fn object_id(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
}

#[derive(Clone)]
pub(super) struct Docker(PathBuf);

type Body = UnsyncBoxBody<Bytes, io::Error>;

pub(super) struct Response {
    pub(super) status: StatusCode,
    body: Incoming,
    _connection: AbortOnDropHandle<()>,
}

impl Response {
    pub(super) async fn chunk(&mut self) -> Result<Option<Bytes>> {
        while let Some(frame) = self.body.frame().await {
            if let Ok(data) = frame.map_err(|_| FailureKind::Engine)?.into_data() {
                return Ok(Some(data));
            }
        }
        Ok(None)
    }
}

impl Docker {
    pub(super) fn new(socket: PathBuf) -> Self {
        Self(socket)
    }

    pub(super) async fn json(
        &self,
        method: Method,
        path: &str,
        value: Option<Value>,
    ) -> Result<(StatusCode, Bytes)> {
        let bytes = value.map(|body| body.to_string()).unwrap_or_default();
        let body = Full::new(Bytes::from(bytes))
            .map_err(|never| match never {})
            .boxed_unsync();
        timeout(
            REQUEST_TIMEOUT,
            self.request(method, path, "application/json", body),
        )
        .await
        .map_err(|_| FailureKind::Engine)?
    }

    async fn request(
        &self,
        method: Method,
        path: &str,
        content_type: &'static str,
        body: Body,
    ) -> Result<(StatusCode, Bytes)> {
        let response = self.exchange(method, path, content_type, body).await?;
        let status = response.status;
        let body = Limited::new(response.body, ENGINE_LIMIT)
            .collect()
            .await
            .map_err(|_| FailureKind::Engine)?
            .to_bytes();
        Ok((status, body))
    }

    pub(super) async fn pull(&self, path: &str) -> Result<Response> {
        let body = Full::new(Bytes::new())
            .map_err(|never| match never {})
            .boxed_unsync();
        self.exchange(Method::POST, path, "application/json", body)
            .await
    }

    async fn exchange(
        &self,
        method: Method,
        path: &str,
        content_type: &'static str,
        body: Body,
    ) -> Result<Response> {
        let socket = UnixStream::connect(&self.0)
            .await
            .map_err(|_| FailureKind::Engine)?;
        let request = Request::builder()
            .method(method)
            .uri(format!("{API}{path}"))
            .header(header::HOST, "localhost")
            .header(header::CONNECTION, "close")
            .header(header::CONTENT_TYPE, content_type)
            .body(body)
            .map_err(|_| FailureKind::Engine)?;
        let (mut sender, connection) = hyper::client::conn::http1::handshake(TokioIo::new(socket))
            .await
            .map_err(|_| FailureKind::Engine)?;
        let driver = AbortOnDropHandle::new(tokio::spawn(async {
            let _ = connection.await;
        }));
        let response = sender
            .send_request(request)
            .await
            .map_err(|_| FailureKind::Engine)?;
        Ok(Response {
            status: response.status(),
            body: response.into_body(),
            _connection: driver,
        })
    }

    async fn upload(&self, id: &str, bundle: Bundle, lifetime: &Lifetime) -> Result<()> {
        let (reader, writer) = tokio::io::duplex(64 << 10);
        let writer = SyncIoBridge::new(writer);
        let build = tokio::task::spawn_blocking(move || bundle.write(writer));
        let body = StreamBody::new(ReaderStream::new(reader).map_ok(Frame::data)).boxed_unsync();
        let path = format!("/containers/{id}/archive?path=/bundle");
        let response = lifetime
            .run(async {
                timeout(
                    Duration::from_secs(60),
                    self.request(Method::PUT, &path, "application/x-tar", body),
                )
                .await
                .map_err(|_| FailureKind::Engine)?
            })
            .await;
        let archive = build.await.map_err(|_| FailureKind::Archive)?;
        let (status, _) = response?;
        if !status.is_success() {
            return Err(FailureKind::Engine.into());
        }
        archive
    }

    async fn attach(&self, id: &str) -> Result<BufReader<UnixStream>> {
        timeout(REQUEST_TIMEOUT, async {
            let mut socket = UnixStream::connect(&self.0).await?;
            let request = format!(
                "POST {API}/containers/{id}/attach?stream=1&stdin=1&stdout=1&stderr=1 HTTP/1.1\r\nHost: localhost\r\nConnection: Upgrade\r\nUpgrade: tcp\r\nContent-Length: 0\r\n\r\n"
            );
            socket.write_all(request.as_bytes()).await?;
            let mut socket = BufReader::new(socket);
            let mut head = Vec::new();
            let mut bounded = (&mut socket).take(16 << 10);
            loop {
                let previous = head.len();
                let read = bounded.read_until(b'\n', &mut head).await?;
                if read == 0 {
                    return Err(io::ErrorKind::UnexpectedEof.into());
                }
                if &head[previous..] == b"\r\n" {
                    break;
                }
            }
            let mut headers = [httparse::EMPTY_HEADER; 64];
            let mut response = httparse::Response::new(&mut headers);
            let parsed = response.parse(&head).map_err(io::Error::other)?;
            if !parsed.is_complete() || !matches!(response.code, Some(101 | 200)) {
                return Err(io::ErrorKind::InvalidData.into());
            }
            Ok::<_, io::Error>(socket)
        })
        .await
        .map_err(|_| FailureKind::Engine)?
        .map_err(|_| FailureKind::Engine.into())
    }
}

pub(super) struct Resources<'a> {
    docker: Docker,
    labels: &'a BTreeMap<&'static str, String>,
    volume: Option<String>,
    helper: Option<String>,
    container: Option<String>,
    creation_unconfirmed: bool,
}

impl<'a> Resources<'a> {
    pub(super) fn new(docker: Docker, labels: &'a BTreeMap<&'static str, String>) -> Self {
        Self {
            docker,
            labels,
            volume: None,
            helper: None,
            container: None,
            creation_unconfirmed: false,
        }
    }

    pub(super) async fn inspect_image(&self, profile: &Profile) -> Result<()> {
        let path = format!(
            "/images/{}/json",
            utf8_percent_encode(&profile.image, NON_ALPHANUMERIC)
        );
        let (status, bytes) = self.docker.json(Method::GET, &path, None).await?;
        if status != StatusCode::OK {
            return Err(FailureKind::Engine.into());
        }
        let image: Value = serde_json::from_slice(&bytes).map_err(|_| FailureKind::Engine)?;
        let volumes = &image["Config"]["Volumes"];
        let platform = image["Architecture"]
            .as_str()
            .map(|arch| format!("linux/{arch}"));
        if image["Os"] != "linux"
            || !(volumes.is_null() || volumes.as_object().is_some_and(|value| value.is_empty()))
            || profile
                .platform
                .as_ref()
                .is_some_and(|expected| Some(expected) != platform.as_ref())
        {
            return Err(FailureKind::Image.into());
        }
        Ok(())
    }

    pub(super) async fn prepare(
        &mut self,
        lifetime: &Lifetime,
        image: &str,
        bundle: Bundle,
    ) -> Result<()> {
        let mut random = [0; 16];
        getrandom::fill(&mut random).map_err(|_| FailureKind::Engine)?;
        let name = format!(
            "elysian-agent-{}",
            random
                .into_iter()
                .map(|byte| format!("{byte:02x}"))
                .collect::<String>(),
        );
        let body = json!({"Name":name,"Driver":"local","Labels":self.labels});
        let receipt = self
            .create_object(lifetime, "/volumes/create", body)
            .await?;
        if receipt["Name"] != name || !self.matches(&receipt["Labels"]) {
            return Err(FailureKind::Engine.into());
        }
        self.volume = Some(name.clone());
        self.creation_unconfirmed = false;

        let host = host_config(512 << 20, 1000, 128, &name, false, &[]);
        let body = json!({
            "Image": image,
            "User": "65532:65532",
            "Labels": self.labels,
            "NetworkDisabled": true,
            "Healthcheck": {"Test":["NONE"]},
            "HostConfig": host,
        });
        let id = self.create_container(lifetime, body).await?;
        self.helper = Some(id.clone());
        self.docker.upload(&id, bundle, lifetime).await?;
        lifetime.run(self.remove_container(&id)).await?;
        self.helper = None;
        Ok(())
    }

    pub(super) async fn create(
        &mut self,
        lifetime: &Lifetime,
        profile: &Profile,
        script: bool,
        directories: &[super::DirectoryGrant],
    ) -> Result<String> {
        let mut host = host_config(
            profile.memory_bytes,
            profile.cpu_millis,
            profile.pids,
            self.volume.as_deref().ok_or(FailureKind::Engine)?,
            true,
            directories,
        );
        host["Tmpfs"] = json!({"/tmp":"rw,nosuid,nodev,noexec,size=67108864,mode=1777"});
        let workdir = if script {
            host["Tmpfs"]["/workspace"] =
                json!("rw,nosuid,nodev,size=134217728,mode=0700,uid=65532,gid=65532");
            "/workspace"
        } else {
            "/tmp"
        };
        let body = json!({
            "Image": profile.image,
            "User": "65532:65532",
            "WorkingDir": workdir,
            "Entrypoint": ["/bundle/elysian/supervisor"],
            "Cmd": ["agent-exec-supervisor"],
            "Env": ["PATH=/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin",
                "HOME=/tmp", "TMPDIR=/tmp"],
            "Labels": self.labels,
            "OpenStdin": true,
            "StdinOnce": false,
            "AttachStdin": true,
            "AttachStdout": true,
            "AttachStderr": true,
            "Tty": false,
            "StopSignal": "SIGKILL",
            "Healthcheck": {"Test":["NONE"]},
            "HostConfig": host,
        });
        let id = self.create_container(lifetime, body).await?;
        self.container = Some(id.clone());
        Ok(id)
    }

    async fn create_container(&mut self, lifetime: &Lifetime, body: Value) -> Result<String> {
        let receipt = self
            .create_object(lifetime, "/containers/create", body)
            .await?;
        let id = receipt["Id"]
            .as_str()
            .filter(|id| object_id(id))
            .ok_or(FailureKind::Engine)?;
        self.creation_unconfirmed = false;
        Ok(id.into())
    }

    async fn create_object(
        &mut self,
        lifetime: &Lifetime,
        path: &str,
        body: Value,
    ) -> Result<Value> {
        let (status, bytes) = lifetime
            .run(async {
                self.creation_unconfirmed = true;
                self.docker.json(Method::POST, path, Some(body)).await
            })
            .await?;
        if !status.is_success() {
            if status.is_client_error() {
                self.creation_unconfirmed = false;
            }
            return Err(FailureKind::Engine.into());
        }
        serde_json::from_slice(&bytes).map_err(|_| FailureKind::Engine.into())
    }

    pub(super) async fn attach(&self, id: &str) -> Result<BufReader<UnixStream>> {
        self.docker.attach(id).await
    }

    pub(super) async fn start(&self, id: &str) -> Result<()> {
        let (status, _) = self
            .docker
            .json(Method::POST, &format!("/containers/{id}/start"), None)
            .await?;
        if status != StatusCode::NO_CONTENT {
            return Err(FailureKind::Engine.into());
        }
        Ok(())
    }

    pub(super) async fn cleanup(&self) -> Result<()> {
        for id in [&self.container, &self.helper].into_iter().flatten() {
            self.remove_container(id).await?;
        }
        if let Some(name) = &self.volume {
            let path = format!("/volumes/{name}");
            self.remove(&path, &path, "Name", name, "/Labels").await?;
        }
        if self.creation_unconfirmed {
            return Err(FailureKind::StopUnconfirmed.into());
        }
        Ok(())
    }

    async fn remove_container(&self, id: &str) -> Result<()> {
        self.remove(
            &format!("/containers/{id}/json"),
            &format!("/containers/{id}?force=1&v=1"),
            "Id",
            id,
            "/Config/Labels",
        )
        .await
    }

    async fn remove(
        &self,
        inspect: &str,
        removal: &str,
        key: &str,
        identity: &str,
        labels: &str,
    ) -> Result<()> {
        let (status, bytes) = self.docker.json(Method::GET, inspect, None).await?;
        if status == StatusCode::NOT_FOUND {
            return Ok(());
        }
        let actual: Value = serde_json::from_slice(&bytes).map_err(|_| FailureKind::Engine)?;
        if status != StatusCode::OK
            || actual[key] != identity
            || !actual
                .pointer(labels)
                .is_some_and(|labels| self.matches(labels))
        {
            return Err(FailureKind::StopUnconfirmed.into());
        }
        let (status, _) = self.docker.json(Method::DELETE, removal, None).await?;
        if !status.is_success() && status != StatusCode::NOT_FOUND {
            return Err(FailureKind::StopUnconfirmed.into());
        }
        let (status, _) = self.docker.json(Method::GET, inspect, None).await?;
        if status != StatusCode::NOT_FOUND {
            return Err(FailureKind::StopUnconfirmed.into());
        }
        Ok(())
    }

    fn matches(&self, labels: &Value) -> bool {
        self.labels
            .iter()
            .all(|(key, expected)| labels[*key] == *expected)
    }
}

fn host_config(
    memory: u64,
    cpu: u32,
    pids: u32,
    volume: &str,
    readonly: bool,
    directories: &[super::DirectoryGrant],
) -> Value {
    let mut mounts = vec![json!({"Type":"volume","Source":volume,"Target":"/bundle",
        "ReadOnly":readonly,"VolumeOptions":{"NoCopy":true}})];
    mounts.extend(directories.iter().enumerate().map(|(index, grant)| {
        json!({
            "Type":"bind", "Source":grant.path, "Target":format!("/grants/{index}"),
            "ReadOnly":grant.read_only(), "BindOptions":{"Propagation":"rprivate"}
        })
    }));
    json!({
        "NetworkMode": "none",
        "ReadonlyRootfs": true,
        "Privileged": false,
        "CapDrop": ["ALL"],
        "SecurityOpt": ["no-new-privileges:true"],
        "Memory": memory,
        "MemorySwap": memory,
        "NanoCpus": u64::from(cpu) * 1_000_000,
        "PidsLimit": pids,
        "Binds": [],
        "Mounts": mounts,
        "RestartPolicy": {"Name":"no"},
        "LogConfig": {"Type":"none"},
    })
}

#[cfg(test)]
#[test]
fn docker_mounts_follow_approval_order_and_access_modes() {
    use super::{DirectoryAccess, DirectoryGrant};
    let directories = [
        DirectoryGrant {
            path: "/srv/readonly".into(),
            access: DirectoryAccess::Ro,
        },
        DirectoryGrant {
            path: "/srv/writable".into(),
            access: DirectoryAccess::Rw,
        },
    ];
    let host = host_config(256 << 20, 500, 64, "bundle", true, &directories);
    assert_eq!(host["NetworkMode"], "none");
    assert_eq!(host["Binds"], json!([]));
    assert_eq!(
        host["Mounts"],
        json!([
            {"Type":"volume","Source":"bundle","Target":"/bundle","ReadOnly":true,"VolumeOptions":{"NoCopy":true}},
            {"Type":"bind","Source":"/srv/readonly","Target":"/grants/0","ReadOnly":true,"BindOptions":{"Propagation":"rprivate"}},
            {"Type":"bind","Source":"/srv/writable","Target":"/grants/1","ReadOnly":false,"BindOptions":{"Propagation":"rprivate"}}
        ])
    );
}
