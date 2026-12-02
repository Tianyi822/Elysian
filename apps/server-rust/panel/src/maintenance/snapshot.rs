use super::{Maintenance, recovery::write_durable};
use crate::harness::sessionstore::Inspector;
use crate::{http::Ports, startup::network::read_ports};
use nix::{
    fcntl::OFlag,
    unistd::{Gid, Uid, fchown},
};
use serde::{Deserialize, Serialize};
use std::{
    ffi::OsStr,
    fs::{self, File, Metadata, OpenOptions},
    io,
    os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt},
    path::Path,
};
use time::{OffsetDateTime, format_description::well_known::Rfc3339};
use tokio_util::sync::CancellationToken;

pub(super) const FENCE_ID: &str = "agent-workflow-recovery";
const DOMAINS: [&str; 3] = ["config", "data", "state"];

pub(super) fn capture(root: &Path, destination: &Path) -> io::Result<()> {
    let parent = destination.parent().expect("snapshot parent");
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(parent)?;
    fs::DirBuilder::new().mode(0o700).create(destination)?;
    let copied = (|| {
        for domain in DOMAINS {
            restore_tree(&root.join(domain), &destination.join(domain), &|name| {
                domain == "state" && name == "panel-maintenance"
            })?;
        }
        File::open(destination)?.sync_all()?;
        File::open(parent)?.sync_all()
    })();
    if copied.is_err() {
        let _ = fs::remove_dir_all(destination);
    }
    copied
}

pub(super) fn restore_network(root: &Path, backup: &Path, expected: Ports) -> io::Result<()> {
    if domain_info(backup)?.is_none() {
        return Err(io::Error::other("维护快照缺失，已停止恢复"));
    }
    let saved = backup.join("config");
    domain_info(&saved)?;
    let source = saved.join("panel-network.json");
    let exists = match fs::symlink_metadata(&source) {
        Ok(info) if info.is_file() => true,
        Err(error) if error.kind() == io::ErrorKind::NotFound => false,
        _ => return Err(io::Error::other("维护快照的网络配置不是普通文件")),
    };
    if read_ports(backup)? != expected {
        return Err(io::Error::other("备份端口与维护账本不一致"));
    }
    let config = root.join("config");
    domain_info(&config)?;
    let target = config.join("panel-network.json");
    if exists {
        ensure_directory(&config)?;
        copy_file(&source, &target)
    } else {
        match fs::remove_file(&target) {
            Ok(()) => File::open(config)?.sync_all(),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(error),
        }
    }
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Fence {
    version: u8,
    reason: String,
    created_at: String,
}

fn agent_item(domain: &str, name: &OsStr) -> Option<bool> {
    let name = name.as_encoded_bytes();
    match (domain, name) {
        ("config", b"agent") | ("data", b"skills" | b"agent-workspaces" | b"agent-records") => {
            Some(true)
        }
        ("data", b"harness.sqlite") => Some(false),
        ("data", name)
            if name.starts_with(b"harness.sqlite-") || name.starts_with(b"harness.sqlite.") =>
        {
            Some(false)
        }
        _ => None,
    }
}

fn domain_info(path: &Path) -> io::Result<Option<Metadata>> {
    match fs::symlink_metadata(path) {
        Ok(info) if info.is_dir() => Ok(Some(info)),
        Ok(_) => Err(io::Error::other(format!(
            "恢复路径不是普通目录：{}",
            path.display()
        ))),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

fn inspect_agent(root: &Path) -> io::Result<bool> {
    let mut present = false;
    for domain in ["config", "data"] {
        let directory = root.join(domain);
        if domain_info(&directory)?.is_none() {
            continue;
        }
        for entry in fs::read_dir(directory)? {
            let entry = entry?;
            if let Some(expect_directory) = agent_item(domain, &entry.file_name()) {
                let file = entry.file_type()?;
                if !(expect_directory && file.is_dir() || !expect_directory && file.is_file()) {
                    return Err(io::Error::other(format!(
                        "Agent 数据实体类型无效：{}",
                        entry.path().display()
                    )));
                }
                present = true;
            }
        }
    }
    Ok(present)
}

fn persist_fence(maintenance: &Maintenance) -> io::Result<()> {
    let path = maintenance.dir.join(format!("{FENCE_ID}.json"));
    match fs::symlink_metadata(&path) {
        Ok(info) if info.is_file() && info.mode() & 0o777 == 0o600 && info.len() <= 1024 => {
            let file = open_regular(&path)?;
            let fence: Fence = serde_json::from_reader(&file)?;
            if fence.version != 1
                || fence.reason != "panel-rollback"
                || OffsetDateTime::parse(&fence.created_at, &Rfc3339).is_err()
            {
                return Err(io::Error::other("已有工作流恢复冻结标记无效"));
            }
            file.sync_all()?;
            File::open(&maintenance.dir)?.sync_all()
        }
        Ok(_) => Err(io::Error::other(
            "已有工作流恢复冻结标记的类型、大小或权限无效",
        )),
        Err(error) if error.kind() == io::ErrorKind::NotFound => write_durable(
            &path,
            &Fence {
                version: 1,
                reason: "panel-rollback".into(),
                created_at: OffsetDateTime::now_utc()
                    .format(&Rfc3339)
                    .map_err(io::Error::other)?,
            },
        ),
        Err(error) => Err(error),
    }
}

pub(super) fn restore(
    root: &Path,
    backup: &Path,
    maintenance: &Maintenance,
    inspector: &impl Inspector,
) -> io::Result<()> {
    if domain_info(backup)?.is_none() {
        return Err(io::Error::other("维护快照缺失，已停止恢复"));
    }
    let current = inspect_agent(root)?;
    let saved = inspect_agent(backup)?;
    let database = root.join("data/harness.sqlite");
    let cancel = CancellationToken::new();
    let timer = cancel.clone();
    let (trigger, wait) = std::sync::mpsc::channel();
    let checked = std::thread::scope(|scope| {
        scope.spawn(move || {
            if let Err(std::sync::mpsc::RecvTimeoutError::Timeout) =
                wait.recv_timeout(std::time::Duration::from_secs(5))
            {
                timer.cancel();
            }
        });
        let result = inspector.preserve_facts(&database, &cancel);
        let _ = trigger.send(());
        result
    });
    checked?;
    if saved && !database.try_exists()? {
        return Err(io::Error::other(
            "当前运行数据库缺失而备份包含 Agent 数据，已拒绝恢复",
        ));
    }
    let preserve = current || saved;
    let skip = |domain: &str, name: &OsStr| {
        domain == "state" && name == "panel-maintenance"
            || preserve && agent_item(domain, name).is_some()
    };
    for name in DOMAINS {
        domain_info(&root.join(name))?;
        let source = backup.join(name);
        if domain_info(&source)?.is_some() {
            verify_tree(&source, &|entry| skip(name, entry))?;
        }
    }
    if preserve {
        persist_fence(maintenance)?;
    }
    for name in DOMAINS {
        restore_tree(&backup.join(name), &root.join(name), &|entry| {
            skip(name, entry)
        })?;
    }
    Ok(())
}

fn verify_tree(source: &Path, skip: &dyn Fn(&OsStr) -> bool) -> io::Result<()> {
    for entry in fs::read_dir(source)? {
        let entry = entry?;
        if skip(&entry.file_name()) {
            continue;
        }
        let kind = entry.file_type()?;
        if kind.is_dir() {
            verify_tree(&entry.path(), &|_| false)?;
        } else if kind.is_file() {
            open_regular(&entry.path())?;
        } else {
            return Err(io::Error::other(format!(
                "维护快照包含非普通文件：{}",
                entry.path().display()
            )));
        }
    }
    Ok(())
}

fn restore_tree(source: &Path, target: &Path, skip: &dyn Fn(&OsStr) -> bool) -> io::Result<()> {
    let info = domain_info(source)?;
    if let Some(info) = &info {
        ensure_directory(target)?;
        for entry in fs::read_dir(source)? {
            let entry = entry?;
            let name = entry.file_name();
            if skip(&name) {
                continue;
            }
            let from = entry.path();
            let to = target.join(name);
            let kind = entry.file_type()?;
            if kind.is_dir() {
                restore_tree(&from, &to, &|_| false)?;
            } else if kind.is_file() {
                copy_file(&from, &to)?;
            } else {
                return Err(io::Error::other("维护快照内容在恢复期间变更"));
            }
        }
        set_metadata(&File::open(target)?, info)?;
    }
    if domain_info(target)?.is_some() {
        for entry in fs::read_dir(target)? {
            let entry = entry?;
            let name = entry.file_name();
            if skip(&name) || (info.is_some() && source.join(&name).try_exists()?) {
                continue;
            }
            remove(&entry.path(), entry.file_type()?.is_dir())?;
        }
        File::open(target)?.sync_all()?;
        if info.is_none() && fs::read_dir(target)?.next().is_none() {
            fs::remove_dir(target)?;
            File::open(target.parent().unwrap())?.sync_all()?;
        } else if info.is_some() {
            File::open(target.parent().unwrap())?.sync_all()?;
        }
    }
    Ok(())
}

fn ensure_directory(path: &Path) -> io::Result<()> {
    match fs::symlink_metadata(path) {
        Ok(info) if info.is_dir() => return Ok(()),
        Ok(_) => fs::remove_file(path)?,
        Err(error) if error.kind() == io::ErrorKind::NotFound => (),
        Err(error) => return Err(error),
    }
    fs::DirBuilder::new().mode(0o700).create(path)
}

fn copy_file(source: &Path, target: &Path) -> io::Result<()> {
    let mut source = open_regular(source)?;
    let info = source.metadata()?;
    let parent = target.parent().unwrap();
    let tmp = parent.join(format!(".panel-restore-{}", crate::random_id::uuid_v4()?));
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&tmp)?;
    let copied = (|| {
        io::copy(&mut source, &mut file)?;
        set_metadata(&file, &info)?;
        file.sync_all()?;
        if fs::symlink_metadata(target).is_ok_and(|info| info.is_dir()) {
            fs::remove_dir_all(target)?;
        }
        fs::rename(&tmp, target)?;
        File::open(parent)?.sync_all()
    })();
    if copied.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    copied
}

fn open_regular(path: &Path) -> io::Result<File> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags((OFlag::O_NOFOLLOW | OFlag::O_NONBLOCK).bits())
        .open(path)?;
    if !file.metadata()?.is_file() {
        return Err(io::Error::other(format!(
            "维护快照包含非普通文件：{}",
            path.display()
        )));
    }
    Ok(file)
}

fn set_metadata(file: &File, source: &Metadata) -> io::Result<()> {
    let current = file.metadata()?;
    if (current.uid(), current.gid()) != (source.uid(), source.gid()) {
        fchown(
            file,
            Some(Uid::from_raw(source.uid())),
            Some(Gid::from_raw(source.gid())),
        )?;
    }
    file.set_permissions(fs::Permissions::from_mode(source.mode() & 0o777))
}

fn remove(path: &Path, is_dir: bool) -> io::Result<()> {
    if is_dir {
        fs::remove_dir_all(path)
    } else {
        fs::remove_file(path)
    }
}
