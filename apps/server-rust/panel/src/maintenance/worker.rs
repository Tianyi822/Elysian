use super::{
    Maintenance, TaskKind, TaskState, install,
    operations::{now, store_lock},
    recovery::{Host, INSTALL, Journal, Recovery, System, exclusive, log, write_durable},
    snapshot, valid_id,
};
use crate::{firewall::panel_ports, startup::network::read_ports};
use serde_json::json;
use std::{fs, io, path::Path, time::Duration};
use tokio::time::{Instant, timeout};

mod execution;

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
    if task.record.kind == TaskKind::Update {
        return Err(io::Error::other(
            "旧更新任务无法由此维护 Worker 重新派发，请重新检查更新",
        ));
    }
    let old = task.record.old_ports;
    let next = task.record.new_ports;
    if read_ports(root)? != old {
        return Err(io::Error::other("端口配置已变化，请刷新后重试"));
    }
    let mut budget = Duration::from_secs(180);
    preflight(root, socket, old, next, &mut budget).await?;
    let previous = fs::canonicalize(Path::new(INSTALL).join("current/elysian"))?;
    let releases = fs::canonicalize(Path::new(INSTALL).join("releases"))?;
    if !previous.starts_with(&releases) || !fs::metadata(&previous)?.is_file() {
        return Err(io::Error::other("当前程序不在面板发布目录中"));
    }
    task.document["previousBinary"] = json!(previous);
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
    execution::confirm_stopped(root, socket).await?;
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
    host.service("start").await?;

    phase(task, maintenance, "verifying")?;
    host.healthy(next, "").await?;
    task.document["panelRestored"] = json!(true);
    task.save(maintenance)?;
    panel_ports::finish_maintenance(old, next).await?;
    task.document["committed"] = json!(true);
    task.finish(maintenance, "succeeded", "")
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
        "firewall" => "迁移面板防火墙规则",
        "stopping" => "停止面板服务",
        "activating" => "切换面板配置",
        "verifying" => "检查面板双入口及页面资源",
        _ => name,
    };
    let _ = log(maintenance, &task.record.id, &format!("{time} {message}\n"));
    Ok(())
}
