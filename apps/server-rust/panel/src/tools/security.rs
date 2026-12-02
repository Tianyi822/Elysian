use super::{Ticket, digest, events::Outcome};
use crate::security::{ssh::Ssh, users::Users};
use serde::Serialize;
use serde_json::{
    Value, json,
    value::{RawValue, to_raw_value},
};
use tokio_util::sync::CancellationToken;

#[derive(Clone)]
pub(crate) struct SecurityTools {
    ssh: Ssh,
    users: Users,
}

impl SecurityTools {
    pub(crate) fn new(ssh: Ssh, users: Users) -> Self {
        Self { ssh, users }
    }

    pub(super) async fn invoke(
        &self,
        tool: SecurityRead,
        ticket: Ticket,
        cancel: CancellationToken,
    ) -> Outcome {
        let admission = ticket.clone();
        let check = cancel.clone();
        tokio::task::spawn_blocking(move || admission.consume_backend(&check))
            .await
            .map_err(|_| "安全工具授权检查异常退出")??;
        tokio::select! {
            biased;
            _ = cancel.cancelled() => Err("调用已取消".into()),
            result = async {
                match tool {
                    SecurityRead::Snapshot => self.ssh.agent_snapshot().await.map_err(Into::into),
                    SecurityRead::Users => self.users.agent_list().await.map_err(|_| "读取托管账号失败".into()),
                    SecurityRead::LoginRecords => Ok(self.ssh.agent_login_records().await),
                }
            } => result,
        }
    }
}

#[derive(Clone, Copy)]
pub(super) enum SecurityRead {
    Snapshot,
    Users,
    LoginRecords,
}

impl SecurityRead {
    pub(super) fn name(self) -> &'static str {
        match self {
            Self::Snapshot => "security_snapshot",
            Self::Users => "security_users",
            Self::LoginRecords => "security_login_records",
        }
    }

    pub(super) fn descriptor(self) -> Box<RawValue> {
        #[derive(Serialize)]
        struct Descriptor {
            name: &'static str,
            description: &'static str,
            parameters: Value,
            metadata: Metadata,
        }
        #[derive(Serialize)]
        #[serde(rename_all = "camelCase")]
        struct Metadata {
            domain: &'static str,
            action: &'static str,
            effect: &'static str,
            exposure: &'static str,
            backend: &'static str,
            version: &'static str,
            read_only: bool,
            default: bool,
        }
        let (action, description) = match self {
            Self::Snapshot => (
                "snapshot",
                "读取 SSH 状态、认证策略与密钥指纹，不读取密钥内容",
            ),
            Self::Users => ("users", "读取最多 200 条托管系统账号状态，不含备注"),
            Self::LoginRecords => ("login-records", "读取最多 200 条 SSH 登录记录"),
        };
        to_raw_value(&Descriptor {
            name: self.name(),
            description,
            parameters: json!({"additionalProperties": false, "properties": {}, "type": "object"}),
            metadata: Metadata {
                domain: "security",
                action,
                effect: "read",
                exposure: "agent",
                backend: "domain",
                version: "1",
                read_only: true,
                default: true,
            },
        })
        .expect("SSH tool descriptor is serializable")
    }

    pub(super) fn for_digest(expected: &str) -> Option<(Self, Box<RawValue>)> {
        [Self::Snapshot, Self::Users, Self::LoginRecords]
            .into_iter()
            .find_map(|tool| {
                let raw = tool.descriptor();
                (digest(raw.get().as_bytes()) == expected).then_some((tool, raw))
            })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn security_descriptors_match_the_frozen_catalog() {
        let inventory: Value =
            serde_json::from_str(include_str!("../../../compat/go-inventory.json")).unwrap();
        let tools = inventory["tools"].as_array().unwrap();
        for tool in [
            SecurityRead::Snapshot,
            SecurityRead::Users,
            SecurityRead::LoginRecords,
        ] {
            let row = tools.iter().find(|row| row["name"] == tool.name()).unwrap();
            let expected = row["registryDigest"].as_str().unwrap();
            assert_eq!(digest(tool.descriptor().get().as_bytes()), expected);
            assert_eq!(row["agentDigest"], expected);
            assert_eq!(
                SecurityRead::for_digest(expected).unwrap().0.name(),
                tool.name()
            );
        }
    }
}
