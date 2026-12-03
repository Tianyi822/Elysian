use super::{
    Docker, Error, MAX_JSON, Result, Service,
    container_operations::{self, DOMAIN, Task, access, rejected},
    targets::{Target, TargetNotes},
};
use crate::{
    maintenance::Permit,
    task_records::{Identity, Reference, State, hex_id, id_for_request},
};
use axum::http::{Method, StatusCode};
use serde::Serialize;
use serde_json::{Map, Value, json, value::RawValue};
use sha2::{Digest, Sha256};
use std::{collections::BTreeMap, future::Future, io, sync::Arc, time::Duration};
use tokio::{sync::oneshot, time::timeout};
use tokio_util::sync::CancellationToken;

const MIB: i64 = 1 << 20;
const UNKNOWN: &str = "容器更新结果未确认，请回读配置并核实原操作";

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Input {
    pub(crate) id: String,
    request_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    restart_policy: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    restart_max_retries: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none", rename = "memoryMiB")]
    memory_mib: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    cpu_millis: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pids_limit: Option<i64>,
}

impl Input {
    pub(crate) fn parse(raw: &str) -> std::result::Result<Self, &'static str> {
        let fields: BTreeMap<String, Box<RawValue>> =
            serde_json::from_str(raw).map_err(|_| "容器更新参数无效")?;
        let identity = |key| {
            fields
                .get(key)
                .and_then(|value| serde_json::from_str::<String>(value.get()).ok())
                .filter(|id| hex_id(id))
                .ok_or("容器更新需要完整容器 ID 和稳定的 64 位小写十六进制 requestId")
        };
        let number = |key| {
            fields
                .get(key)
                .map(|value| {
                    crate::json_number::exact_integer(value.get())
                        .ok_or("容器更新的资源和重试次数必须为整数")
                })
                .transpose()
        };
        Ok(Self {
            id: identity("id")?,
            request_id: identity("requestId")?,
            restart_policy: fields
                .get("restartPolicy")
                .map(|value| {
                    serde_json::from_str::<String>(value.get())
                        .ok()
                        .filter(|policy| {
                            matches!(
                                policy.as_str(),
                                "no" | "always" | "on-failure" | "unless-stopped"
                            )
                        })
                        .ok_or("重启策略无效")
                })
                .transpose()?,
            restart_max_retries: number("restartMaxRetries")?,
            memory_mib: number("memoryMiB")?,
            cpu_millis: number("cpuMillis")?,
            pids_limit: number("pidsLimit")?,
        })
    }

    fn identity(&self) -> Identity {
        #[derive(Serialize)]
        struct Scoped<'a> {
            operation: &'static str,
            input: &'a Input,
        }
        let bytes = serde_json::to_vec(&Scoped {
            operation: "update/v1",
            input: self,
        })
        .expect("container update identity is serializable");
        Identity {
            id: id_for_request(DOMAIN, &self.request_id),
            request_id: self.request_id.clone(),
            target: self.id.clone(),
            digest: format!("{:x}", Sha256::digest(bytes)),
        }
    }

    pub(crate) fn reference(&self) -> Reference {
        self.identity().reference(DOMAIN)
    }
}

#[derive(Clone, Copy)]
struct Values<'a> {
    policy: &'a str,
    retries: i64,
    memory: i64,
    nano_cpu: i64,
    quota: i64,
    period: i64,
    pids: i64,
}

impl<'a> Values<'a> {
    fn read(host: &'a Value) -> Self {
        let restart = &host["RestartPolicy"];
        Self {
            policy: restart["Name"]
                .as_str()
                .filter(|policy| !policy.is_empty())
                .unwrap_or("no"),
            retries: integer(&restart["MaximumRetryCount"]),
            memory: integer(&host["Memory"]),
            nano_cpu: integer(&host["NanoCpus"]),
            quota: integer(&host["CpuQuota"]),
            period: integer(&host["CpuPeriod"]),
            pids: integer(&host["PidsLimit"]).max(0),
        }
    }

    fn period(self) -> i64 {
        if self.period > 0 {
            self.period
        } else {
            100_000
        }
    }

    fn cpu(self) -> f64 {
        if self.nano_cpu > 0 {
            self.nano_cpu as f64 / 1_000_000.0
        } else if self.quota > 0 {
            self.quota as f64 * 1000.0 / self.period() as f64
        } else {
            0.0
        }
    }

    fn changes(self, after: Self) -> Map<String, Value> {
        let mut changes = Map::new();
        for (name, from, to) in [
            ("restartPolicy", json!(self.policy), json!(after.policy)),
            (
                "restartMaxRetries",
                json!(self.retries),
                json!(after.retries),
            ),
            (
                "memoryMiB",
                json!(self.memory as f64 / MIB as f64),
                json!(after.memory as f64 / MIB as f64),
            ),
            ("cpuMillis", json!(self.cpu()), json!(after.cpu())),
            ("pidsLimit", json!(self.pids), json!(after.pids)),
        ] {
            if from != to || (name == "memoryMiB" && self.memory != after.memory) {
                changes.insert(name.into(), json!({"from":from, "to":to}));
            }
        }
        changes
    }
}

fn integer(value: &Value) -> i64 {
    match value {
        Value::Number(number) => {
            crate::json_number::exact_integer(&number.to_string()).unwrap_or_default()
        }
        _ => 0,
    }
}

fn plan(inspect: &Value, input: &Input) -> Result<Map<String, Value>> {
    let host = &inspect["HostConfig"];
    if !host.is_object() {
        return Err(rejected("容器资源配置无法核实"));
    }
    if input.restart_policy.is_none()
        && input.restart_max_retries.is_none()
        && input.memory_mib.is_none()
        && input.cpu_millis.is_none()
        && input.pids_limit.is_none()
    {
        return Err(rejected("至少提供一项容器配置"));
    }
    let current = Values::read(host);
    let template = inspect["Config"]["Labels"]["elysian.agent.template"]
        .as_str()
        .unwrap_or_default();
    let mut patch = Map::new();
    if input.restart_policy.is_some() || input.restart_max_retries.is_some() {
        let policy = input.restart_policy.as_deref().unwrap_or(current.policy);
        if !matches!(policy, "no" | "always" | "on-failure" | "unless-stopped") {
            return Err(rejected("容器重启策略无效"));
        }
        let retries = if let Some(retries) = input.restart_max_retries {
            if policy != "on-failure" || !(0..=i32::MAX.into()).contains(&retries) {
                return Err(rejected("重试次数仅适用于 on-failure，且须为非负整数"));
            }
            retries
        } else if policy == "on-failure" && current.policy == "on-failure" {
            current.retries
        } else {
            0
        };
        if policy != "no" && (template == "restricted-v1" || host["AutoRemove"] == true) {
            return Err(rejected("该容器仅支持 no 重启策略"));
        }
        if policy != current.policy || retries != current.retries {
            patch.insert(
                "RestartPolicy".into(),
                json!({"Name":policy,"MaximumRetryCount":retries}),
            );
        }
    }
    if let Some(memory) = input.memory_mib {
        if !(0..=i64::MAX / MIB).contains(&memory) || (memory > 0 && memory < 6) {
            return Err(rejected("内存上限须为 0 或至少 6 MiB 的可表示整数"));
        }
        let memory = memory * MIB;
        if memory == 0 && current.memory > 0 {
            return Err(rejected("Docker 原地更新无法解除已有内存上限"));
        }
        if memory != current.memory {
            let swap = integer(&host["MemorySwap"]);
            if (swap > 0 && memory > swap) || integer(&host["MemoryReservation"]) > memory {
                return Err(rejected("新内存上限与现有 swap 或保留内存配置冲突"));
            }
            if !template.is_empty() && (current.memory <= 0 || memory > current.memory) {
                return Err(rejected("Agent 模板只允许收紧内存上限"));
            }
            patch.insert("Memory".into(), json!(memory));
        }
    }
    if let Some(cpu) = input.cpu_millis {
        if !(0..=i64::MAX / 1_000_000).contains(&cpu) {
            return Err(rejected("CPU 上限须为可表示的非负整数"));
        }
        let current_cpu = current.cpu();
        if cpu == 0 && current_cpu > 0.0 {
            return Err(rejected("Docker 原地更新无法解除已有 CPU 上限"));
        }
        if cpu as f64 != current_cpu {
            if !template.is_empty() && (current_cpu <= 0.0 || cpu as f64 > current_cpu) {
                return Err(rejected("Agent 模板只允许收紧 CPU 上限"));
            }
            if current.nano_cpu == 0 && (current.period > 0 || current.quota > 0) {
                let quota = cpu
                    .checked_mul(current.period())
                    .filter(|product| product % 1000 == 0 && product / 1000 >= 1000)
                    .ok_or_else(|| rejected("当前 CPU 周期无法精确表示指定上限"))?;
                patch.insert("CpuQuota".into(), json!(quota / 1000));
            } else {
                if cpu < 10 {
                    return Err(rejected("CPU 上限至少为 10 毫核"));
                }
                patch.insert("NanoCpus".into(), json!(cpu * 1_000_000));
            }
        }
    }
    if let Some(pids) = input.pids_limit {
        if !(0..=i32::MAX.into()).contains(&pids) {
            return Err(rejected("PID 上限须为可表示的非负整数"));
        }
        if pids != current.pids {
            if !template.is_empty() && (pids == 0 || current.pids <= 0 || pids > current.pids) {
                return Err(rejected("Agent 模板只允许收紧 PID 上限"));
            }
            patch.insert("PidsLimit".into(), json!(if pids == 0 { -1 } else { pids }));
        }
    }
    Ok(patch)
}

impl Docker {
    pub(crate) async fn update_agent_container<F>(
        &self,
        input: Input,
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
                .run_update(input, check_registration, authorize, reply)
                .await;
        })
        .map_err(rejected)?;
        receipt
            .await
            .map_err(|_| Error::message("容器更新受理结果未确认"))?
    }
}

impl Service {
    async fn update_target(&self, id: &str) -> Result<(Value, TargetNotes)> {
        let (response, target) = timeout(Duration::from_secs(15), self.read_host_target(id))
            .await
            .map_err(|_| rejected("获取容器配置超时"))?
            .map_err(rejected)?;
        match target {
            Target::Database => return Err(rejected("数据库容器配置须通过所属领域处理")),
            Target::Website => return Err(rejected("网站容器的配置与命令须通过所属领域处理")),
            _ => self.check_agent_lifecycle_target(&response.value, false)?,
        }
        let notes = TargetNotes::for_inspect(&response.value, target)?;
        Ok((response.value, notes))
    }

    async fn run_update<F>(
        &self,
        input: Input,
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
        let mut task = Task::accepted(input.identity());
        let prior = async || {
            let (store, reference) = (store.clone(), task.reference());
            access(move || store.container_operation(&reference))
                .await
                .map_err(rejected)
        };
        let admit = async {
            authorize.await?;
            if let Some(found) = prior().await? {
                return Err(AdmissionError::Prior(Box::new(found)));
            }
            let reservation = match store.reserve(&input.id) {
                Ok(reservation) => reservation,
                Err(error) => {
                    return Err(prior().await?.map_or_else(
                        || AdmissionError::Rejected(rejected(error)),
                        |found| AdmissionError::Prior(Box::new(found)),
                    ));
                }
            };
            let (before, notes) = self.update_target(&input.id).await?;
            let name = notes.name;
            let database = store.reserve_database(&input.id, &name).map_err(rejected)?;
            store.verify(&input.id, &name).await.map_err(rejected)?;
            check_registration(input.id.clone()).await?;
            plan(&before, &input)?;
            let (actor, accepted) = (store.clone(), task.clone());
            let active = access(move || actor.accept_operation(&accepted))
                .await
                .map_err(|error| Error::message(format!("容器更新受理结果未确认：{error}")))?;
            Ok((reservation, database, active))
        }
        .await;
        let (_reservation, _database, active) = match admit {
            Ok(guards) => guards,
            Err(AdmissionError::Prior(task)) => {
                let _ = reply.send(Ok(*task));
                return;
            }
            Err(AdmissionError::Rejected(error)) => {
                let _ = reply.send(Err(error));
                return;
            }
        };
        let _ = reply.send(Ok(task.clone()));
        task.stage = "dispatched".into();
        if persist(store, &task).await.is_err() {
            return;
        }
        match self
            .execute_update(&input, &active.cancel, check_registration)
            .await
        {
            Ok(result) => {
                task.state = State::Succeeded;
                task.stage = "completed".into();
                task.result = Some(
                    serde_json::value::to_raw_value(&result).expect("serializable update receipt"),
                );
            }
            Err(UpdateError::Preflight(error)) => {
                task.state = State::Failed;
                task.stage = "preflight-rejected".into();
                task.error_code = "docker-operation-rejected".into();
                task.message = error.to_string();
            }
            Err(UpdateError::Unconfirmed) => {
                task.state = State::Unknown;
                task.error_code = "docker-container-update-unknown".into();
                task.message = UNKNOWN.into();
            }
        }
        let _ = persist(store, &task).await;
    }

    async fn execute_update<F>(
        &self,
        input: &Input,
        cancel: &CancellationToken,
        check_registration: impl Fn(String) -> F,
    ) -> std::result::Result<Value, UpdateError>
    where
        F: Future<Output = Result<()>>,
    {
        let before = tokio::select! {
            biased;
            () = cancel.cancelled() => return Err(UpdateError::Preflight(rejected("容器更新已取消"))),
            result = timeout(Duration::from_secs(30), async {
                check_registration(input.id.clone()).await?;
                let (before, notes) = self.update_target(&input.id).await?;
                let patch = plan(&before, input)?;
                Ok::<_, Error>((before, patch, notes))
            }) => result.map_err(|_| UpdateError::Preflight(rejected("容器更新预检超时")))?
                .map_err(UpdateError::Preflight)?,
        };
        let (before, patch, notes) = before;
        let mut result = json!({"id":input.id, "changes":{}, "warningCount":0, "ownership":notes.ownership, "exposure":notes.exposure});
        if patch.is_empty() {
            return Ok(result);
        }
        let body =
            serde_json::to_vec(&patch).map_err(|error| UpdateError::Preflight(rejected(error)))?;
        if cancel.is_cancelled() {
            return Err(UpdateError::Preflight(rejected("容器更新已取消")));
        }
        tokio::select! {
            biased;
            () = cancel.cancelled() => Err(UpdateError::Unconfirmed),
            receipt = timeout(Duration::from_secs(30), async {
                let route = format!("/containers/{}/update", input.id);
                let response = self.engine.json_request_body(Method::POST, &route, MAX_JSON, Some(body.into()))
                    .await.map_err(|_| UpdateError::Unconfirmed)?;
                if response.status != StatusCode::OK || !response.value.is_object() {
                    return Err(UpdateError::Unconfirmed);
                }
                let warnings = match &response.value["Warnings"] {
                    Value::Null => 0,
                    Value::Array(warnings) => warnings.len(),
                    _ => return Err(UpdateError::Unconfirmed),
                };
                let (after, _) = self.update_target(&input.id).await.map_err(|_| UpdateError::Unconfirmed)?;
                if !plan(&after, input).is_ok_and(|remaining| remaining.is_empty()) {
                    return Err(UpdateError::Unconfirmed);
                }
                result["changes"] = Value::Object(Values::read(&before["HostConfig"]).changes(Values::read(&after["HostConfig"])));
                result["warningCount"] = json!(warnings);
                Ok(result)
            }) => receipt.map_err(|_| UpdateError::Unconfirmed)?,
        }
    }
}

#[derive(Debug)]
enum UpdateError {
    Preflight(Error),
    Unconfirmed,
}

enum AdmissionError {
    Prior(Box<Task>),
    Rejected(Error),
}

impl From<Error> for AdmissionError {
    fn from(error: Error) -> Self {
        Self::Rejected(error)
    }
}

async fn persist(
    store: &Arc<super::container_mutations::Mutations>,
    task: &Task,
) -> io::Result<()> {
    let (store, mut task) = (store.clone(), task.clone());
    container_operations::access(move || store.persist_operation(&mut task)).await
}

#[cfg(test)]
mod tests {
    use super::*;

    fn input(fields: &str) -> Input {
        let raw = format!(
            r#"{{"id":"{}","requestId":"{}"{fields}}}"#,
            "a".repeat(64),
            "b".repeat(64)
        );
        Input::parse(&raw).unwrap_or_else(|error| panic!("{error}: {raw}"))
    }

    #[test]
    fn engine_patch_keeps_existing_limits_and_respects_quota_and_templates() {
        let mut inspect = json!({
            "HostConfig":{"Memory":512 * MIB, "MemorySwap":768 * MIB, "MemoryReservation":128 * MIB,
                "CpuPeriod":25003, "CpuQuota":25003, "PidsLimit":64},
            "Config":{"Labels":{}}
        });
        for args in [
            r#","memoryMiB":0"#,
            r#","cpuMillis":0"#,
            r#","memoryMiB":64"#,
            r#","memoryMiB":800"#,
            r#","cpuMillis":500"#,
            r#","restartPolicy":"always","restartMaxRetries":3"#,
            "",
        ] {
            assert!(plan(&inspect, &input(args)).is_err(), "{args}");
        }
        inspect["HostConfig"]["CpuPeriod"] = json!(25000);
        inspect["HostConfig"]["CpuQuota"] = json!(25000);
        let update = input(
            r#","memoryMiB":2.56e2,"cpuMillis":500.0,"pidsLimit":0,
            "restartPolicy":"on-failure","restartMaxRetries":3"#,
        );
        assert_eq!(
            Value::Object(plan(&inspect, &update).unwrap()),
            json!({
                "Memory":256 * MIB, "CpuQuota":12500, "PidsLimit":-1,
                "RestartPolicy":{"Name":"on-failure","MaximumRetryCount":3}
            })
        );
        inspect["Config"]["Labels"]["elysian.agent.template"] = json!("restricted-v1");
        for args in [
            r#","restartPolicy":"always""#,
            r#","memoryMiB":600"#,
            r#","cpuMillis":1500"#,
            r#","pidsLimit":0"#,
            r#","pidsLimit":80"#,
        ] {
            assert!(plan(&inspect, &input(args)).is_err(), "{args}");
        }
        assert_eq!(
            plan(&inspect, &input(r#","pidsLimit":32"#)).unwrap()["PidsLimit"],
            32
        );
        let raw = format!(
            r#"{{"id":"{}","requestId":"{}","cpuMillis":1.00000000000000000001}}"#,
            "a".repeat(64),
            "b".repeat(64)
        );
        assert!(Input::parse(&raw).is_err());
    }
}
