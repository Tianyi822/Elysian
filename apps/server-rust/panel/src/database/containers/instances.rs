use super::{Engine, Error, Service, projection::InstanceView, split_image_ref, valid_version};
use crate::platform::capacity::{HostCapacity, Report as CapacityReport};
use serde::Serialize;
use serde_json::Value;
use std::{cmp::Ordering, collections::HashSet, num::IntErrorKind};

#[derive(Serialize)]
struct InstancesReport<'a> {
    instances: Vec<InstanceView<'a>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    plan: Option<ProvisionPlan<'a>>,
}

#[derive(Serialize)]
#[serde(rename_all = "kebab-case")]
pub(super) enum Action {
    Reuse,
    InstanceStopped,
    AdoptFirst,
    Create,
    PullImageFirst,
    ChooseVersion,
    Insufficient,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct ProvisionPlan<'a> {
    engine: &'static str,
    #[serde(skip_serializing_if = "str::is_empty")]
    version: &'a str,
    pub(super) action: Action,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) instance: Option<InstanceView<'a>>,
    pub(super) reason: String,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    local_image_tags: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    capacity: Option<CapacityReport>,
}

impl<'a> ProvisionPlan<'a> {
    fn new(engine: Engine, version: &'a str, action: Action, reason: impl Into<String>) -> Self {
        Self {
            engine: engine.label(),
            version,
            action,
            instance: None,
            reason: reason.into(),
            local_image_tags: Vec::new(),
            capacity: None,
        }
    }

    fn with_instance(mut self, instance: InstanceView<'a>) -> Self {
        self.instance = Some(instance);
        self
    }
}

impl Service {
    pub(crate) async fn instances_report(
        &self,
        engine: &str,
        version: &str,
        host: &HostCapacity,
    ) -> Result<Value, Error> {
        let engine = if engine.is_empty() {
            None
        } else {
            Some(Engine::from_label(engine).ok_or_else(|| Error::new(400, "数据库引擎不受支持"))?)
        };
        let rows = self.list().await?;
        let instances: Vec<_> = rows
            .iter()
            .map(|row| row.agent_view())
            .filter(|view| engine.is_none_or(|engine| view.engine == engine.label()))
            .collect();
        let plan = match engine {
            Some(engine) => Some(
                self.plan(engine, version, &instances, None, false, host)
                    .await?,
            ),
            None => None,
        };
        serde_json::to_value(InstancesReport { instances, plan })
            .map_err(|_| Error::new(500, "无法生成数据库实例报告"))
    }

    pub(super) async fn plan<'a>(
        &self,
        engine: Engine,
        version: &'a str,
        instances: &[InstanceView<'a>],
        pinned: Option<&str>,
        new_instance: bool,
        host: &HostCapacity,
    ) -> Result<ProvisionPlan<'a>, Error> {
        if version.is_empty() && pinned.is_none() {
            let mut plan = ProvisionPlan::new(
                engine,
                version,
                Action::ChooseVersion,
                "尚未给出明确版本；请与用户确认后使用本地已有的版本，或先拉取镜像",
            );
            plan.local_image_tags = self.local_image_tags(engine).await?;
            return Ok(plan);
        }
        if !valid_version(version) {
            return Err(Error::new(400, "必须指定明确的数据库版本，不能使用 latest"));
        }
        if let Some(id) = pinned {
            return plan_pinned(engine, version, instances, id);
        }
        if !new_instance && let Some(plan) = plan_existing(engine, version, instances) {
            return Ok(plan);
        }
        let tags = self.local_image_tags(engine).await?;
        let mut plan = if !tags.iter().any(|tag| tag == version) {
            ProvisionPlan::new(
                engine,
                version,
                Action::PullImageFirst,
                format!(
                    "本地没有该版本的官方镜像；请先用 docker_image_pull 拉取 {}:{version} 后重新提交。本地已有版本：{}",
                    engine.image_name(),
                    tags.join("、"),
                ),
            )
        } else {
            let host = host.clone();
            let capacity = tokio::task::spawn_blocking(move || host.sample())
                .await
                .map_err(|_| Error::new(500, "采样宿主容量失败"))?;
            let (action, reason) = if let Some(reason) = capacity.unavailable_reason() {
                (
                    Action::Insufficient,
                    format!(
                        "无法确认宿主容量（{reason}），不能新建实例；请与用户确认资源情况或稍后重试"
                    ),
                )
            } else if !capacity.fits_smallest() {
                let (tier, minimum) = CapacityReport::smallest_tier();
                (
                    Action::Insufficient,
                    format!(
                        "宿主可用内存 {} MiB，连最小档位 {tier}（{minimum} MiB）也放不下，不能新建实例；请与用户确认释放内存或改用现有实例",
                        capacity.usable_mib(),
                    ),
                )
            } else {
                (
                    Action::Create,
                    "没有可复用的实例，将新建受管实例；新建需要用户选定资源档位与网络范围".into(),
                )
            };
            let mut plan = ProvisionPlan::new(engine, version, action, reason);
            plan.capacity = Some(capacity);
            plan
        };
        plan.local_image_tags = tags;
        Ok(plan)
    }

    async fn local_image_tags(&self, engine: Engine) -> Result<Vec<String>, Error> {
        let mut tags = Vec::new();
        let mut seen = HashSet::new();
        for image in self.docker.image_tags().await? {
            for reference in image.tags {
                let (repository, tag) = split_image_ref(&reference);
                if Engine::repository(repository) == Some(engine)
                    && valid_version(tag)
                    && seen.insert(tag.to_owned())
                {
                    tags.push(tag.to_owned());
                }
            }
        }
        tags.sort_by(|left, right| version_order(right, left));
        Ok(tags)
    }
}

fn plan_pinned<'a>(
    engine: Engine,
    version: &'a str,
    instances: &[InstanceView<'a>],
    id: &str,
) -> Result<ProvisionPlan<'a>, Error> {
    let instance = instances
        .iter()
        .find(|instance| instance.id == id)
        .ok_or_else(|| Error::new(404, "指定的数据库实例不存在"))?;
    if instance.engine != engine.label() {
        return Err(Error::new(400, "指定的实例不是该引擎的数据库"));
    }
    if !version_matches(instance.version, version) {
        return Err(Error(
            400,
            format!(
                "请求版本 {version} 与指定实例版本 {} 不匹配",
                instance.version
            ),
        ));
    }
    let (action, reason) = if instance.reusable {
        (
            Action::Reuse,
            "指定的实例正在运行且面板持有管理凭据，直接在其中建库建用户".into(),
        )
    } else if instance.adoptable {
        (Action::AdoptFirst, "指定的实例尚未接管；请用户在数据库页对该容器点「接管」并填写管理员凭据，完成后重新提交".into())
    } else {
        (
            Action::InstanceStopped,
            format!("指定的实例当前不可用：{}", instance.reason),
        )
    };
    Ok(ProvisionPlan::new(engine, version, action, reason).with_instance(*instance))
}

fn plan_existing<'a>(
    engine: Engine,
    version: &'a str,
    instances: &[InstanceView<'a>],
) -> Option<ProvisionPlan<'a>> {
    let mut reusable: Option<InstanceView<'_>> = None;
    let mut stopped = None;
    let mut unadopted = None;
    for &instance in instances.iter().filter(|instance| {
        instance.engine == engine.label() && version_matches(instance.version, version)
    }) {
        if instance.reusable {
            if reusable.is_none_or(|current| {
                (instance.version == version)
                    .cmp(&(current.version == version))
                    .then_with(|| version_order(instance.version, current.version))
                    .is_gt()
            }) {
                reusable = Some(instance);
            }
        } else if instance.ownership != "unmanaged" {
            stopped.get_or_insert(instance);
        } else if instance.adoptable {
            unadopted.get_or_insert(instance);
        }
    }
    if let Some(instance) = reusable {
        Some(
            ProvisionPlan::new(
                engine,
                version,
                Action::Reuse,
                "版本匹配的实例正在运行且面板持有管理凭据，直接在其中建库建用户，不新建容器",
            )
            .with_instance(instance),
        )
    } else if let Some(instance) = stopped {
        Some(
            ProvisionPlan::new(
                engine,
                version,
                Action::InstanceStopped,
                "版本匹配的实例已停止；是否启动由用户决定，面板不会自行启动",
            )
            .with_instance(instance),
        )
    } else {
        unadopted.map(|instance| ProvisionPlan::new(engine, version, Action::AdoptFirst,
            "只有未接管的自装容器版本匹配。请用户在数据库页对该容器点「接管」并填写管理员凭据，完成后重新提交；或改用 newInstance 新建独立实例").with_instance(instance))
    }
}

pub(super) fn version_matches(tag: &str, wanted: &str) -> bool {
    wanted.is_empty()
        || tag == wanted
        || tag
            .strip_prefix(wanted)
            .is_some_and(|suffix| suffix.starts_with('.'))
}

fn version_order(left: &str, right: &str) -> Ordering {
    fn segment(part: &str) -> i64 {
        match part.parse::<i64>() {
            Ok(value) => value,
            Err(error)
                if *error.kind() == IntErrorKind::PosOverflow
                    && part.bytes().all(|byte| byte.is_ascii_digit()) =>
            {
                i64::MAX
            }
            Err(_) => 0,
        }
    }
    left.split('.')
        .map(segment)
        .cmp(right.split('.').map(segment))
}
