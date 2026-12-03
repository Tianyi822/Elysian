use super::{
    API_PREFIX, Docker, Error, Result, Service,
    agent_service::read_credentials,
    container_mutations::Mutations,
    container_operations::{DOMAIN, Task, access, rejected},
    targets::{Target, TargetNotes},
    transport_error,
};
use crate::{
    maintenance::Permit,
    task_records::{Identity, Reference, State, hex_id, id_for_request},
    unix_http,
};
use axum::{
    body::Bytes,
    http::{Method, StatusCode},
};
use elysian_go_compat::{escape_json_for_go, repair_utf8};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json, value::to_raw_value};
use sha2::{Digest, Sha256};
use std::{future::Future, io, path::Path, sync::Arc, time::Duration};
use tokio::{sync::oneshot, time::timeout};
use tokio_util::sync::CancellationToken;

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct Input {
    id: String,
    request_id: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    argv: Vec<String>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    workdir: String,
    #[serde(default, skip_serializing)]
    database_change: Option<RetiredDatabaseChange>,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct RetiredDatabaseChange {
    action: String,
    name: String,
    expected_revision: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    charset: String,
}

impl Input {
    pub(crate) fn parse(raw: &str) -> std::result::Result<Self, &'static str> {
        let input: Self = serde_json::from_str(raw).map_err(|_| "容器命令参数无效")?;
        if !hex_id(&input.id) || !hex_id(&input.request_id) {
            return Err("容器命令需要完整容器 ID 和稳定的 64 位小写十六进制 requestId");
        }
        Ok(input)
    }

    fn validate(&self) -> Result<()> {
        if self.argv.len() > 64
            || self.workdir.len() > 1024
            || self.workdir.contains('\0')
            || self
                .argv
                .iter()
                .any(|arg| arg.len() > 16384 || arg.contains('\0'))
        {
            return Err(rejected("容器命令参数无效或超限"));
        }
        if !self.workdir.is_empty() && !self.workdir.starts_with('/') {
            return Err(rejected("容器工作目录必须为绝对路径"));
        }
        if self.argv.first().is_none_or(String::is_empty) {
            return Err(rejected("容器命令不能为空"));
        }
        Ok(())
    }

    fn identity(&self, host_scope: bool, historical: bool) -> Identity {
        #[derive(Serialize)]
        struct Scoped<'a> {
            operation: &'static str,
            input: &'a Input,
        }
        #[derive(Serialize)]
        #[serde(rename_all = "camelCase")]
        struct Historical<'a> {
            #[serde(flatten)]
            input: &'a Input,
            database_change: &'a RetiredDatabaseChange,
        }
        let encoded = match (
            host_scope,
            self.database_change.as_ref().filter(|_| historical),
        ) {
            (true, _) => serde_json::to_string(&Scoped {
                operation: "exec/v4",
                input: self,
            }),
            (false, Some(database_change)) => serde_json::to_string(&Historical {
                input: self,
                database_change,
            }),
            (false, None) => serde_json::to_string(self),
        }
        .expect("serializable container exec identity");
        Identity {
            id: id_for_request(DOMAIN, &self.request_id),
            target: self.id.clone(),
            request_id: self.request_id.clone(),
            digest: format!("{:x}", Sha256::digest(escape_json_for_go(&encoded))),
        }
    }

    pub(crate) fn reference(&self, host_scope: bool, historical: bool) -> Reference {
        self.identity(host_scope, historical).reference(DOMAIN)
    }
}

impl Docker {
    pub(crate) async fn submit_container_exec<F>(
        &self,
        input: Input,
        host_scope: bool,
        permit: Option<Permit>,
        check_registration: impl Fn(String) -> F + Send + Sync + 'static,
        authorize: impl Future<Output = Result<()>> + Send + 'static,
    ) -> Result<Task>
    where
        F: Future<Output = Result<()>> + Send,
    {
        let docker = self.clone();
        let (reply, receipt) = oneshot::channel();
        self.start_mutation(permit, async move {
            let Some(service) = docker.service() else {
                let _ = reply.send(Err(rejected("Docker 能力未配置")));
                return;
            };
            service
                .run_container_exec(input, host_scope, check_registration, authorize, reply)
                .await;
        })
        .map_err(rejected)?;
        receipt
            .await
            .map_err(|_| Error::message("容器命令受理结果未确认"))?
    }
}

impl Service {
    async fn exec_target(&self, id: &str, host_scope: bool) -> Result<TargetNotes> {
        let (response, target) = timeout(Duration::from_secs(15), self.read_host_target(id))
            .await
            .map_err(|_| rejected("获取容器配置超时"))?
            .map_err(rejected)?;
        match target {
            Target::Database => {
                return Err(rejected(
                    "数据库容器不支持执行任意命令；接管的容器需要任意命令时请先在数据库页解除接管",
                ));
            }
            Target::Website => return Err(rejected("网站容器的配置与命令须通过所属领域处理")),
            _ => self.check_agent_lifecycle_target(&response.value, !host_scope)?,
        }
        TargetNotes::for_inspect(&response.value, target)
    }

    async fn run_container_exec<F>(
        &self,
        input: Input,
        host_scope: bool,
        check_registration: impl Fn(String) -> F,
        authorize: impl Future<Output = Result<()>>,
        reply: oneshot::Sender<Result<Task>>,
    ) where
        F: Future<Output = Result<()>>,
    {
        let store = self
            .mutations
            .as_ref()
            .expect("container operations are configured");
        let mut task = Task::accepted(input.identity(host_scope, false));
        let prior = async || {
            let (store, reference) = (store.clone(), task.reference());
            access(move || store.container_operation(&reference))
                .await
                .map_err(rejected)
        };
        let (reservation, database, active) = match async {
            authorize.await?;
            if let Some(found) = prior().await? {
                return Ok(Err(found));
            }
            input.validate()?;
            let reservation = match store.reserve(&input.id) {
                Ok(reservation) => reservation,
                Err(error) => {
                    return match prior().await? {
                        Some(found) => Ok(Err(found)),
                        None => Err(rejected(error)),
                    };
                }
            };
            let notes = self.exec_target(&input.id, host_scope).await?;
            let database = store
                .reserve_database(&input.id, &notes.name)
                .map_err(rejected)?;
            store
                .verify(&input.id, &notes.name)
                .await
                .map_err(rejected)?;
            check_registration(input.id.clone()).await?;
            let (actor, accepted) = (store.clone(), task.clone());
            let active = access(move || actor.accept_operation(&accepted))
                .await
                .map_err(|error| Error::message(format!("容器命令受理结果未确认：{error}")))?;
            Ok(Ok((reservation, database, active)))
        }
        .await
        {
            Ok(Ok(admitted)) => admitted,
            Ok(Err(prior)) => {
                let _ = reply.send(Ok(prior));
                return;
            }
            Err(error) => {
                let _ = reply.send(Err(error));
                return;
            }
        };
        let (_reservation, _database) = (reservation, database);
        let _ = reply.send(Ok(task.clone()));
        task.stage = "dispatched".into();
        if store.persist_agent_operation(&task).await.is_err() {
            return;
        }
        let notes = tokio::select! {
            biased;
            () = active.cancel.cancelled() => Err(rejected("容器命令已取消")),
            result = timeout(Duration::from_secs(30), async {
                check_registration(input.id.clone()).await?;
                self.exec_target(&input.id, host_scope).await
            }) => result.unwrap_or_else(|_| Err(rejected("容器命令预检超时"))),
        };
        match notes {
            Err(error) => {
                task.state = State::Failed;
                task.stage = "preflight-rejected".into();
                task.error_code = "docker-operation-rejected".into();
                task.message = error.to_string();
            }
            Ok(notes) => match self
                .run_exec_stream(store, &mut task, input, &active.cancel)
                .await
            {
                Ok(mut result) => {
                    if host_scope {
                        result["ownership"] = notes.ownership.into();
                        result["exposure"] = json!(notes.exposure);
                    }
                    task.state = State::Succeeded;
                    task.stage = "completed".into();
                    task.result =
                        Some(to_raw_value(&result).expect("serializable container exec receipt"));
                }
                Err(_) => {
                    task.state = State::Unknown;
                    task.error_code = "docker-container-operation-unknown".into();
                    task.message = "容器命令结果未确认，请核实实际状态，禁止自动重试".into();
                }
            },
        }
        let _ = store.persist_agent_operation(&task).await;
    }

    async fn run_exec_stream(
        &self,
        store: &Arc<Mutations>,
        task: &mut Task,
        input: Input,
        cancel: &CancellationToken,
    ) -> Result<Value> {
        let uncertain = || Error::message("容器执行流未完整确认");
        let body = json!({
            "AttachStdin":false, "AttachStdout":true, "AttachStderr":true, "Tty":false,
            "Privileged":false, "Cmd":input.argv, "WorkingDir":input.workdir
        });
        let route = format!("/containers/{}/exec", input.id);
        let created = tokio::select! {
            biased;
            () = cancel.cancelled() => return Err(uncertain()),
            response = timeout(Duration::from_secs(15), self.engine.json_request_body(
                Method::POST, &route, 64 << 10, Some(body.to_string().into())
            )) => response.map_err(|_| uncertain())??,
        };
        let id = created.value["Id"]
            .as_str()
            .filter(|id| created.status == StatusCode::CREATED && hex_id(id))
            .ok_or_else(uncertain)?;
        task.exec_id = id.to_owned();
        task.stage = "exec-created".into();
        store
            .persist_agent_operation(task)
            .await
            .map_err(|_| uncertain())?;
        if cancel.is_cancelled() {
            return Err(uncertain());
        }
        task.stage = "exec-start-dispatched".into();
        store
            .persist_agent_operation(task)
            .await
            .map_err(|_| uncertain())?;
        let (output, code) = tokio::select! {
            biased;
            () = cancel.cancelled() => return Err(uncertain()),
            outcome = timeout(Duration::from_secs(600), self.read_exec_stream(&input.id, id))
                => outcome.map_err(|_| uncertain())??,
        };
        let path = store.agent_credentials.clone();
        access(move || output.receipt(&path, &input.id, code))
            .await
            .map_err(|_| Error::message("容器命令输出处理失败"))
    }

    async fn read_exec_stream(&self, container: &str, id: &str) -> Result<(Output, i32)> {
        let uncertain = || Error::message("容器执行流未完整确认");
        let uri = format!("{API_PREFIX}/exec/{id}/start");
        let mut stream = unix_http::open_stream_json(
            self.engine.connect(&uri).await?,
            Method::POST,
            &uri,
            Some(Bytes::from_static(br#"{"Detach":false,"Tty":false}"#)),
        )
        .await
        .map_err(transport_error)?;
        if stream.status != StatusCode::OK {
            return Err(uncertain());
        }
        let mut output = Output::default();
        while let Some(chunk) = stream.next_chunk().await.map_err(transport_error)? {
            output.consume(&chunk)?;
        }
        if output.header_len != 0 || output.remaining != 0 {
            return Err(uncertain());
        }
        let code = self
            .agent_exec_status(container, id)
            .await?
            .filter(|status| !status.running)
            .and_then(|status| status.exit_code)
            .ok_or_else(|| Error::message("容器执行退出状态未确认"))?;
        Ok((output, code))
    }

    pub(super) async fn agent_exec_status(
        &self,
        container: &str,
        id: &str,
    ) -> Result<Option<ExecStatus>> {
        let response = timeout(
            Duration::from_secs(5),
            self.engine.json(&format!("/exec/{id}/json"), 64 << 10),
        )
        .await
        .map_err(|_| Error::message("核实容器命令超时"))??;
        Ok(response.value["Running"]
            .as_bool()
            .filter(|_| {
                response.status == StatusCode::OK && response.value["ContainerID"] == container
            })
            .map(|running| ExecStatus {
                running,
                exit_code: response.value["ExitCode"]
                    .as_i64()
                    .and_then(|code| i32::try_from(code).ok()),
            }))
    }
}

pub(super) struct ExecStatus {
    pub(super) running: bool,
    pub(super) exit_code: Option<i32>,
}

#[derive(Default)]
struct Output {
    header: [u8; 8],
    header_len: usize,
    remaining: usize,
    stream: u8,
    stdout: Vec<u8>,
    stderr: Vec<u8>,
    truncated: bool,
}

impl Output {
    fn consume(&mut self, mut bytes: &[u8]) -> Result<()> {
        while !bytes.is_empty() {
            if self.remaining == 0 {
                let count = bytes.len().min(8 - self.header_len);
                self.header[self.header_len..self.header_len + count]
                    .copy_from_slice(&bytes[..count]);
                self.header_len += count;
                bytes = &bytes[count..];
                if self.header_len == 8 {
                    let [stream, 0, 0, 0, size @ ..] = self.header else {
                        return Err(Error::message("容器命令输出帧无效"));
                    };
                    if !matches!(stream, 1 | 2) {
                        return Err(Error::message("容器命令输出帧无效"));
                    }
                    self.stream = stream;
                    self.remaining = u32::from_be_bytes(size) as usize;
                    self.header_len = 0;
                }
                continue;
            }
            let count = bytes.len().min(self.remaining);
            let retain = count.min((65 << 10) - self.stdout.len() - self.stderr.len());
            let destination = if self.stream == 1 {
                &mut self.stdout
            } else {
                &mut self.stderr
            };
            destination.extend_from_slice(&bytes[..retain]);
            self.truncated |= retain != count;
            self.remaining -= count;
            bytes = &bytes[count..];
        }
        Ok(())
    }

    fn receipt(mut self, path: &Path, id: &str, code: i32) -> io::Result<Value> {
        for secret in read_credentials(path, id)? {
            self.stdout = redact(&self.stdout, secret.as_bytes());
            self.stderr = redact(&self.stderr, secret.as_bytes());
        }
        let limit = 64 << 10;
        self.truncated |= self.stdout.len() + self.stderr.len() > limit;
        self.stdout.truncate(limit);
        self.stderr.truncate(limit - self.stdout.len());
        Ok(
            json!({"id":id, "exitCode":code, "stdout":repair_utf8(&self.stdout),
            "stderr":repair_utf8(&self.stderr), "truncated":self.truncated}),
        )
    }
}

fn redact(mut data: &[u8], secret: &[u8]) -> Vec<u8> {
    let mut clean = Vec::with_capacity(data.len());
    while let Some(index) = data.windows(secret.len()).position(|chunk| chunk == secret) {
        clean.extend_from_slice(&data[..index]);
        clean.extend_from_slice(b"[REDACTED]");
        data = &data[index + secret.len()..];
    }
    clean.extend_from_slice(data);
    clean
}
