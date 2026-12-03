use super::{
    Engine, Error, Record, Service, image_ref, mounted, split_image_ref, valid_owned_volume,
};
use crate::docker::{ContainerMutation, LifecycleFailure};

impl Service {
    pub(crate) async fn agent_registered(&self, id: &str) -> Result<bool, Error> {
        Ok(self
            .registry
            .read()
            .await?
            .iter()
            .any(|row| row.container_id == id))
    }

    pub(crate) async fn agent_container_lifecycle(
        &self,
        id: &str,
        operation: ContainerMutation,
        authorize: impl AsyncFnOnce() -> Result<(), String>,
    ) -> Result<bool, LifecycleFailure> {
        let _mutation = self.mutation.lock().await;
        let rows = self
            .registry
            .read()
            .await
            .map_err(|error| LifecycleFailure::new(error.1, false))?;
        let mut registered = rows.iter().filter(|row| row.container_id == id);
        let Some(row) = registered.next() else {
            return Ok(false);
        };
        if registered.next().is_some() {
            return Err(LifecycleFailure::new(
                "容器中还有其他已登记数据库，不能执行容器级操作",
                false,
            ));
        }
        let mut dispatched = false;
        let result = if operation == ContainerMutation::Delete {
            if row.source != "managed" {
                return Err(LifecycleFailure::new(
                    "接管的数据库容器不能经此删除，请先在数据库页解除接管",
                    false,
                ));
            }
            self.remove_registered(id, rows, &mut dispatched, authorize)
                .await
        } else {
            self.agent_database_power(row, operation, &mut dispatched, authorize)
                .await
        };
        result.map_err(|error| LifecycleFailure::new(error.1, dispatched))?;
        Ok(true)
    }

    async fn agent_database_power(
        &self,
        row: &Record,
        operation: ContainerMutation,
        dispatched: &mut bool,
        authorize: impl AsyncFnOnce() -> Result<(), String>,
    ) -> Result<(), Error> {
        let id = &row.container_id;
        let _lease = self.docker.guard(id, &row.container_name).await?;
        let info = self.require_container(id).await?;
        if info["Id"] != id.as_str() || self.docker.protected(&info) {
            return Err(Error::new(409, "数据库容器身份核验失败"));
        }
        let labels = &info["Config"]["Labels"];
        if row.source == "managed" {
            if !valid_owned_volume(&row.volume_name)
                || labels["elysian.managed"] != "true"
                || labels["elysian.database"] != "true"
                || labels["elysian.database.engine"] != row.engine
                || labels["elysian.database.version"] != row.version_tag
                || labels["elysian.database.volume"] != row.volume_name
                || !mounted(&info, &row.volume_name)
                || !self.registered_image(&info, row).await?
            {
                return Err(Error::new(409, "数据库容器受管身份核验失败"));
            }
            let volume = self
                .docker
                .volume(&row.volume_name)
                .await?
                .ok_or_else(|| Error::new(409, "数据库专属卷不可核验"))?;
            let labels = &volume["Labels"];
            if labels["elysian.database"] != "true"
                || labels["elysian.database.engine"] != row.engine
                || labels["elysian.database.version"] != row.version_tag
            {
                return Err(Error::new(409, "数据库专属卷标签不匹配"));
            }
        } else {
            let labeled = labels["elysian.database.engine"]
                .as_str()
                .filter(|engine| matches!(*engine, "MySQL" | "MariaDB" | "Redis"));
            let engine = labeled.or_else(|| {
                Engine::repository(split_image_ref(image_ref(&info)).0).map(Engine::label)
            });
            if engine.is_some_and(|engine| engine != row.engine) {
                return Err(Error::new(409, "容器镜像与登记的数据库引擎不一致"));
            }
        }
        let mut running = info["State"]["Running"]
            .as_bool()
            .ok_or_else(|| Error::new(409, "数据库容器运行状态不可核验"))?;
        authorize().await.map_err(|error| Error(409, error))?;
        if running
            && matches!(
                operation,
                ContainerMutation::Stop | ContainerMutation::Restart
            )
        {
            *dispatched = true;
            self.docker.stop(id).await?;
            self.verify_database_power(id, false).await?;
            running = false;
        }
        if !running && operation != ContainerMutation::Stop {
            *dispatched = true;
            let network = info["HostConfig"]["NetworkMode"]
                .as_str()
                .unwrap_or_default();
            self.docker.start(id, network).await?;
            self.verify_database_power(id, true).await?;
        }
        Ok(())
    }

    async fn verify_database_power(&self, id: &str, running: bool) -> Result<(), Error> {
        let info = self.require_container(id).await?;
        if info["Id"] != id || info["State"]["Running"].as_bool() != Some(running) {
            return Err(Error::new(503, "数据库容器状态未确认"));
        }
        Ok(())
    }
}
