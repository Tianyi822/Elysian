mod ledger;
mod spec;
mod task;
#[cfg(test)]
mod tests;

use super::{
    Container, Docker, Error, MAX_JSON, Response, Result, Service, encode_id,
    inventory::text,
    targets::{Target, classify_labels},
    views,
};
use crate::task_records::hex_id;
use axum::http::StatusCode;
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
    time::Duration,
};
use time::{OffsetDateTime, format_description::well_known::Rfc3339};
use tokio::time::{Instant, timeout};

pub(crate) use ledger::Task;
pub(crate) use task::Submission;

pub(super) const ENGINE_TIMEOUT: Duration = Duration::from_secs(30);
const HEALTH_WAIT: Duration = Duration::from_secs(60);
const PREVIEW_LIFETIME: Duration = Duration::from_secs(15 * 60);
const MAX_PREVIEWS: usize = 64;
const MARKER: &str = "site.elysian.recreate-request";

#[derive(Clone, Default, Deserialize)]
#[serde(default, deny_unknown_fields, rename_all = "camelCase")]
pub(crate) struct Patch {
    #[serde(deserialize_with = "null_default")]
    image_id: String,
    ports: Option<Vec<spec::PortInput>>,
    #[serde(deserialize_with = "null_default")]
    env: Vec<spec::Environment>,
    mounts: Option<Vec<Mount>>,
}

#[derive(Clone, Deserialize, Serialize, Eq, PartialEq)]
#[serde(default, deny_unknown_fields, rename_all = "camelCase")]
#[derive(Default)]
struct Mount {
    kind: String,
    source: String,
    target: String,
    read_only: bool,
}

#[derive(Clone, Deserialize, Serialize)]
struct Change {
    field: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    before: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    after: String,
}

impl Change {
    fn new(field: impl Into<String>, before: impl Into<String>, after: impl Into<String>) -> Self {
        Self {
            field: field.into(),
            before: before.into(),
            after: after.into(),
        }
    }
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Preview {
    plan_id: String,
    revision: String,
    id: String,
    expires_at: String,
    changes: Vec<Change>,
    running: bool,
    writable_changes: Option<usize>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    retained_mount_targets: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    health_wait_seconds: Option<u64>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Configuration {
    container: Container,
    argv: Vec<String>,
    mounts: Vec<Mount>,
    #[serde(skip_serializing_if = "str::is_empty")]
    compose_project: String,
    #[serde(skip_serializing_if = "str::is_empty")]
    compose_service: String,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    compose_managed: bool,
    #[serde(skip_serializing_if = "str::is_empty")]
    compose_workspace: String,
    #[serde(skip_serializing_if = "str::is_empty")]
    blocked_reason: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    latest: Option<Task>,
}

#[derive(Clone)]
struct Plan {
    preview: Preview,
    scope: [u8; 32],
    allow_sensitive: bool,
    expires: Instant,
    patch: Patch,
    source: [u8; 32],
    create: [u8; 32],
}

#[derive(Default)]
pub(super) struct Plans(Arc<Mutex<HashMap<String, Plan>>>);

impl Plans {
    fn insert(&self, id: String, plan: Plan) -> Result<()> {
        let expires = plan.expires;
        {
            let mut entries = self.0.lock().unwrap();
            entries.retain(|_, plan| Instant::now() < plan.expires);
            if entries.len() >= MAX_PREVIEWS {
                return Err(Error::http(
                    StatusCode::CONFLICT,
                    "待确认的重建预览过多，请稍后重试",
                ));
            }
            entries.insert(id.clone(), plan);
        }
        let entries = Arc::downgrade(&self.0);
        tokio::spawn(async move {
            tokio::time::sleep_until(expires).await;
            if let Some(entries) = entries.upgrade() {
                entries.lock().unwrap().remove(&id);
            }
        });
        Ok(())
    }

    fn lookup(&self, submission: &Submission, scope: [u8; 32]) -> Result<Plan> {
        self.0
            .lock()
            .unwrap()
            .get(&submission.plan_id)
            .filter(|plan| {
                plan.scope == scope
                    && plan.preview.id == submission.id
                    && plan.preview.revision == submission.revision
                    && Instant::now() < plan.expires
            })
            .cloned()
            .ok_or_else(|| Error::http(StatusCode::CONFLICT, "预览无效或已过期，请重新预览"))
    }

    fn remove(&self, id: &str) {
        self.0.lock().unwrap().remove(id);
    }
}

struct Source(Response);

impl Source {
    fn parse(response: Response, id: &str) -> Result<Self> {
        let source = Self(response);
        if !source.config().is_object()
            || !source.host().is_object()
            || !source.raw()["State"].is_object()
            || source.name().is_empty()
            || source.image().is_empty()
        {
            return Err(Error::invalid_request("容器配置无法完整读取"));
        }
        if text(&source.raw()["Id"]) != id {
            return Err(Error::invalid_request("容器详情与请求 ID 不匹配"));
        }
        Ok(source)
    }

    fn raw(&self) -> &Value {
        &self.0.value
    }
    fn config(&self) -> &Value {
        &self.raw()["Config"]
    }
    fn host(&self) -> &Value {
        &self.raw()["HostConfig"]
    }
    fn labels(&self) -> &Value {
        &self.config()["Labels"]
    }
    fn name(&self) -> &str {
        let name = text(&self.raw()["Name"]);
        name.strip_prefix('/').unwrap_or(name)
    }
    fn image(&self) -> &str {
        text(&self.raw()["Image"])
    }
    fn running(&self) -> bool {
        self.raw()["State"]["Running"] == true
    }
    fn status(&self) -> &str {
        text(&self.raw()["State"]["Status"])
    }
    fn health(&self) -> &str {
        text(&self.raw()["State"]["Health"]["Status"])
    }
    fn has_healthcheck(&self) -> bool {
        self.config()["Healthcheck"]["Test"]
            .get(0)
            .and_then(Value::as_str)
            .is_some_and(|test| test != "NONE")
    }
    fn healthy(&self) -> bool {
        !self.has_healthcheck() || self.health() == "healthy"
    }
    fn policy(&self) -> Value {
        match text(&self.host()["RestartPolicy"]["Name"]) {
            "" => disabled_policy(),
            _ => self.host()["RestartPolicy"].clone(),
        }
    }

    fn fingerprint(&self) -> [u8; 32] {
        fingerprint(&json!([
            self.raw()["Id"],
            self.image(),
            self.name(),
            self.config(),
            self.host(),
            self.raw()["Mounts"],
            self.running(),
            self.status(),
            self.raw()["NetworkSettings"]["Networks"]
                .as_object()
                .map(|networks| {
                    networks
                        .iter()
                        .map(|(name, row)| {
                            (
                                name,
                                json!([row["Aliases"], row["DriverOpts"], row["IPAMConfig"],]),
                            )
                        })
                        .collect::<HashMap<_, _>>()
                })
        ]))
    }

    fn argv(&self) -> Vec<String> {
        let program = text(&self.raw()["Path"]);
        if program.is_empty() {
            return Vec::new();
        }
        let mut argv = vec![program.to_owned()];
        argv.extend(
            serde_json::from_value::<Vec<String>>(self.raw()["Args"].clone()).unwrap_or_default(),
        );
        argv
    }
    fn mounts(&self) -> Vec<Mount> {
        self.raw()["Mounts"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|row| {
                let kind = text(&row["Type"]);
                Mount {
                    kind: kind.to_owned(),
                    source: text(&row[if kind == "volume" { "Name" } else { "Source" }]).to_owned(),
                    target: text(&row["Destination"]).to_owned(),
                    read_only: row["RW"] == false,
                }
            })
            .collect()
    }
    fn compose(&self) -> bool {
        [
            "config-hash",
            "container-number",
            "project.working_dir",
            "project.config_files",
            "oneoff",
        ]
        .iter()
        .any(|key| !text(&self.labels()[format!("com.docker.compose.{key}")]).is_empty())
    }

    fn blocked(&self, service: &Service) -> &'static str {
        if service.panel_runtime() == "unknown" {
            return "面板自身容器身份未确认";
        }
        if self.compose() {
            return "该容器由 Compose 管理，请修改所属项目配置后重新部署";
        }
        if self.labels().as_object().is_some_and(|labels| {
            labels.keys().any(|key| {
                key.starts_with("com.docker.swarm.") || key.starts_with("io.kubernetes.")
            })
        }) {
            return "该容器由编排系统管理，请在所属系统修改配置";
        }
        if service.is_panel_container(self.raw()) {
            return "面板自身和内部容器不可重建";
        }
        match classify_labels(self.labels()) {
            Target::Database => return "请在数据库管理中维护受管容器",
            Target::Website => return "请在网站管理中维护受管容器",
            Target::Template => return "该容器由 Agent 模板维护",
            Target::Panel | Target::User => {}
            _ => return "面板自身和内部容器不可重建",
        }
        if self.host()["AutoRemove"] == true {
            return "自动删除容器无法保留为恢复副本";
        }
        if !matches!(self.status(), "running" | "created" | "exited") {
            return "容器须处于运行或已停止状态";
        }
        if text(&self.host()["NetworkMode"]).starts_with("container:") {
            return "无法安全复制共享容器网络命名空间";
        }
        for (key, message) in [
            ("Links", "无法安全复现容器配置字段 Links"),
            ("VolumesFrom", "无法安全复现容器配置字段 VolumesFrom"),
            (
                "ContainerIDFile",
                "无法安全复现容器配置字段 ContainerIDFile",
            ),
        ] {
            if nonzero(&self.host()[key]) {
                return message;
            }
        }
        if self.raw()["NetworkSettings"]["Networks"]
            .as_object()
            .is_some_and(|networks| {
                networks
                    .values()
                    .any(|network| nonzero(&network["IPAMConfig"]))
            })
        {
            return "使用固定网络地址的容器须在原部署入口维护";
        }
        ""
    }
}

impl Service {
    async fn recreate_source(&self, id: &str) -> Result<Source> {
        if !hex_id(id) {
            return Err(Error::invalid_request("容器 ID 无效，须使用完整 ID"));
        }
        let response = self
            .recreate_read(&format!("/containers/{}/json", encode_id(id)))
            .await
            .map_err(|_| Error::invalid_request("无法读取容器配置"))?;
        if response.status != StatusCode::OK {
            return Err(Error::invalid_request("无法读取容器配置"));
        }
        Source::parse(response, id)
    }

    async fn recreate_read(&self, route: &str) -> Result<Response> {
        timeout(ENGINE_TIMEOUT, self.engine.json(route, MAX_JSON))
            .await
            .map_err(|_| Error::message("Docker 请求超时"))?
    }

    pub(crate) async fn recreate_configuration(&self, id: &str) -> Result<Configuration> {
        let source = self.recreate_source(id).await?;
        let latest = self.recreate_history()?.latest(id).await?;
        let labels = source.labels();
        let compose_managed = source.compose();
        let compose_workspace = if compose_managed {
            let root = clean_path(&format!("{}/elysian/apps", self.policy.mount_root));
            let dir = clean_path(text(&labels["com.docker.compose.project.working_dir"]));
            dir.strip_prefix(&format!("{root}/"))
                .and_then(|path| path.split('/').next())
                .filter(|slug| super::valid_web_id(slug))
                .unwrap_or_default()
                .to_owned()
        } else {
            String::new()
        };
        let reason = if latest
            .as_ref()
            .is_some_and(|task| task.recreate.backup_name == source.name())
        {
            "该容器是停用的恢复副本"
        } else {
            source.blocked(self)
        };
        Ok(Configuration {
            container: views::container(source.raw(), &source.0.body, self.self_id())?,
            argv: source.argv(),
            mounts: source.mounts(),
            compose_project: text(&labels["com.docker.compose.project"]).to_owned(),
            compose_service: text(&labels["com.docker.compose.service"]).to_owned(),
            compose_managed,
            compose_workspace,
            blocked_reason: reason,
            latest: latest.map(Task::public),
        })
    }

    pub(crate) async fn preview_recreate(
        &self,
        id: &str,
        patch: Patch,
        session: &str,
    ) -> Result<Preview> {
        self.preview_scoped_recreate(id, patch, Scope::Web(session))
            .await
    }

    pub(crate) async fn preview_agent_recreate(
        &self,
        id: &str,
        patch: Patch,
        run: &str,
    ) -> Result<Preview> {
        self.preview_scoped_recreate(id, patch, Scope::Agent(run))
            .await
    }

    pub(crate) fn recreate_approval_notes(&self, input: &Submission, run: &str) -> Vec<String> {
        let Ok(plan) = self
            .recreate_plans
            .lookup(input, Scope::Agent(run).digest())
        else {
            return vec!["重建预览已失效，请重新预览".into()];
        };
        let preview = plan.preview;
        let mut notes = vec!["沿用原启动命令。原容器保留为停用恢复副本".into()];
        if preview.running {
            notes.push("切换期间服务短暂停止".into());
        }
        if let Some(seconds) = preview.health_wait_seconds {
            notes.push(format!("新容器健康核验最多等待 {seconds} 秒"));
        }
        notes.extend(
            preview
                .retained_mount_targets
                .into_iter()
                .map(|target| format!("沿用挂载 · {target}")),
        );
        notes.extend(preview.changes.into_iter().map(|change| {
            let mut note = change.field;
            if !change.before.is_empty() {
                note.push_str(&format!(" · 原值 {}", change.before));
            }
            if !change.after.is_empty() {
                note.push_str(&format!(" · 目标 {}", change.after));
            }
            note
        }));
        notes
    }

    async fn preview_scoped_recreate(
        &self,
        id: &str,
        patch: Patch,
        scope: Scope<'_>,
    ) -> Result<Preview> {
        let allow_sensitive = matches!(scope, Scope::Web(_));
        let (source, spec) = self.prepare_recreate(id, &patch, allow_sensitive).await?;
        let writable_changes = self
            .recreate_read(&format!("/containers/{id}/changes"))
            .await
            .ok()
            .filter(|response| response.status == StatusCode::OK)
            .and_then(|response| response.value.as_array().map(Vec::len));
        let preview = Preview {
            plan_id: token()?,
            revision: token()?,
            id: id.to_owned(),
            expires_at: (OffsetDateTime::now_utc() + PREVIEW_LIFETIME)
                .replace_nanosecond(0)
                .expect("valid precision")
                .format(&Rfc3339)
                .map_err(|_| Error::message("无法生成重建预览"))?,
            changes: spec.changes,
            running: source.running(),
            writable_changes,
            retained_mount_targets: source
                .mounts()
                .into_iter()
                .filter(|mount| {
                    patch
                        .mounts
                        .as_ref()
                        .is_none_or(|mounts| mounts.contains(mount))
                })
                .map(|mount| mount.target)
                .collect(),
            health_wait_seconds: (source.running() && source.has_healthcheck())
                .then_some(HEALTH_WAIT.as_secs()),
        };
        self.recreate_plans.insert(
            preview.plan_id.clone(),
            Plan {
                preview: preview.clone(),
                scope: scope.digest(),
                allow_sensitive,
                expires: Instant::now() + PREVIEW_LIFETIME,
                patch,
                source: source.fingerprint(),
                create: fingerprint(&spec.body),
            },
        )?;
        Ok(preview)
    }

    async fn prepare_recreate(
        &self,
        id: &str,
        patch: &Patch,
        allow_sensitive: bool,
    ) -> Result<(Source, spec::Spec)> {
        let source = self.recreate_source(id).await?;
        let reason = source.blocked(self);
        if !reason.is_empty() {
            return Err(Error::invalid_request(reason));
        }
        let history = self.recreate_history()?;
        if history
            .latest(id)
            .await?
            .is_some_and(|task| task.recreate.backup_name == source.name())
        {
            return Err(Error::invalid_request("该容器是停用的恢复副本"));
        }
        let spec = self.build_recreate(&source, patch, allow_sensitive).await?;
        Ok((source, spec))
    }

    fn recreate_history(&self) -> Result<&Arc<super::container_mutations::Mutations>> {
        self.mutations
            .as_ref()
            .ok_or_else(|| Error::http(StatusCode::SERVICE_UNAVAILABLE, "容器操作服务未就绪"))
    }
}

enum Scope<'a> {
    Web(&'a str),
    Agent(&'a str),
}

impl Scope<'_> {
    fn digest(self) -> [u8; 32] {
        let (prefix, id) = match self {
            Self::Web(id) => ("web:", id),
            Self::Agent(id) => ("agent:", id),
        };
        let mut hash = Sha256::new();
        hash.update(prefix);
        hash.update(id);
        hash.finalize().into()
    }
}

fn token() -> Result<String> {
    let mut raw = [0u8; 32];
    getrandom::fill(&mut raw).map_err(|_| Error::message("无法生成重建预览"))?;
    Ok(raw.iter().map(|byte| format!("{byte:02x}")).collect())
}

fn fingerprint(value: &Value) -> [u8; 32] {
    Sha256::digest(value.to_string().as_bytes()).into()
}

fn null_default<'de, T: Deserialize<'de> + Default, D: Deserializer<'de>>(
    decoder: D,
) -> std::result::Result<T, D::Error> {
    Option::<T>::deserialize(decoder).map(Option::unwrap_or_default)
}

fn nonzero(value: &Value) -> bool {
    !(value.is_null()
        || value == false
        || value == 0
        || value == ""
        || value.as_array().is_some_and(Vec::is_empty)
        || value.as_object().is_some_and(serde_json::Map::is_empty))
}

fn disabled_policy() -> Value {
    json!({"Name": "no", "MaximumRetryCount": 0})
}

fn clean_path(path: &str) -> String {
    let mut parts = Vec::new();
    for name in path.split('/') {
        match name {
            "" | "." => {}
            ".." if parts.last().is_some_and(|part| *part != "..") => {
                parts.pop();
            }
            ".." if path.starts_with('/') => {}
            name => parts.push(name),
        }
    }
    let clean = parts.join("/");
    if path.starts_with('/') {
        format!("/{clean}")
    } else {
        clean
    }
}
