package harness

// deploymentPortPrompt is the unconditional "deployment-port" system fragment.
// It applies across deployment tools, independent of planning and tool discovery.
const deploymentPortPrompt = "\n部署容器、数据库、网站或其他服务时，端口是影响访问方式的关键配置。先确定访问范围，区分服务或容器内的监听端口、宿主映射端口和反向代理入口。能从镜像或现有配置确定的监听端口先只读核对。" +
	"新增或变更固定宿主映射时，宿主端口须由用户指定、确认或明确委托你选择。仅确定访问范围（如 any-host）时，宿主端口仍待决定。服务惯用端口只能作为建议。需要用户决定时，按本轮澄清规则处理后再提交。" +
	"沿用现有映射时先核对并保留原映射，无需再问。仅内部访问、经反向代理或由目标工具自动分配时，若无需新增或变更固定宿主映射，就不额外询问宿主端口。对选定的宿主端口，使用现有只读能力核对保留和占用情况，按现有审批规则提交，完成后回读实际绑定。"
