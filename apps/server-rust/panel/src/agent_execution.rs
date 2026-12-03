use crate::{
    harness::sessionstore::{Inspector, sqlite::SqliteInspector},
    task_records::hex_id,
    unix_http,
};
use axum::http::{Method, StatusCode};
use nix::fcntl::OFlag;
use serde_json::Value;
use std::{
    fs::OpenOptions,
    io::{self, Read},
    os::unix::fs::OpenOptionsExt,
    path::Path,
    time::Duration,
};
use tokio::{net::UnixStream, time::timeout};
use tokio_util::sync::CancellationToken;

#[cfg(test)]
mod tests;

const LABEL: &str = "elysian.agent.execution";
const IDENTITY: &str = "elysian.agent.execution.id";
const CONFIG_LIMIT: u64 = 32 << 20;

pub(crate) async fn confirm_stopped(root: &Path, socket: &Path) -> io::Result<()> {
    let local = root.to_owned();
    let configured =
        tokio::task::spawn_blocking(move || config_requires_recovery(&local)).await??;
    if !configured && !socket.try_exists()? {
        return Ok(());
    }
    sweep(socket).await
}

pub(crate) async fn recover_startup(root: &Path, socket: &Path) -> io::Result<()> {
    if socket.try_exists()? {
        return sweep(socket).await;
    }
    let root = root.to_owned();
    if tokio::task::spawn_blocking(move || config_requires_recovery(&root)).await?? {
        return Err(io::Error::other(
            "Docker 通道不可用，无法确认遗留执行容器已停止",
        ));
    }
    Ok(())
}

async fn sweep(socket: &Path) -> io::Result<()> {
    timeout(Duration::from_secs(30), remove_orphans(socket))
        .await
        .map_err(|_| io::Error::other("受管执行容器停止核对超时"))?
        .map_err(|error| io::Error::other(format!("受管执行容器停止未确认：{error}")))
}

fn config_requires_recovery(root: &Path) -> io::Result<bool> {
    let config = root.join("config/agent");
    if let Some(value) = read_config(&config.join("execution.json"))? {
        let profiles = value["profiles"]
            .as_array()
            .filter(|_| value["schema"] == 1)
            .ok_or_else(invalid)?;
        if !profiles.is_empty() {
            return Ok(true);
        }
    }
    if let Some(value) = read_config(&config.join("mcp-servers.json"))? {
        let servers = value["servers"]
            .as_array()
            .filter(|_| value["version"] == 1)
            .ok_or_else(invalid)?;
        if servers
            .iter()
            .any(|server| server["transport"] == "container-stdio" || !server["stdio"].is_null())
        {
            return Ok(true);
        }
    }
    let cancel = CancellationToken::new();
    let timer = cancel.clone();
    let (done, finished) = std::sync::mpsc::channel();
    std::thread::scope(|scope| {
        scope.spawn(move || {
            if let Err(std::sync::mpsc::RecvTimeoutError::Timeout) =
                finished.recv_timeout(Duration::from_secs(5))
            {
                timer.cancel();
            }
        });
        let result = SqliteInspector.preserve_facts(&root.join("data/harness.sqlite"), &cancel);
        let _ = done.send(());
        result
    })
}

fn read_config(path: &Path) -> io::Result<Option<Value>> {
    let file = match OpenOptions::new()
        .read(true)
        .custom_flags((OFlag::O_NOFOLLOW | OFlag::O_NONBLOCK).bits())
        .open(path)
    {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    if !file.metadata()?.is_file() {
        return Err(invalid());
    }
    let mut bytes = Vec::new();
    file.take(CONFIG_LIMIT + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > CONFIG_LIMIT {
        return Err(invalid());
    }
    serde_json::from_slice(&bytes)
        .map(Some)
        .map_err(|_| invalid())
}

fn invalid() -> io::Error {
    io::Error::other("Agent 执行配置或遗留资源身份无效")
}

fn execution_id(labels: &Value) -> io::Result<&str> {
    labels[IDENTITY]
        .as_str()
        .filter(|value| {
            (1..=128).contains(&value.len())
                && labels[LABEL] == "true"
                && value.as_bytes()[0].is_ascii_alphanumeric()
                && value
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || b"._:-".contains(&byte))
        })
        .ok_or_else(invalid)
}

async fn remove_orphans(socket: &Path) -> io::Result<()> {
    let filter = r#"%7B%22label%22%3A%5B%22elysian.agent.execution%3Dtrue%22%5D%7D"#;
    let list = get(socket, &format!("/containers/json?all=1&filters={filter}")).await?;
    for entry in list
        .as_array()
        .filter(|rows| rows.len() <= 128)
        .ok_or_else(invalid)?
    {
        let id = entry["Id"]
            .as_str()
            .filter(|id| hex_id(id))
            .ok_or_else(invalid)?;
        let identity = execution_id(&entry["Labels"])?;
        let inspect = format!("/containers/{id}/json");
        let actual = get(socket, &inspect).await?;
        if actual["Id"] != id || execution_id(&actual["Config"]["Labels"])? != identity {
            return Err(invalid());
        }
        remove(socket, &format!("/containers/{id}?force=1&v=1"), &inspect).await?;
    }
    let list = get(socket, &format!("/volumes?filters={filter}")).await?;
    if list.get("Volumes").is_some_and(Value::is_null) {
        return Ok(());
    }
    for entry in list["Volumes"]
        .as_array()
        .filter(|rows| rows.len() <= 128)
        .ok_or_else(invalid)?
    {
        let name = entry["Name"]
            .as_str()
            .filter(|name| {
                name.strip_prefix("elysian-agent-").is_some_and(|id| {
                    id.len() == 32
                        && id
                            .bytes()
                            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
                })
            })
            .ok_or_else(invalid)?;
        let identity = execution_id(&entry["Labels"])?;
        let path = format!("/volumes/{name}");
        let actual = get(socket, &path).await?;
        if actual["Name"] != name || execution_id(&actual["Labels"])? != identity {
            return Err(invalid());
        }
        remove(socket, &path, &path).await?;
    }
    Ok(())
}

async fn get(socket: &Path, path: &str) -> io::Result<Value> {
    let (status, bytes) = engine(socket, Method::GET, path).await?;
    if status != StatusCode::OK {
        return Err(io::Error::other(format!("Docker 查询返回 {status}")));
    }
    serde_json::from_slice(&bytes).map_err(io::Error::other)
}

async fn remove(socket: &Path, path: &str, inspect: &str) -> io::Result<()> {
    let (status, _) = engine(socket, Method::DELETE, path).await?;
    if !status.is_success() {
        return Err(io::Error::other(format!("Docker 删除返回 {status}")));
    }
    let (status, _) = engine(socket, Method::GET, inspect).await?;
    if status != StatusCode::NOT_FOUND {
        return Err(io::Error::other("Docker 删除后未确认资源已消失"));
    }
    Ok(())
}

async fn engine(
    socket: &Path,
    method: Method,
    path: &str,
) -> io::Result<(StatusCode, axum::body::Bytes)> {
    let stream = UnixStream::connect(socket).await?;
    unix_http::request(stream, method, &format!("/v1.41{path}"), 8 << 20)
        .await
        .map_err(|error| io::Error::other(format!("Docker 通信失败：{error:?}")))
}
