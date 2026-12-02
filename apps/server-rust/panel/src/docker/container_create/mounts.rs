use super::input::{Volume, absolute_path};
use crate::docker::{Error, Result};
use nix::{
    errno::Errno,
    fcntl::{OFlag, open, openat},
    sys::stat::{Mode, mkdirat},
};
use std::{
    fs, io,
    path::{Path, PathBuf},
};

pub(in crate::docker) struct Mount {
    pub(super) source: String,
    pub(super) target: String,
    ancestor: PathBuf,
    missing: Vec<String>,
}

impl Mount {
    pub(in crate::docker) fn plan(volume: Volume<'_>, mount_root: &str) -> Result<Self> {
        let root = absolute_path(mount_root, "挂载根")?;
        let source = absolute_path(volume.host, "宿主机挂载路径")?;
        if source == root {
            return Err(Error::invalid_request("不能将挂载根目录挂载进容器"));
        }
        if !source.starts_with(&format!("{root}/")) {
            return Err(Error::invalid_request(format!(
                "绑定挂载路径须位于 {root} 之下"
            )));
        }
        let mut ancestor = Path::new(&source);
        let root = Path::new(&root);
        let mut missing = Vec::new();
        let resolved = loop {
            match fs::canonicalize(ancestor) {
                Ok(path) => break path,
                Err(error) if error.kind() == io::ErrorKind::NotFound && ancestor != root => {
                    if fs::symlink_metadata(ancestor).is_ok_and(|info| info.is_symlink()) {
                        return Err(Error::invalid_request("挂载路径经过符号链接，已拒绝"));
                    }
                    missing.push(ancestor.file_name().unwrap().to_string_lossy().into_owned());
                    ancestor = ancestor.parent().unwrap();
                }
                Err(error) => return Err(path_error(error)),
            }
        };
        if !resolved.starts_with(root) {
            return Err(Error::invalid_request("挂载路径超出允许范围"));
        }
        missing.reverse();
        Ok(Self {
            source,
            target: volume.target,
            ancestor: resolved,
            missing,
        })
    }

    pub(in crate::docker) fn existing_source(self) -> Option<String> {
        self.missing.is_empty().then_some(self.source)
    }

    pub(super) fn prepare(&self) -> Result<()> {
        if !self.missing.is_empty() {
            let flags = OFlag::O_DIRECTORY | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC;
            let mut dir = open("/", flags, Mode::empty()).map_err(path_error)?;
            for component in self.ancestor.iter().skip(1) {
                dir = openat(&dir, component, flags, Mode::empty()).map_err(path_error)?;
            }
            for name in &self.missing {
                match mkdirat(&dir, name.as_str(), Mode::from_bits_truncate(0o755)) {
                    Ok(()) | Err(Errno::EEXIST) => {}
                    Err(error) => return Err(path_error(error)),
                }
                dir = openat(&dir, name.as_str(), flags, Mode::empty()).map_err(path_error)?;
            }
        }
        let expected = self
            .missing
            .iter()
            .fold(self.ancestor.clone(), |path, name| path.join(name));
        if fs::canonicalize(&self.source).map_err(path_error)? != expected {
            return Err(Error::invalid_request("挂载路径已变更，请重新提交"));
        }
        Ok(())
    }
}

fn path_error(error: impl std::fmt::Display) -> Error {
    Error::message(format!("解析宿主机挂载路径失败：{error}"))
}
