use crate::{Result, file_error};
use nix::errno::Errno;
use std::{
    fs,
    os::unix::fs::{FileTypeExt, MetadataExt},
    path::Path,
    time::Duration,
};
use tokio::net::UnixStream;

pub(super) fn path_character(ch: u8) -> bool {
    ch.is_ascii_alphanumeric() || matches!(ch, b'_' | b'.' | b'/' | b'-')
}

pub(super) fn validate(value: &str) -> Result<&str> {
    if value.len() <= 1
        || !value.starts_with('/')
        || !value.bytes().all(path_character)
        || value.contains("/../")
        || value.ends_with("/..")
    {
        return Err(
            "管理 socket 必须是无空白、冒号、引号及控制字符的绝对路径，且不得包含 .. 路径段".into(),
        );
    }
    Ok(value)
}

pub(super) async fn remove_stale(value: &str) -> Result<()> {
    let path = Path::new(validate(value)?);
    for current in path
        .ancestors()
        .take_while(|current| *current != Path::new("/"))
    {
        match fs::symlink_metadata(current) {
            Ok(info) if info.is_symlink() => return Err("残留 socket 路径不能经过符号链接".into()),
            Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
                return Err(file_error("lstat", &current.to_string_lossy(), error));
            }
            _ => {}
        }
    }
    let before = match fs::symlink_metadata(path) {
        Ok(info) => info,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(file_error("lstat", value, error)),
    };
    if !before.file_type().is_socket() || before.uid() != 0 || before.nlink() != 1 {
        return Err("残留路径不是 root 所有的独立 Unix socket，拒绝清理".into());
    }
    match tokio::time::timeout(Duration::from_secs(1), UnixStream::connect(path)).await {
        Ok(Ok(_)) => return Err("socket 仍有监听者，拒绝删除".into()),
        Ok(Err(error)) if error.raw_os_error() == Some(Errno::ECONNREFUSED as i32) => {}
        _ => return Err("socket 未明确拒绝连接，保留现场".into()),
    }
    let after = match fs::symlink_metadata(path) {
        Ok(info) => info,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(file_error("lstat", value, error)),
    };
    if !after.file_type().is_socket()
        || after.uid() != 0
        || after.dev() != before.dev()
        || after.ino() != before.ino()
    {
        return Err("socket 身份已改变，拒绝删除".into());
    }
    fs::remove_file(path).map_err(|error| file_error("remove", value, error))?;
    Ok(())
}
