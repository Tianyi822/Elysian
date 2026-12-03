use super::{
    Ticket, digest,
    events::{Outcome, ToolError},
};
use crate::{
    database::containers::{ProvisionInput, ProvisionRejection, Service},
    platform::capacity::HostCapacity,
};
use serde::Deserialize;
use serde_json::{Value, value::RawValue};
use std::sync::{Arc, LazyLock};
use tokio_util::sync::CancellationToken;

pub(super) const NAME: &str = "database_instances";
pub(super) const PROVISION: &str = "database_provision";
const DESCRIPTOR: &str = include_str!("database-instances-v1.json");
const PROVISION_DESCRIPTOR: &str = include_str!("database-provision-v1.json");
const RETIRED: &str = include_str!("database-retired-catalog.json");

#[derive(Clone, Copy)]
pub(super) struct RetiredTool {
    pub(super) name: &'static str,
    pub(super) descriptor: &'static RawValue,
    parameters: &'static RawValue,
    read_only: bool,
}

static RETIRED_CATALOG: LazyLock<Vec<(String, RetiredTool)>> = LazyLock::new(|| {
    #[derive(Deserialize)]
    struct Descriptor<'a> {
        name: &'a str,
        parameters: &'a RawValue,
        metadata: Metadata,
    }
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Metadata {
        read_only: bool,
    }
    serde_json::from_str::<Vec<&RawValue>>(RETIRED)
        .expect("valid retired database catalog")
        .into_iter()
        .map(|descriptor| {
            let data: Descriptor<'_> =
                serde_json::from_str(descriptor.get()).expect("valid retired database descriptor");
            (
                digest(descriptor.get().as_bytes()),
                RetiredTool {
                    name: data.name,
                    parameters: data.parameters,
                    descriptor,
                    read_only: data.metadata.read_only,
                },
            )
        })
        .collect()
});

pub(super) fn retired_for_digest(expected: &str) -> Option<RetiredTool> {
    RETIRED_CATALOG
        .iter()
        .find(|(id, _)| id == expected)
        .map(|(_, tool)| *tool)
}

pub(crate) fn retired_name(name: &str) -> bool {
    RETIRED_CATALOG.iter().any(|(_, tool)| tool.name == name)
}

pub(crate) fn retired_write(name: &str) -> bool {
    RETIRED_CATALOG
        .iter()
        .any(|(_, tool)| tool.name == name && !tool.read_only)
}

#[derive(Clone)]
pub(super) enum Tool {
    Instances(DatabaseTools),
    Provision(DatabaseTools),
    Retired(RetiredTool),
}

impl Tool {
    pub(super) fn name(&self) -> &'static str {
        match self {
            Self::Instances(_) => NAME,
            Self::Provision(_) => PROVISION,
            Self::Retired(tool) => tool.name,
        }
    }

    pub(super) fn arguments(&self, value: &Value, raw: &RawValue) -> kardia::Result<Arguments> {
        match self {
            Self::Instances(_) => Query::parse(value).map(Arguments::Instances),
            Self::Provision(_) => {
                #[derive(Deserialize)]
                struct Descriptor<'a> {
                    #[serde(borrow)]
                    parameters: &'a RawValue,
                }
                let descriptor: Descriptor<'_> = serde_json::from_str(PROVISION_DESCRIPTOR)
                    .expect("valid database provision descriptor");
                crate::harness::schema::check(descriptor.parameters, raw)
                    .map_err(|error| format!("tool-arguments-rejected: {error}"))?;
                ProvisionInput::parse(raw)
                    .map(Arguments::Provision)
                    .map_err(|error| format!("tool-arguments-rejected: {error}"))
            }
            Self::Retired(tool) => {
                crate::harness::schema::check(tool.parameters, raw)
                    .map_err(|error| format!("tool-arguments-rejected: {error}"))?;
                Ok(Arguments::Retired)
            }
        }
    }

    pub(super) async fn invoke(
        &self,
        arguments: Arguments,
        ticket: Ticket,
        cancel: CancellationToken,
    ) -> Outcome {
        let check = cancel.clone();
        let proof = ticket.clone();
        tokio::task::spawn_blocking(move || proof.consume_backend(&check))
            .await
            .map_err(|_| "数据库工具授权检查异常退出")??;
        tokio::select! {
            biased;
            _ = cancel.cancelled() => Err("调用已取消".into()),
            result = async {
                match (self, arguments) {
                    (Self::Instances(service), Arguments::Instances(query)) => service.instances(query).await,
                    (Self::Provision(service), Arguments::Provision(input)) => service.provision(input, ticket, cancel.clone()).await,
                    (Self::Retired(_), Arguments::Retired) => Err(ToolError::Business {
                        code: "database-retired",
                        message: "数据库独立工具已退役，数据库容器请使用 Docker 工具管理".into(),
                        not_dispatched: true,
                    }),
                    _ => unreachable!("database arguments validated against tool"),
                }
            } => result,
        }
    }
}

pub(super) fn current_descriptors() -> [Box<RawValue>; 2] {
    [DESCRIPTOR, PROVISION_DESCRIPTOR].map(|descriptor| {
        RawValue::from_string(descriptor.trim_end().into()).expect("valid database descriptor")
    })
}

pub(super) fn descriptor(expected: &str) -> Option<Box<RawValue>> {
    static DIGEST: LazyLock<String> = LazyLock::new(|| digest(DESCRIPTOR.trim_end().as_bytes()));
    (expected == DIGEST.as_str()).then(|| {
        RawValue::from_string(DESCRIPTOR.trim_end().into()).expect("valid database descriptor")
    })
}

pub(super) fn provision_descriptor(expected: &str) -> Option<Box<RawValue>> {
    static DIGEST: LazyLock<String> =
        LazyLock::new(|| digest(PROVISION_DESCRIPTOR.trim_end().as_bytes()));
    (expected == DIGEST.as_str()).then(|| {
        RawValue::from_string(PROVISION_DESCRIPTOR.trim_end().into())
            .expect("valid database provision descriptor")
    })
}

#[derive(Clone)]
pub(crate) struct DatabaseTools {
    service: Arc<Service>,
    capacity: HostCapacity,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Query {
    #[serde(default)]
    engine: String,
    #[serde(default)]
    version: String,
}

pub(super) enum Arguments {
    Instances(Query),
    Provision(ProvisionInput),
    Retired,
}

impl Query {
    fn parse(value: &Value) -> kardia::Result<Self> {
        let arguments: Self = serde_json::from_value(value.clone())
            .map_err(|_| "tool-arguments-rejected: 数据库实例工具参数无效")?;
        if value.get("engine").is_some()
            && !matches!(arguments.engine.as_str(), "MySQL" | "MariaDB" | "Redis")
        {
            return Err("tool-arguments-rejected: 数据库引擎不受支持".into());
        }
        Ok(arguments)
    }
}

impl DatabaseTools {
    pub(crate) fn new(service: Arc<Service>, capacity: HostCapacity) -> Self {
        Self { service, capacity }
    }

    async fn instances(&self, query: Query) -> Outcome {
        self.service
            .instances_report(&query.engine, &query.version, &self.capacity)
            .await
            .map_err(|error| match error.0 {
                400..=499 => ToolError::Business {
                    code: "database-request-rejected",
                    message: error.1,
                    not_dispatched: false,
                },
                _ => error.1.into(),
            })
    }

    async fn provision(
        &self,
        input: ProvisionInput,
        ticket: Ticket,
        cancel: CancellationToken,
    ) -> Outcome {
        self.service
            .clone()
            .submit_provision(input, self.capacity.clone(), cancel, ticket)
            .await
            .map_err(|rejection| match rejection {
                ProvisionRejection::BeforeDispatch(code, message) => ToolError::Business {
                    code,
                    message,
                    not_dispatched: true,
                },
                ProvisionRejection::Indeterminate => {
                    "数据库部署受理结果未确认，请按原请求编号核实".into()
                }
            })
    }
}

#[cfg(test)]
mod tests;
