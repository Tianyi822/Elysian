use super::{Error, GrantInput, ProfileInput, Result, disk};
use regex::Regex;
use std::{
    collections::BTreeSet,
    path::{Component, Path, PathBuf},
    sync::LazyLock,
};

static IMAGE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^[a-z0-9]+(?:[._-][a-z0-9]+)*(?::[0-9]{1,5})?(?:/[a-z0-9]+(?:[._-][a-z0-9]+)*)*@sha256:[a-f0-9]{64}$").unwrap()
});

const UNSAFE_DIRECTORY: Error = Error::new(
    400,
    "execution_unsafe_directory",
    "授权目录不存在、含符号链接或无法安全访问",
);
const INVALID_COMMAND: Error = Error::new(400, "execution_invalid_command", "容器命令参数无效");
fn clean(text: &str, limit: usize) -> bool {
    !text.is_empty() && text.len() <= limit && !text.chars().any(char::is_control)
}

impl ProfileInput {
    pub(super) fn apply_defaults(&mut self) {
        for (input, maximum) in [
            (&mut self.timeout_seconds, 300),
            (&mut self.cpu_millis, 1000),
            (&mut self.memory_bytes, 512 << 20),
            (&mut self.pids, 128),
        ] {
            if *input == 0 {
                *input = maximum;
            }
        }
        if self.command.is_empty() {
            match self.runtime.as_str() {
                "python" => self.command.push("python3".into()),
                "node" | "bash" => self.command.push(self.runtime.clone()),
                _ => {}
            }
        }
    }

    pub(super) fn validate(&self) -> Result<()> {
        if !clean(&self.name, 120) || self.image.len() > 512 || !IMAGE.is_match(&self.image) {
            return Err(Error::new(
                400,
                "execution_invalid_profile",
                "执行配置名称或镜像无效，镜像必须固定为仓库名与完整 SHA-256 摘要",
            ));
        }
        if !matches!(self.runtime.as_str(), "python" | "node" | "bash") {
            return Err(Error::new(
                400,
                "execution_invalid_runtime",
                "执行环境只能为 Python、Node 或 Bash",
            ));
        }
        if !(1..=64).contains(&self.command.len()) {
            return Err(Error::new(
                400,
                "execution_invalid_command",
                "容器命令必须包含 1 至 64 个参数",
            ));
        }
        if self.command[0].is_empty()
            || self
                .command
                .iter()
                .any(|arg| arg.len() > 4096 || arg.contains('\0'))
        {
            return Err(INVALID_COMMAND);
        }
        if self.command.iter().map(String::len).sum::<usize>() > 16 << 10 {
            return Err(Error::new(
                400,
                "execution_invalid_command",
                "容器命令参数总长度超过上限",
            ));
        }
        if !(1..=300).contains(&self.timeout_seconds)
            || !(1..=1000).contains(&self.cpu_millis)
            || !(1..=512 << 20).contains(&self.memory_bytes)
            || !(1..=128).contains(&self.pids)
        {
            return Err(Error::new(
                400,
                "execution_invalid_limits",
                "执行限额只能收紧，不能超过 5 分钟、1 CPU、512 MiB 内存与 128 个进程",
            ));
        }
        Ok(())
    }
}

impl GrantInput {
    pub(super) fn validate_current(&self, root: &Path) -> Result<()> {
        self.validate(root)?;
        for directory in &self.directories {
            disk::open_directory(Path::new(&directory.path), false)
                .map_err(|_| UNSAFE_DIRECTORY)?;
        }
        Ok(())
    }

    pub(super) fn validate(&self, root: &Path) -> Result<()> {
        if !clean(&self.name, 120)
            || self.directories.len() > 32
            || self.network.len() > 64
            || self.private_cidrs.len() > 32
            || self.resources.len() > 128
        {
            return Err(Error::new(
                400,
                "execution_invalid_grant",
                "授权名称无效或授权条目数量超过上限",
            ));
        }
        let mut seen = BTreeSet::new();
        for resource in &self.resources {
            if !matches!(
                resource.domain.as_str(),
                "docker-container"
                    | "docker-image"
                    | "website"
                    | "container-app"
                    | "database"
                    | "system-user"
                    | "firewall"
                    | "panel"
                    | "platform"
            ) {
                return Err(Error::new(
                    400,
                    "execution_invalid_resource",
                    "平台资源授权的领域无效",
                ));
            }
            if !clean(&resource.id, 256)
                || resource.id.trim() != resource.id
                || resource.id.contains(['*', '?', '\\'])
                || !matches!(resource.access.as_str(), "read" | "write")
            {
                return Err(Error::new(
                    400,
                    "execution_invalid_resource",
                    "平台资源授权必须固定精确标识和 read 或 write 权限",
                ));
            }
            if !seen.insert((&resource.domain, &resource.id)) {
                return Err(Error::new(
                    400,
                    "execution_duplicate_resource",
                    "平台资源授权存在重复目标",
                ));
            }
        }
        let mut seen = BTreeSet::new();
        for directory in &self.directories {
            if !matches!(directory.access.as_str(), "ro" | "rw") {
                return Err(Error::new(
                    400,
                    "execution_invalid_directory",
                    "目录授权只能指定只读或读写",
                ));
            }
            validate_directory(&directory.path, root)?;
            if !seen.insert(directory.path.as_str()) {
                return Err(Error::new(
                    400,
                    "execution_duplicate_grant",
                    "目录授权存在重复路径",
                ));
            }
        }
        elysian_execution::network::validate(&self.network, &self.private_cidrs)
            .map_err(|error| Error::new(400, error.code(), error.message()))
    }
}

pub(super) fn canonical(path: &Path) -> bool {
    path.is_absolute()
        && path
            .components()
            .all(|part| matches!(part, Component::RootDir | Component::Normal(_)))
        && path.components().collect::<PathBuf>().as_os_str() == path.as_os_str()
}

pub(super) fn validate_directory(value: &str, root: &Path) -> Result<()> {
    let path = Path::new(value);
    if !clean(value, 4096) || !canonical(path) || !path.starts_with(root) || path == root {
        return Err(Error::new(
            400,
            "execution_invalid_directory",
            "授权目录必须是业务挂载根下的真实子目录",
        ));
    }
    for forbidden in [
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
    ] {
        if path.starts_with(forbidden) || Path::new(forbidden).starts_with(path) {
            return Err(Error::new(
                400,
                "execution_unsafe_directory",
                "系统目录及包含它的上级目录不能授予执行容器",
            ));
        }
    }
    if value
        .split('/')
        .any(|part| matches!(part, ".Elysian" | ".ssh" | ".aws" | ".docker"))
    {
        return Err(Error::new(
            400,
            "execution_unsafe_directory",
            "凭据与面板状态目录不能授予执行容器",
        ));
    }
    Ok(())
}
