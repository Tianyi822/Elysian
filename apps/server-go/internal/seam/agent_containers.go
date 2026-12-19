package seam

import "context"

// AgentServiceContainerInput 描述容器，而不是领域操作。
type AgentServiceContainerInput struct {
	Name         string   `json:"name"`
	Image        string   `json:"image"`
	RequestID    string   `json:"requestId"`
	ResourceTier string   `json:"resourceTier"`
	NetworkScope string   `json:"networkScope"`
	Port         int      `json:"port"`
	HostPort     int      `json:"hostPort"`
	Credentials  []string `json:"credentials"`
	Env          []string `json:"env"`
	Volumes      []string `json:"volumes"`
}

// AgentDatabaseContainers 由 app 注入。数据库逻辑库协议
// 接口已退役；此桥接只路由受管数据库容器
// 生命周期（start/stop/restart/remove）与 exec 拦截。没有凭据
// 会跨越此边界。
type AgentDatabaseContainers interface {
	Lifecycle(context.Context, string, string) (bool, error)
	Registered(context.Context, string) (bool, error)
}

// WebDatabaseContainers 服务已认证的 Docker 路由。数据库
// 域仍拥有登记、部署预留与卷的所有权。
type WebDatabaseContainers interface {
	CreateInstance(context.Context, any) (any, error)
	RemoveStoppedInstance(context.Context, string, string) error
	CheckGenericRemoval(context.Context, string) error
}

// AgentWebsiteContainers 由 app 注入。websites 包负责登记核验
// 与进行中任务的互斥；Lifecycle 报告容器是否属于
// 已登记的网站项目，并执行该动作。
type AgentWebsiteContainers interface {
	Lifecycle(context.Context, string, string) (bool, error)
	Registered(context.Context, string) (bool, error)
}

// ContainerOperationGuard 在领域变更前检查待处理与未知操作。
// 只有已受理的 worker 可以排除自己的不可变请求 ID。
type ContainerOperationGuard func(ctx context.Context, containerID, containerName, ownRequestID string) error

// ContainerMutationLease 预留规范目标，直到调用方完成变更。
type ContainerMutationLease func(ctx context.Context, containerID, containerName string) (release func(), err error)

// AgentContainerError 跨域只携带已审核的本地错误文本。
type AgentContainerError struct {
	Code          string
	Message       string
	NotDispatched bool
	// NoBusinessEffect 表示已受理任务没有留下业务变更：它要么
	// 在首次变更前失败，要么已回滚且回滚经过核实。
	NoBusinessEffect bool
}

func (e *AgentContainerError) Error() string { return e.Message }
