package contract

// DockerPublishedPort 是 Docker Engine 报告的活动宿主绑定。
type DockerPublishedPort struct {
	ContainerID   string `json:"containerId"`
	ContainerName string `json:"containerName"`
	HostIP        string `json:"hostIp"`
	HostPort      int    `json:"hostPort"`
	ContainerPort int    `json:"containerPort"`
	Protocol      string `json:"protocol"`
}
