use crate::{
    docker::Docker,
    harness::{
        batch::runtime::{BatchTools, ToolFuture, ToolIntent},
        state::batch_execution::Failure,
    },
    maintenance::{Error as MaintenanceError, Maintenance},
    tools::docker::ReadTools,
};
use tokio_util::sync::CancellationToken;

/// Assemble the persisted batch dispatch port with the same domain views as Web.
pub struct DockerBatchTools {
    views: ReadTools,
    maintenance: Option<Maintenance>,
}

impl DockerBatchTools {
    pub fn new(docker: Docker, maintenance: Option<Maintenance>) -> Self {
        Self {
            views: ReadTools::new(docker),
            maintenance,
        }
    }
}

impl BatchTools for DockerBatchTools {
    fn available(&self) -> bool {
        self.views.available()
    }
    fn execute(&self, intent: ToolIntent, cancel: CancellationToken) -> ToolFuture {
        let views = self.views.clone();
        let maintenance = self.maintenance.clone();
        Box::pin(async move {
            let read = async {
                let _permit = if let Some(maintenance) = maintenance {
                    Some(maintenance.admit().await.map_err(|error| match error {
                        MaintenanceError::Active | MaintenanceError::Busy => Failure {
                            code: "panel-update".into(),
                            message:
                                "面板更新中断了任务，进度已保存，请在更新结束后手动继续".into(),
                        },
                        MaintenanceError::State(_) => Failure {
                            code: "maintenance-unavailable".into(),
                            message: "面板维护状态暂不可用".into(),
                        },
                    })?)
                } else {
                    None
                };
                if !matches!(
                    intent.tool.as_str(),
                    "docker_containers_list"
                        | "docker_images_list"
                        | "docker_policy_view"
                        | "docker_self_container"
                ) {
                    return Err(Failure {
                        code: "tool-denied".into(),
                        message: "工具调用被策略拒绝".into(),
                    });
                }
                views.read(&intent.tool).await.map_err(|_| Failure {
                    code: "tool-failed".into(),
                    message: "工具执行失败，请检查对应域的可用性".into(),
                })
            };
            tokio::select! {
                biased;
                _=cancel.cancelled()=>Err(Failure {code:"cancelled".into(),message:"工具调用已取消".into()}),
                result=read=>result,
            }
        })
    }
}
