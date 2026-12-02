use super::{Error, Websites, blocking, conflict, containers::is_running, failed, registry};
use crate::websites::{DeploymentLogPage, deployments::Task};
use serde_json::Value;
use std::{path::Path, time::Duration};

impl Websites {
    pub(crate) async fn deployments(&self, id: Option<String>) -> Result<Value, Error> {
        let projects = self.read_registry().await?;
        let ledger = self.deployments.clone();
        blocking(move || ledger.list_with_status(id.as_deref(), &projects)).await
    }

    pub(crate) async fn deployment_logs(
        &self,
        id: String,
        offset: u64,
    ) -> Result<DeploymentLogPage, Error> {
        let ledger = self.deployments.clone();
        blocking(move || ledger.read_logs(&id, offset)).await
    }

    pub(in crate::websites::projects) async fn check_deployment(
        &self,
        project: &str,
    ) -> Result<(), Error> {
        let ledger = self.deployments.clone();
        let id = project.to_owned();
        if blocking(move || ledger.blocks_project(&id)).await? {
            Err(conflict("项目已有部署任务或部署结果未确认"))
        } else {
            Ok(())
        }
    }

    pub(in crate::websites::projects) async fn recover_deployments(&self) -> Result<(), Error> {
        let ledger = self.deployments.clone();
        for task in blocking(move || ledger.list()).await? {
            if !task.active() && !task.unsettled() {
                continue;
            }
            self.recover_deployment(task).await?;
        }
        let ledger = self.deployments.clone();
        blocking(move || ledger.cleanup()).await
    }

    async fn recover_deployment(&self, task: Task) -> Result<(), Error> {
        let mut problems = Vec::new();
        let mut pending = task.pending();
        if pending {
            match tokio::time::timeout(Duration::from_secs(30), self.restore_deployment(&task))
                .await
            {
                Ok(Ok(())) => pending = false,
                Ok(Err(error)) => problems.push(format!("恢复失败，需要处理：{error}")),
                Err(_) => problems.push("发布恢复结果未确认".into()),
            }
        }
        let mut build = task.build().to_owned();
        let mut aux = Vec::new();
        if !build.is_empty() || !task.aux().is_empty() {
            let ledger = self.deployments.clone();
            let owner = blocking(move || ledger.owner()).await;
            if let Ok(owner) = owner {
                if !build.is_empty()
                    && self
                        .engine()
                        .cleanup_website_build(&build, &owner)
                        .await
                        .is_ok()
                {
                    build.clear();
                }
                for value in task.aux() {
                    let Some(id) = value.as_str() else {
                        return Err(failed("部署辅助容器标识格式无效"));
                    };
                    if self
                        .engine()
                        .cleanup_website_build(id, &owner)
                        .await
                        .is_err()
                    {
                        aux.push(id.to_owned());
                    }
                }
            } else {
                problems.push("部署容器归属记录不可用".into());
                for id in task.aux() {
                    aux.push(
                        id.as_str()
                            .ok_or_else(|| failed("部署辅助容器标识格式无效"))?
                            .to_owned(),
                    );
                }
            }
        }
        if !build.is_empty() {
            problems.push("构建容器清理未确认".into());
        }
        if !aux.is_empty() {
            problems.push("辅助容器清理未确认".into());
        }
        let ledger = self.deployments.clone();
        blocking(move || {
            let finished = !pending && build.is_empty() && aux.is_empty();
            ledger.patch_recovery(task.id(), pending, &build, aux, &problems)?;
            if finished {
                ledger.remove_work(task.id())?;
            }
            Ok(())
        })
        .await
    }

    async fn restore_deployment(&self, task: &Task) -> Result<(), Error> {
        let _proxy = self.proxy_writes.lock().await;
        self.restore_deployment_locked(task).await
    }

    pub(super) async fn restore_deployment_locked(&self, task: &Task) -> Result<(), Error> {
        let (mut pending, previous, was_running) = task.checkpoint()?;
        if pending.container_id.is_none()
            && let Some(name) = pending.container_name.as_deref()
        {
            if !super::containers::valid_name(name) {
                return Err(failed("发布检查点容器名称无效"));
            }
            if let Some(info) = self
                .engine()
                .find_website_container(name)
                .await
                .map_err(Error::Engine)?
            {
                pending.container_id = info["Id"].as_str().map(str::to_owned);
                super::verify_container(&pending, &info, self.engine().self_id())?;
            }
        }
        if pending.id.is_empty()
            || previous.as_ref().is_some_and(|old| old.id != pending.id)
            || previous.as_ref().is_some_and(|old| {
                old.container_id.is_some() && old.container_id == pending.container_id
            })
        {
            return Err(failed("发布检查点身份无效"));
        }
        let before = self.read_registry().await?;
        if before
            .iter()
            .find(|row| row.id == pending.id)
            .is_some_and(|current| {
                !same_release(current, &pending)
                    && previous
                        .as_ref()
                        .is_none_or(|old| !same_release(current, old))
            })
        {
            return Err(conflict("网站当前登记与发布检查点不一致"));
        }

        if let Some(old) = &previous {
            self.inspect_registered(old, false).await?;
        }
        self.remove_managed(&pending).await?;
        if let Some(old) = &previous
            && let Some(container) = &old.container_id
        {
            self.engine()
                .set_website_container_running(container, was_running)
                .await
                .map_err(Error::Engine)?;
            if !matches!(self.inspect_registered(old, false).await?, Some(info) if is_running(&info) == was_running)
            {
                return Err(failed("原容器运行状态恢复未确认"));
            }
        }
        self.save(&pending.id, previous.clone()).await?;
        if pending.domain.is_some() || previous.as_ref().is_some_and(|old| old.domain.is_some()) {
            let mut expected = before;
            expected.push(pending.clone());
            if let Some(old) = previous {
                expected.push(old);
            }
            self.apply_proxy(&expected, self.read_registry().await?, false)
                .await?;
        }
        if let Some(release) = &pending.current_release {
            let version = Path::new(&pending.root_dir)
                .join(".releases")
                .join(task.id());
            if Path::new(&release.directory) == version.join("app") {
                self.remove_directory(version.to_string_lossy().into_owned())
                    .await?;
            }
        }
        Ok(())
    }
}

fn same_release(current: &registry::Record, checkpoint: &registry::Record) -> bool {
    current.id == checkpoint.id
        && current.container_id == checkpoint.container_id
        && current.container_name == checkpoint.container_name
        && current.root_dir == checkpoint.root_dir
        && current.port == checkpoint.port
}
