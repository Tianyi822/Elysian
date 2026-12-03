use crate::mcp::{Error, Result, clean};
use elysian_execution::network::{self, Endpoint, Scope};
use serde::{Deserialize, Serialize};
use std::collections::HashSet;

#[derive(Clone, Default, Deserialize, Serialize)]
#[serde(default, rename_all = "camelCase", deny_unknown_fields)]
pub(super) struct Access {
    directories: Option<Vec<Directory>>,
    network: Option<Vec<Endpoint>>,
    private_cidrs: Option<Vec<String>>,
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Directory {
    path: String,
    access: String,
}

const SYSTEM: &[&str] = &[
    "/etc",
    "/proc",
    "/sys",
    "/dev",
    "/run",
    "/root",
    "/usr",
    "/bin",
    "/sbin",
    "/lib",
    "/lib64",
    "/boot",
    "/var/run",
    "/var/log",
    "/var/cache",
    "/var/spool",
    "/var/lib/docker",
    "/var/lib/containerd",
    "/var/lib/elysian",
    "/var/lib/apt",
    "/var/lib/dpkg",
    "/var/lib/systemd",
];

impl Access {
    pub(super) fn execution_directories(
        &self,
    ) -> Result<Vec<elysian_execution::engine::DirectoryGrant>> {
        self.directories
            .as_deref()
            .unwrap_or_default()
            .iter()
            .map(|directory| super::execution_directory(&directory.path, &directory.access))
            .collect()
    }

    pub(super) fn execution_network(&self) -> Result<Scope> {
        Scope::new(
            self.network.clone().unwrap_or_default(),
            self.private_cidrs.clone().unwrap_or_default(),
        )
        .map_err(|error| Error::new(400, error.code(), error.message()))
    }

    pub(super) fn validate(&self) -> Result<()> {
        let directories = self.directories.as_deref().unwrap_or_default();
        let network = self.network.as_deref().unwrap_or_default();
        let cidrs = self.private_cidrs.as_deref().unwrap_or_default();
        if directories.len() > 16 {
            return Err(Error::new(
                400,
                "execution_invalid_grant",
                "运行需求最多声明 16 个目录",
            ));
        }
        if network.len() > 64 || cidrs.len() > 32 {
            return Err(Error::new(
                400,
                "execution_invalid_grant",
                "授权名称无效或授权条目数量超过上限",
            ));
        }
        let mut seen = HashSet::new();
        for Directory { path, access } in directories {
            if !matches!(access.as_str(), "ro" | "rw") {
                return Err(Error::new(
                    400,
                    "execution_invalid_directory",
                    "目录授权只能指定只读或读写",
                ));
            }
            if !clean(path, 4096)
                || path.strip_prefix('/').is_none_or(|value| {
                    value.split('/').any(|part| matches!(part, "" | "." | ".."))
                })
            {
                return Err(Error::new(
                    400,
                    "execution_invalid_directory",
                    "授权目录必须是业务挂载根下的真实子目录",
                ));
            }
            if SYSTEM
                .iter()
                .any(|root| inside(root, path) || inside(path, root))
            {
                return Err(Error::new(
                    400,
                    "execution_unsafe_directory",
                    "系统目录及包含它的上级目录不能授予执行容器",
                ));
            }
            if path
                .split('/')
                .any(|part| matches!(part, ".Elysian" | ".ssh" | ".aws" | ".docker"))
            {
                return Err(Error::new(
                    400,
                    "execution_unsafe_directory",
                    "凭据与面板状态目录不能授予执行容器",
                ));
            }
            if !seen.insert(path.clone()) {
                return Err(duplicate("目录授权存在重复路径"));
            }
        }
        network::validate(network, cidrs)
            .map_err(|error| Error::new(400, error.code(), error.message()))
    }
}

fn inside(root: &str, path: &str) -> bool {
    path == root
        || path
            .strip_prefix(root)
            .is_some_and(|tail| tail.starts_with('/'))
}

fn duplicate(message: &'static str) -> Error {
    Error::new(400, "execution_duplicate_grant", message)
}
