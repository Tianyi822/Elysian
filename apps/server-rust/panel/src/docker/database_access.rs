use super::{Docker, Error, Result, Service, StatusCode, encode_id, query, terminal};
use crate::{
    maintenance::Permit,
    task_records::{Reservation, hex_id},
};
use axum::http::Method;
use hyper::body::Bytes;
use serde_json::{Value, json};
use std::time::Duration;
use tokio::time::timeout;

const READ: Duration = Duration::from_secs(15);
const WRITE: Duration = Duration::from_secs(60);

pub(crate) struct DatabaseAccess(Docker);

pub(crate) struct Listing {
    pub(crate) id: String,
    pub(crate) image_id: String,
    pub(crate) image_ref: String,
}

pub(crate) struct ImageTags {
    pub(crate) id: String,
    pub(crate) tags: Vec<String>,
}

pub(crate) enum CreateReceipt {
    Created(String),
    Rejected(StatusCode),
    Unconfirmed,
}

impl DatabaseAccess {
    pub(crate) fn new(docker: Docker) -> Option<Self> {
        docker.service().is_some().then_some(Self(docker))
    }

    fn service(&self) -> &Service {
        self.0.service().expect("ready database Docker access")
    }

    pub(crate) async fn track_write<T: Send + 'static>(
        &self,
        permit: Option<Permit>,
        operation: impl Future<Output = T> + Send + 'static,
    ) -> Result<T> {
        self.start_write(permit, operation)?
            .await
            .map_err(|_| Error::message("数据库容器操作任务执行失败"))
    }

    pub(crate) fn start_write<T: Send + 'static>(
        &self,
        permit: Option<Permit>,
        operation: impl Future<Output = T> + Send + 'static,
    ) -> Result<tokio::task::JoinHandle<T>> {
        self.0.start_mutation(permit, operation)
    }

    pub(crate) async fn stopping(&self) {
        self.service().stop.cancelled().await;
    }
    pub(crate) fn self_id(&self) -> &str {
        self.service().self_id()
    }

    pub(crate) async fn containers(&self) -> Result<Vec<Listing>> {
        Ok(self
            .service()
            .containers()
            .await?
            .into_iter()
            .map(|row| Listing {
                id: row.id,
                image_id: row.image_id,
                image_ref: row.image_ref,
            })
            .collect())
    }

    pub(crate) async fn image_tags(&self) -> Result<Vec<ImageTags>> {
        Ok(self
            .service()
            .images()
            .await?
            .into_iter()
            .map(|image| ImageTags {
                id: image.id,
                tags: std::iter::once(format!("{}:{}", image.name, image.tag))
                    .chain(image.other_tags)
                    .collect(),
            })
            .collect())
    }

    pub(crate) async fn inspect(&self, id: &str) -> Result<Option<Value>> {
        if !hex_id(id) {
            return Err(Error::invalid_request("容器 ID 无效"));
        }
        self.service().inspect_container(id).await
    }

    pub(crate) fn protected(&self, facts: &Value) -> bool {
        self.service().is_panel_container(facts)
    }

    pub(crate) async fn creation_lock(&self) -> Result<tokio::sync::MutexGuard<'_, ()>> {
        let guard = self
            .service()
            .mutations
            .as_ref()
            .ok_or_else(|| Error::http(StatusCode::SERVICE_UNAVAILABLE, "容器操作保护不可用"))?
            .creation
            .lock()
            .await;
        if self.service().stop.is_cancelled() {
            return Err(Error::http(
                StatusCode::SERVICE_UNAVAILABLE,
                "容器操作服务已停止",
            ));
        }
        Ok(guard)
    }

    pub(crate) fn reserved_port(&self, port: u16) -> bool {
        self.service().policy.reserved_ports.contains(&port)
    }

    pub(crate) async fn tcp_port_in_use(&self, port: u16) -> Result<bool> {
        let bindings = self
            .service()
            .engine
            .running_ports()
            .await
            .map_err(|_| Error::message("查询宿主端口占用失败"))?;
        Ok(bindings
            .iter()
            .any(|binding| binding.protocol == "tcp" && binding.host_port == port))
    }

    pub(crate) async fn guard(
        &self,
        id: &str,
        name: &str,
    ) -> Result<(Reservation<'_>, Reservation<'_>)> {
        let state =
            self.service().mutations.as_ref().ok_or_else(|| {
                Error::http(StatusCode::SERVICE_UNAVAILABLE, "容器操作保护不可用")
            })?;
        let operation = state.reserve(if id.is_empty() { name } else { id })?;
        let deployment = state.reserve_database(id, name)?;
        state.verify(id, name).await?;
        Ok((operation, deployment))
    }

    pub(crate) async fn guard_reconciliation(
        &self,
        id: &str,
        name: &str,
    ) -> Result<(Reservation<'_>, Reservation<'_>)> {
        let state =
            self.service().mutations.as_ref().ok_or_else(|| {
                Error::http(StatusCode::SERVICE_UNAVAILABLE, "容器操作保护不可用")
            })?;
        let operation = state.reserve(if id.is_empty() { name } else { id })?;
        let deployment = state.reserve_database(id, name)?;
        let (state, id, name) = (state.clone(), id.to_owned(), name.to_owned());
        tokio::task::spawn_blocking(move || state.check_container_history(&id, &name))
            .await
            .map_err(|_| Error::message("容器操作任务核验失败"))??;
        Ok((operation, deployment))
    }

    pub(crate) async fn memory(&self, id: &str) -> Option<(f64, f64)> {
        let response = timeout(
            READ,
            self.service()
                .engine
                .json(&format!("/containers/{id}/stats?stream=false"), 1 << 20),
        )
        .await
        .ok()?
        .ok()?;
        if response.status != StatusCode::OK {
            return None;
        }
        fn sample(value: &Value) -> Option<f64> {
            value
                .as_f64()
                .or_else(|| value.as_str()?.parse().ok())
                .filter(|value| value.is_finite())
        }
        let memory = &response.value["memory_stats"];
        let (usage, limit) = (sample(&memory["usage"])?, sample(&memory["limit"])?);
        const GIB: f64 = (1u64 << 30) as f64;
        (limit > 0.0).then_some((usage / GIB, limit / GIB))
    }

    pub(crate) async fn exec(
        &self,
        container: &str,
        command: &[&str],
        env: &[&str],
        seconds: u64,
    ) -> Result<(i64, Vec<u8>)> {
        self.exec_observed(container, command, env, seconds, |_, _| Ok(()))
            .await
    }

    pub(crate) async fn exec_observed(
        &self,
        container: &str,
        command: &[&str],
        env: &[&str],
        seconds: u64,
        observe: impl Fn(&str, bool) -> std::io::Result<()>,
    ) -> Result<(i64, Vec<u8>)> {
        let failed = || Error::message("容器内命令没有得到确认的退出状态");
        let engine = &self.service().engine;
        let payload = json!({
            "AttachStdin": false, "AttachStdout": true, "AttachStderr": true,
            "Tty": false, "Privileged": false, "Cmd": command, "Env": env
        });
        let created = timeout(
            READ,
            engine.json_request_body(
                Method::POST,
                &format!("/containers/{container}/exec"),
                64 * 1024,
                Some(payload.to_string().into()),
            ),
        )
        .await
        .map_err(|_| failed())??;
        let id = created.value["Id"]
            .as_str()
            .filter(|id| created.status == StatusCode::CREATED && hex_id(id))
            .ok_or_else(failed)?;
        observe(id, false).map_err(|_| Error::message("数据库部署写入证据保存失败"))?;
        let (status, bytes) = timeout(
            Duration::from_secs(seconds),
            engine.request_body(
                Method::POST,
                &format!("/exec/{id}/start"),
                8 * 1024,
                Some(Bytes::from_static(br#"{"Detach":false,"Tty":false}"#)),
            ),
        )
        .await
        .map_err(|_| failed())??;
        let code = self.confirmed_exec_exit(container, id).await?;
        if status != StatusCode::OK {
            return Err(failed());
        }
        let stdout = terminal::stdout(&bytes).map_err(|_| failed())?;
        observe(id, true).map_err(|_| Error::message("数据库部署写入证据保存失败"))?;
        Ok((code, stdout))
    }

    pub(crate) async fn confirmed_exec_exit(&self, container: &str, id: &str) -> Result<i64> {
        let failed = || Error::message("容器内命令没有得到确认的退出状态");
        if !hex_id(container) || !hex_id(id) {
            return Err(failed());
        }
        let exit = timeout(
            READ,
            self.service()
                .engine
                .json(&format!("/exec/{id}/json"), 64 * 1024),
        )
        .await
        .map_err(|_| failed())??;
        exit.value["ExitCode"]
            .as_i64()
            .filter(|_| {
                exit.status == StatusCode::OK
                    && exit.value["ContainerID"] == container
                    && exit.value["Running"] == false
            })
            .ok_or_else(failed)
    }

    pub(crate) async fn volume(&self, name: &str) -> Result<Option<Value>> {
        let response = timeout(
            READ,
            self.service()
                .engine
                .json(&format!("/volumes/{}", encode_id(name)), 1 << 20),
        )
        .await
        .map_err(|_| Error::message("读取数据库持久卷超时"))??;
        match response.status {
            StatusCode::OK if response.value["Name"] == name => Ok(Some(response.value)),
            StatusCode::NOT_FOUND => Ok(None),
            _ => Err(Error::message("读取数据库持久卷失败")),
        }
    }

    pub(crate) async fn ensure_network(&self, name: &str) -> Result<()> {
        let route = format!("/networks/{}", encode_id(name));
        let inspect = || async {
            let response = timeout(READ, self.service().engine.json(&route, 1 << 20))
                .await
                .map_err(|_| Error::message("读取面板数据库网络失败，未创建实例"))??;
            match response.status {
                StatusCode::OK if response.value["Name"] == name => Ok(true),
                StatusCode::NOT_FOUND => Ok(false),
                _ => Err(Error::message("读取面板数据库网络失败，未创建实例")),
            }
        };
        if inspect().await? {
            return Ok(());
        }
        let response = self
            .post("/networks/create", &json!({"Name":name,"Driver":"bridge"}))
            .await;
        if response.is_ok_and(|response| matches!(response.0, StatusCode::CREATED | StatusCode::OK))
            || inspect().await?
        {
            Ok(())
        } else {
            Err(Error::message("创建面板数据库网络失败"))
        }
    }

    pub(crate) async fn create_volume(&self, name: &str, labels: &Value) -> Result<()> {
        self.post("/volumes/create", &json!({"Name":name,"Labels":labels}))
            .await
            .and_then(|(status, _)| {
                if matches!(status, StatusCode::CREATED | StatusCode::OK) {
                    Ok(())
                } else {
                    Err(Error::message("创建数据库持久卷失败"))
                }
            })
    }

    pub(crate) async fn create_container(&self, name: &str, spec: &Value) -> CreateReceipt {
        let params = query(&[("name", name)]);
        match self
            .post(&format!("/containers/create?{params}"), spec)
            .await
        {
            Ok((StatusCode::CREATED, bytes)) => serde_json::from_slice::<Value>(&bytes)
                .ok()
                .and_then(|body| {
                    body["Id"]
                        .as_str()
                        .filter(|id| hex_id(id))
                        .map(str::to_owned)
                })
                .map_or(CreateReceipt::Unconfirmed, CreateReceipt::Created),
            Ok((status, _)) if status.is_client_error() => CreateReceipt::Rejected(status),
            _ => CreateReceipt::Unconfirmed,
        }
    }

    pub(crate) async fn find_created(&self, name: &str) -> Result<Option<Value>> {
        let route = format!("/containers/{}/json", encode_id(name));
        let response = timeout(READ, self.service().engine.json(&route, 4 << 20))
            .await
            .map_err(|_| Error::message("读取数据库容器详情超时"))??;
        match response.status {
            StatusCode::OK if response.value["Id"].as_str().is_some_and(hex_id) => {
                Ok(Some(response.value))
            }
            StatusCode::NOT_FOUND => Ok(None),
            _ => Err(Error::message("读取数据库容器详情失败")),
        }
    }

    pub(crate) async fn start(&self, id: &str, network: &str) -> Result<()> {
        let (status, bytes) = timeout(
            WRITE,
            self.service().engine.request(
                Method::POST,
                &format!("/containers/{id}/start"),
                64 << 10,
            ),
        )
        .await
        .map_err(|_| Error::message("容器启动未确认"))??;
        if matches!(
            status,
            StatusCode::NO_CONTENT | StatusCode::OK | StatusCode::NOT_MODIFIED
        ) {
            return Ok(());
        }
        let message = String::from_utf8_lossy(&bytes);
        if message.contains("network") && message.contains("not found") {
            Err(Error::message(format!(
                "容器启动失败（面板数据库网络 {network} 不存在）"
            )))
        } else {
            Err(Error::message("容器启动失败"))
        }
    }

    async fn post(&self, route: &str, body: &Value) -> Result<(StatusCode, Bytes)> {
        timeout(
            WRITE,
            self.service().engine.request_body(
                Method::POST,
                route,
                64 << 10,
                Some(body.to_string().into()),
            ),
        )
        .await
        .map_err(|_| Error::message("Docker 请求超时，操作结果未确认"))?
    }

    pub(crate) async fn stop(&self, id: &str) -> Result<()> {
        self.change(
            Method::POST,
            &format!("/containers/{id}/stop?t=10"),
            &[StatusCode::NO_CONTENT, StatusCode::NOT_MODIFIED],
            "停止数据库容器失败",
        )
        .await
    }

    pub(crate) async fn remove_container(&self, id: &str) -> Result<()> {
        self.change(
            Method::DELETE,
            &format!("/containers/{id}?v=false"),
            &[StatusCode::NO_CONTENT, StatusCode::NOT_FOUND],
            "删除数据库容器失败",
        )
        .await
    }

    pub(crate) async fn remove_volume(&self, name: &str) -> Result<()> {
        self.change(
            Method::DELETE,
            &format!("/volumes/{}", encode_id(name)),
            &[StatusCode::NO_CONTENT, StatusCode::NOT_FOUND],
            "数据库容器已删除，但持久卷删除失败",
        )
        .await
    }

    async fn change(
        &self,
        method: Method,
        path: &str,
        accepted: &[StatusCode],
        message: &'static str,
    ) -> Result<()> {
        let (status, _) = timeout(
            WRITE,
            self.service().engine.request(method, path, 64 * 1024),
        )
        .await
        .map_err(|_| Error::message("Docker 请求超时，操作结果未确认"))??;
        if accepted.contains(&status) {
            Ok(())
        } else {
            Err(Error::message(message))
        }
    }
}
