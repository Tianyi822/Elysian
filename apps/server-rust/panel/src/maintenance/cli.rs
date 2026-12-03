use super::{
    Maintenance, invalid_record,
    recovery::{self, CLI, INSTALL, Journal, write_durable},
    releases::valid_commit,
};
use crate::system_command;
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::{
    fs::{self, File},
    io,
    os::unix::fs::{DirBuilderExt, MetadataExt, symlink},
    path::{Component, Path, PathBuf},
    time::Duration,
};

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct Registration {
    task_id: String,
    path: PathBuf,
    target: PathBuf,
    commit: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    original: Option<PathBuf>,
    missing: bool,
    state: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    error: String,
}

pub(super) async fn register(maintenance: &Maintenance, task: &mut Journal) -> io::Result<()> {
    let commit = task.document["targetCommit"]
        .as_str()
        .filter(|commit| valid_commit(commit))
        .ok_or_else(invalid_record)?
        .to_owned();
    let result = register_link(
        maintenance,
        task,
        Path::new(INSTALL),
        Path::new(CLI),
        &commit,
    )
    .await;
    if let Err(error) = &result {
        task.document["cliRegistration"] = json!({"status": "failed", "error": error.to_string()});
        task.save(maintenance)?;
    }
    result
}

pub(super) fn running_release() -> io::Result<()> {
    let current = fs::metadata(Path::new(INSTALL).join("current/elysian"))?;
    let running = fs::metadata("/proc/self/exe")?;
    if (current.dev(), current.ino()) != (running.dev(), running.ino()) {
        return Err(io::Error::other(
            "当前服务并非已提交版本的二进制，无法注册 CLI",
        ));
    }
    Ok(())
}

async fn register_link(
    maintenance: &Maintenance,
    task: &mut Journal,
    install: &Path,
    cli: &Path,
    commit: &str,
) -> io::Result<()> {
    let target = install.join("current/elysian");
    let dir = maintenance.dir.join("cli-registration");
    let path = dir.join(format!("{}.json", task.record.id));
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&dir)?;
    let mut registration = match fs::read(&path) {
        Ok(raw) => {
            let prior: Registration = serde_json::from_slice(&raw)?;
            if prior.task_id != task.record.id
                || prior.path != cli
                || prior.target != target
                || prior.commit != commit
                || prior.missing != prior.original.is_none()
                || prior.original.as_deref().is_some_and(has_parent_component)
            {
                return Err(io::Error::other("CLI 注册日志与目标不一致"));
            }
            prior
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            let original = original_link(install, cli, &target)?;
            Registration {
                task_id: task.record.id.clone(),
                path: cli.to_owned(),
                target: target.clone(),
                commit: commit.into(),
                missing: original.is_none(),
                original,
                state: String::new(),
                error: String::new(),
            }
        }
        Err(error) => return Err(error),
    };
    registration.state = "pending".into();
    registration.error.clear();
    write_durable(&path, &registration)?;
    let original = registration.original.clone();
    let previous = original.as_deref().filter(|old| *old != target);
    task.document["cliCreated"] = json!(registration.missing);
    task.document["cliRelinkedFrom"] = json!(previous.unwrap_or_else(|| Path::new("")));
    task.document["cliRegistration"] = json!({"status": "pending"});
    task.save(maintenance)?;

    let result = async {
        match original_link(install, cli, &target)? {
            None if registration.missing => symlink(&target, cli)?,
            Some(current) if current == target => (),
            Some(current) if previous == Some(current.as_path()) => {
                recovery::replace_symlink(&target, cli)?
            }
            _ => return Err(io::Error::other("CLI 链接已被外部修改，保持原样")),
        }
        File::open(cli.parent().ok_or_else(invalid_record)?)?.sync_all()?;
        let version = system_command::run(
            cli,
            &["--version"],
            "",
            "/var/lib/elysian",
            Duration::from_secs(15),
            1 << 20,
        )
        .await?;
        if !version.contains(commit) {
            return Err(io::Error::other("CLI 命令 ely 的版本输出未包含目标提交"));
        }
        registration.state = "succeeded".into();
        write_durable(&path, &registration)?;
        task.document["cliRegistration"] = json!({"status": "succeeded"});
        task.save(maintenance)
    }
    .await;

    if let Err(error) = result {
        let restore = recovery::rollback_cli(
            install,
            cli,
            registration.missing,
            previous.unwrap_or_else(|| Path::new("")),
        );
        let message = match restore {
            Ok(()) => error.to_string(),
            Err(restore) => format!("{error}；恢复原命令失败：{restore}"),
        };
        registration.state = "failed".into();
        registration.error.clone_from(&message);
        write_durable(&path, &registration)?;
        return Err(io::Error::other(message));
    }
    Ok(())
}

fn has_parent_component(path: &Path) -> bool {
    path.components()
        .any(|component| component == Component::ParentDir)
}

fn original_link(install: &Path, cli: &Path, target: &Path) -> io::Result<Option<PathBuf>> {
    let occupied = || io::Error::other(format!("CLI 注册失败：{} 已被外部文件占用", cli.display()));
    let info = match cli.symlink_metadata() {
        Ok(info) => info,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    if !info.is_symlink() {
        return Err(occupied());
    }
    let text = fs::read_link(cli)?;
    if text == target {
        return Ok(Some(text));
    }
    let root = fs::canonicalize(install)?;
    if !has_parent_component(&text)
        && fs::canonicalize(cli).is_ok_and(|resolved| {
            resolved == root.join("current/elysian") || resolved.starts_with(root.join("releases"))
        })
    {
        return Ok(Some(text));
    }
    Err(occupied())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    struct Temp(PathBuf);
    impl Drop for Temp {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[tokio::test]
    async fn cli_registration_recovers_a_failed_version_check_and_preserves_foreign_files() {
        const ID: &str = "a2000000000000000000000000000001";
        const COMMIT: &str = "0123456789abcdef0123456789abcdef01234567";
        let root = Temp(std::env::temp_dir().join(crate::random_id::uuid_v4().unwrap()));
        let maintenance = Maintenance::new(&root.0);
        maintenance.ensure_dir().unwrap();
        let install = root.0.join("install");
        let release = install.join("releases/example");
        fs::create_dir_all(&release).unwrap();
        symlink(&release, install.join("current")).unwrap();
        let binary = release.join("elysian");
        fs::write(&binary, "#!/bin/sh\nprintf 'old version\\n'\n").unwrap();
        fs::set_permissions(&binary, fs::Permissions::from_mode(0o755)).unwrap();
        let cli = root.0.join("ely");
        let task_path = maintenance.dir.join(format!("{ID}.json"));
        let ports = json!({"frontendPort": 8888, "backendPort": 9999});
        write_durable(
            &task_path,
            &json!({
                "id": ID, "kind": "update", "state": "running", "targetCommit": COMMIT,
                "oldPorts": ports, "newPorts": ports,
            }),
        )
        .unwrap();
        let mut task = Journal::read(&maintenance, ID).unwrap();
        fs::write(&cli, "external file").unwrap();
        assert!(
            register_link(&maintenance, &mut task, &install, &cli, COMMIT)
                .await
                .is_err()
        );
        assert_eq!(fs::read_to_string(&cli).unwrap(), "external file");
        fs::remove_file(&cli).unwrap();
        symlink(&binary, &cli).unwrap();
        assert!(
            register_link(&maintenance, &mut task, &install, &cli, COMMIT)
                .await
                .is_err()
        );
        assert_eq!(fs::read_link(&cli).unwrap(), binary);
        fs::write(&binary, format!("#!/bin/sh\nprintf '%s\\n' '{COMMIT}'\n")).unwrap();
        register_link(&maintenance, &mut task, &install, &cli, COMMIT)
            .await
            .unwrap();
        assert_eq!(
            fs::read_link(&cli).unwrap(),
            install.join("current/elysian")
        );
        assert_eq!(task.document["cliRegistration"]["status"], "succeeded");
    }
}
