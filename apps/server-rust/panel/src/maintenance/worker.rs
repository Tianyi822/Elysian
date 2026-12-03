use super::{
    Maintenance, TaskKind, TaskState, install,
    operations::{
        now, store_lock,
        update::{DELIVERY, require_resources},
    },
    recovery::{
        BUILD_ROOT, Host, INSTALL, Journal, Recovery, System, activate_release, exclusive, log,
        write_durable,
    },
    releases::{Remote, Source, package, valid_commit, valid_tag},
    snapshot, valid_id,
};
use crate::{firewall::panel_ports, startup::network::read_ports};
use serde_json::json;
use std::{
    fs, io,
    os::unix::fs::{DirBuilderExt, MetadataExt},
    path::Path,
    time::Duration,
};
use tokio::time::{Instant, timeout};

pub(crate) async fn run(root: &Path, socket: &Path, id: &str) -> io::Result<()> {
    if !valid_id(id) {
        return Err(io::Error::other("任务编号无效"));
    }
    let maintenance = Maintenance::new(root);
    maintenance.ensure_dir()?;
    let _worker = exclusive(&maintenance.dir.join("worker.lock"), true)?
        .ok_or_else(|| io::Error::other("无法取得维护执行锁"))?;
    let mut task = {
        let _store = store_lock(&maintenance).await?;
        Journal::read(&maintenance, id)?
    };
    if task.record.state != TaskState::Queued {
        return Ok(());
    }

    tokio::time::sleep(Duration::from_secs(2)).await;
    task.document["state"] = json!("running");
    phase(&mut task, &maintenance, "checking")?;
    let host = System { socket };
    let outcome = execute(root, socket, &maintenance, &host, &mut task).await;
    if let Err(cause) = outcome {
        // A directory sync failure can follow a successful rename. Recover from
        // the newest visible facts before deciding whether a rollback is allowed.
        let mut fresh = Journal::read(&maintenance, id)?;
        fresh.document["failedPhase"] = fresh.document["phase"].clone();
        let _ = log(&maintenance, id, &format!("维护失败：{cause}\n"));
        let (state, message) = if fresh.record.committed {
            ("succeeded", String::new())
        } else if fresh.document["firewallCaptured"] == true {
            let recovery = Recovery::new(root, maintenance.clone());
            match timeout(
                Duration::from_secs(600),
                recovery.rollback(&mut fresh, &host),
            )
            .await
            {
                Ok(Ok(())) => ("rolled-back", cause.to_string()),
                result => {
                    let recovery = result.map_or_else(
                        |error| error.to_string(),
                        |result| result.expect_err("recovery returned an error").to_string(),
                    );
                    if fresh.document["panelStopIntent"] == true
                        && fresh.document["panelRestored"] != true
                    {
                        let _ = host.service("start").await;
                    }
                    (
                        "recovery-failed",
                        format!("{cause}；恢复失败：{recovery}。请核对服务器并重启面板触发恢复"),
                    )
                }
            }
        } else {
            ("failed", cause.to_string())
        };
        fresh.finish(&maintenance, state, &message)?;
        return Err(cause);
    }
    Ok(())
}

async fn execute(
    root: &Path,
    socket: &Path,
    maintenance: &Maintenance,
    host: &impl Host,
    task: &mut Journal,
) -> io::Result<()> {
    let old = task.record.old_ports;
    let next = task.record.new_ports;
    if read_ports(root)? != old {
        return Err(io::Error::other("端口配置已变化，请刷新后重试"));
    }
    let mut budget = Duration::from_secs(180);
    preflight(root, socket, old, next, &mut budget).await?;
    let install = fs::canonicalize(INSTALL)?;
    let previous = fs::canonicalize(install.join("current/elysian"))?;
    let releases = install.join("releases");
    if fs::canonicalize(&releases)? != releases
        || !previous.starts_with(&releases)
        || !fs::metadata(&previous)?.is_file()
    {
        return Err(io::Error::other("当前程序不在面板发布目录中"));
    }
    task.document["previousBinary"] = json!(previous);
    let candidate = if task.record.kind == TaskKind::Update {
        Some(prepare_update(root, socket, maintenance, task, &releases).await?)
    } else {
        None
    };
    preflight(root, socket, old, next, &mut budget).await?;
    panel_ports::begin_maintenance(old, next, |rules| {
        task.document["firewallBefore"] = json!(rules);
        task.document["firewallCaptured"] = json!(true);
        phase(task, maintenance, "firewall")
    })
    .await?;

    task.document["panelStopIntent"] = json!(true);
    task.document["panelRestored"] = json!(false);
    phase(task, maintenance, "stopping")?;
    host.service("stop").await?;
    host.recover_execution(root).await?;
    preflight(root, socket, old, next, &mut budget).await?;
    let backup = root.join("backups/panel-maintenance").join(&task.record.id);
    let source = root.to_owned();
    let destination = backup.clone();
    tokio::task::spawn_blocking(move || snapshot::capture(&source, &destination)).await??;
    task.document["snapshot"] = json!(backup);
    task.document["snapshotReady"] = json!(true);
    task.document["activated"] = json!(true);
    phase(task, maintenance, "activating")?;
    write_durable(&root.join("config/panel-network.json"), &next)?;
    if let Some(candidate) = candidate {
        activate_release(Path::new(INSTALL), &candidate)?;
        super::cli::register(maintenance, task).await?;
    }
    host.service("start").await?;

    phase(task, maintenance, "verifying")?;
    let commit = if task.record.kind == TaskKind::Update {
        task.document["targetCommit"]
            .as_str()
            .ok_or_else(super::invalid_record)?
    } else {
        ""
    };
    host.healthy(next, commit).await?;
    task.document["panelRestored"] = json!(true);
    task.save(maintenance)?;
    panel_ports::finish_maintenance(old, next).await?;
    task.document["committed"] = json!(true);
    task.finish(maintenance, "succeeded", "")
}

async fn prepare_update(
    root: &Path,
    socket: &Path,
    maintenance: &Maintenance,
    task: &mut Journal,
    releases: &Path,
) -> io::Result<std::path::PathBuf> {
    let field = |name: &str| task.document[name].as_str().unwrap_or_default();
    if field("updateDelivery") != DELIVERY || field("updateChannel") != "release" {
        return Err(io::Error::other("旧更新任务不可重新派发，请重新检查更新"));
    }
    let target = field("targetCommit").to_owned();
    let tag = field("releaseTag").to_owned();
    if !valid_commit(&target) || !valid_tag(&tag) {
        return Err(super::invalid_record());
    }
    let source = Source::parse(field("updateSource")).ok_or_else(super::invalid_record)?;
    require_resources(root)?;
    let scratch_root = Path::new(BUILD_ROOT);
    match fs::DirBuilder::new().mode(0o711).create(scratch_root) {
        Ok(()) => (),
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => (),
        Err(error) => return Err(error),
    }
    let info = scratch_root.symlink_metadata()?;
    if !info.is_dir() || info.uid() != 0 || info.mode() & 0o022 != 0 {
        return Err(io::Error::other("安装包临时目录权限无效"));
    }
    let scratch = scratch_root.join(&task.record.id);
    let candidate = releases
        .join(format!("{target}-{}", task.record.id))
        .join("elysian");
    let _ = log(
        maintenance,
        &task.record.id,
        &format!(
            "更新来源：{}\n版本：{tag}\n目标提交：{target}\n",
            source.name()
        ),
    );
    phase(task, maintenance, "downloading-release")?;
    let remote = Remote::new(source)?;
    let result = package::prepare(
        &remote,
        &tag,
        &target,
        &scratch,
        &candidate,
        socket,
        |progress| {
            let serialized = serde_json::to_value(progress)?;
            task.document["updatedAt"] = serialized["updatedAt"].clone();
            if serialized["status"] == "verifying" {
                task.document["phase"] = json!("preparing-release");
            }
            task.document["download"] = serialized;
            task.save(maintenance)
        },
    )
    .await;
    if scratch.is_dir() {
        let cleanup = fs::remove_dir_all(&scratch);
        if result.is_ok() {
            cleanup?;
        }
    }
    result?;
    require_resources(root)?;
    task.document["candidate"] = json!(candidate);
    task.save(maintenance)?;
    let _ = log(maintenance, &task.record.id, "预编译安装包校验完成\n");
    Ok(candidate)
}

async fn preflight(
    root: &Path,
    socket: &Path,
    old: crate::http::Ports,
    next: crate::http::Ports,
    remaining: &mut Duration,
) -> io::Result<()> {
    let began = Instant::now();
    let outcome = timeout(
        *remaining,
        install::check_host(root, socket, Some(old), next, false),
    )
    .await;
    *remaining = remaining.saturating_sub(began.elapsed());
    outcome.map_err(|_| io::Error::other("面板宿主预检累计总预算已耗尽"))?
}

fn phase(task: &mut Journal, maintenance: &Maintenance, name: &str) -> io::Result<()> {
    let time = now()?;
    task.document["phase"] = json!(name);
    task.document["updatedAt"] = json!(time);
    task.save(maintenance)?;
    let message = match name {
        "checking" => "检查端口与宿主状态",
        "downloading-release" => "下载安装包",
        "firewall" => "迁移面板防火墙规则",
        "stopping" => "停止面板服务",
        "activating" => "切换面板配置",
        "verifying" => "检查面板双入口及页面资源",
        _ => name,
    };
    let _ = log(maintenance, &task.record.id, &format!("{time} {message}\n"));
    Ok(())
}
