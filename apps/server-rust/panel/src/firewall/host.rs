use nix::{
    errno::Errno,
    fcntl::{Flock, FlockArg, OFlag},
};
use std::{
    fs::{File, OpenOptions},
    io,
    os::unix::fs::{MetadataExt, OpenOptionsExt},
    path::Path,
    time::Duration,
};
use tokio::{
    io::AsyncReadExt,
    time::{sleep, timeout},
};
use tokio_util::sync::CancellationToken;

pub(super) const LOCK: &str = "/run/elysian-docker-firewall.lock";
pub(super) const LIFECYCLE_LOCK: &str = "/run/elysian-docker-firewall-lifecycle.lock";
pub(super) const USER: &str = "/etc/ufw/user.rules";
pub(super) const BEFORE: &str = "/etc/ufw/before.rules";
pub(super) const BEFORE_V6: &str = "/etc/ufw/before6.rules";
pub(super) const CONF: &str = "/etc/ufw/ufw.conf";
pub(super) const DEFAULT: &str = "/etc/default/ufw";
pub(super) const MAX_TIME: Duration = Duration::from_secs(25);
const MAX_READ: u64 = 4 << 20;

pub(super) trait Host: Send + Sync {
    fn read(&self, path: &str) -> impl Future<Output = io::Result<String>> + Send;
    fn run(
        &self,
        binary: &str,
        args: &[&str],
        input: &str,
    ) -> impl Future<Output = io::Result<String>> + Send;

    fn write(&self, path: &Path, content: &str) -> impl Future<Output = io::Result<()>> + Send {
        async move {
            if path.starts_with("/proc") {
                return tokio::fs::write(path, content).await;
            }
            let (path, content) = (path.to_owned(), content.to_owned());
            tokio::task::spawn_blocking(move || {
                crate::atomic_file::atomic_write(&path, content.as_bytes())
            })
            .await?
        }
    }
}

#[derive(Clone, Copy, Default)]
pub(super) struct Linux;

impl Host for Linux {
    async fn read(&self, path: &str) -> io::Result<String> {
        let mut data = Vec::new();
        tokio::fs::File::open(path)
            .await?
            .take(MAX_READ + 1)
            .read_to_end(&mut data)
            .await?;
        if data.len() as u64 > MAX_READ {
            return Err(io::Error::other("防火墙配置文件超出读取限制"));
        }
        Ok(String::from_utf8_lossy(&data).into_owned())
    }

    async fn run(&self, binary: &str, args: &[&str], input: &str) -> io::Result<String> {
        crate::system_command::run(binary, args, input, "/root", MAX_TIME, MAX_READ).await
    }
}

pub(super) async fn lock(path: &str, stop: &CancellationToken) -> io::Result<Flock<File>> {
    let mut file = OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .mode(0o600)
        .custom_flags((OFlag::O_NOFOLLOW | OFlag::O_NONBLOCK).bits())
        .open(path)?;
    let info = file.metadata()?;
    if !info.is_file() || info.uid() != 0 || info.mode() & 0o077 != 0 || info.nlink() != 1 {
        return Err(io::Error::other(format!(
            "防火墙锁文件归属无法确认：{path}"
        )));
    }
    timeout(MAX_TIME, async {
        loop {
            if stop.is_cancelled() {
                return Err(io::ErrorKind::Interrupted.into());
            }
            match Flock::lock(file, FlockArg::LockExclusiveNonblock) {
                Ok(guard) => return Ok(guard),
                Err((pending, Errno::EWOULDBLOCK | Errno::EINTR)) => file = pending,
                Err((_, error)) => return Err(error.into()),
            }
            tokio::select! {
                _ = stop.cancelled() => return Err(io::ErrorKind::Interrupted.into()),
                _ = sleep(Duration::from_millis(50)) => (),
            }
        }
    })
    .await
    .map_err(|_| io::Error::other("等待防火墙系统锁超时"))?
}

pub(super) fn setting<'a>(text: &'a str, name: &str) -> &'a str {
    text.lines()
        .filter_map(|line| {
            let value = line.split('#').next().unwrap_or_default();
            let (key, value) = value.split_once('=')?;
            (key.trim() == name).then(|| value.trim().trim_matches(['\'', '"']))
        })
        .next_back()
        .unwrap_or_default()
}

pub(super) fn installed(root: &Path, unit: &str, expected: &str) -> io::Result<bool> {
    let info = match root.symlink_metadata() {
        Ok(info) => info,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error),
    };
    if !info.is_dir() || info.uid() != 0 || info.mode() & 0o777 != 0o700 {
        return Err(io::Error::other("Docker 防火墙目录归属无法确认"));
    }
    if trusted_content(&root.join(unit), expected)? {
        return Ok(true);
    }
    Err(io::Error::other("Docker 防火墙单元缺失"))
}

pub(super) fn trusted_file(path: &Path, max: u64) -> io::Result<File> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags((OFlag::O_NOFOLLOW | OFlag::O_NONBLOCK).bits())
        .open(path)?;
    let info = file.metadata()?;
    if !info.is_file()
        || info.uid() != 0
        || info.mode() & 0o022 != 0
        || info.nlink() != 1
        || info.len() > max
    {
        return Err(io::Error::other(format!(
            "Docker 防火墙文件归属无法确认：{}",
            path.display()
        )));
    }
    Ok(file)
}

pub(super) fn trusted_content(path: &Path, expected: &str) -> io::Result<bool> {
    let file = match trusted_file(path, 4096) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error),
    };
    let mut data = Vec::new();
    std::io::Read::read_to_end(&mut std::io::Read::take(file, 4097), &mut data)?;
    if data != expected.as_bytes() {
        return Err(io::Error::other(format!(
            "Docker 防火墙文件内容无法确认：{}",
            path.display()
        )));
    }
    Ok(true)
}
