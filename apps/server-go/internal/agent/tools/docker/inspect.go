package docker

import (
	"elysian/server/internal/agent/kardia"
	"elysian/server/internal/agent/tools"
	"elysian/server/internal/contract"
	domaindocker "elysian/server/internal/docker"
)

type containerInspectFields struct {
	Health            string                    `json:"health,omitempty"`
	ExitCode          *int64                    `json:"exitCode"`
	OOMKilled         *bool                     `json:"oomKilled"`
	NetworkMode       string                    `json:"networkMode"`
	Networks          []containerInspectNetwork `json:"networks"`
	EnvKeys           []string                  `json:"envKeys"`
	Program           string                    `json:"program,omitempty"`
	ArgumentCount     int                       `json:"argumentCount"`
	Compose           map[string]string         `json:"compose,omitempty"`
	MemoryLimitBytes  *int64                    `json:"memoryLimitBytes"`
	NanoCPUs          *int64                    `json:"nanoCpus"`
	CPUQuota          *int64                    `json:"cpuQuota"`
	CPUPeriod         *int64                    `json:"cpuPeriod"`
	PIDsLimit         *int64                    `json:"pidsLimit"`
	RestartMaxRetries *int64                    `json:"restartMaxRetries"`
	Ownership         string                    `json:"ownership"`
	Exposure          []string                  `json:"exposure"`
}

type containerInspectNetwork struct {
	Name string `json:"name"`
	ID   string `json:"id,omitempty"`
	IPv4 string `json:"ipv4,omitempty"`
	IPv6 string `json:"ipv6,omitempty"`
}

type containerInspectMount struct {
	Type        string `json:"type"`
	Name        string `json:"name,omitempty"`
	Destination string `json:"destination"`
	Writable    bool   `json:"writable"`
}

type containerInspectMountV5 struct {
	containerInspectMount
	Source string `json:"source,omitempty"`
}

type containerInspectV5 struct {
	ContainerSummary
	containerInspectFields
	Mounts []containerInspectMountV5 `json:"mounts"`
}

type containerInspectV6 struct {
	ContainerSummary
	containerInspectFields
	Mounts []containerInspectMount `json:"mounts"`
}

func containerInspectDetail(summary ContainerSummary, detail domaindocker.ContainerDetail, version string) any {
	fields := containerInspectFields{
		Health: detail.Health, ExitCode: detail.ExitCode, OOMKilled: detail.OOMKilled,
		NetworkMode: detail.NetworkMode, EnvKeys: detail.EnvKeys, Program: detail.Program,
		ArgumentCount: detail.ArgumentCount, Compose: detail.Compose,
		MemoryLimitBytes: detail.MemoryLimitBytes, NanoCPUs: detail.NanoCPUs,
		CPUQuota: detail.CPUQuota, CPUPeriod: detail.CPUPeriod, PIDsLimit: detail.PIDsLimit,
		RestartMaxRetries: detail.RestartMaxRetries, Ownership: detail.Ownership, Exposure: detail.Exposure,
	}
	if detail.Networks != nil {
		fields.Networks = make([]containerInspectNetwork, len(detail.Networks))
		for i, network := range detail.Networks {
			fields.Networks[i] = containerInspectNetwork{Name: network.Name, ID: network.ID, IPv4: network.IPv4, IPv6: network.IPv6}
		}
	}
	if version == "5" {
		result := containerInspectV5{ContainerSummary: summary, containerInspectFields: fields}
		if detail.Mounts != nil {
			result.Mounts = make([]containerInspectMountV5, len(detail.Mounts))
			for i, mount := range detail.Mounts {
				result.Mounts[i] = containerInspectMountV5{
					containerInspectMount: containerInspectMount{Type: mount.Type, Name: mount.Name, Destination: mount.Destination, Writable: mount.Writable},
					Source:                mount.Source,
				}
			}
		}
		return result
	}
	result := containerInspectV6{ContainerSummary: summary, containerInspectFields: fields}
	if detail.Mounts != nil {
		result.Mounts = make([]containerInspectMount, len(detail.Mounts))
		for i, mount := range detail.Mounts {
			result.Mounts[i] = containerInspectMount{Type: mount.Type, Name: mount.Name, Destination: mount.Destination, Writable: mount.Writable}
		}
	}
	return result
}

func containerSummary(c contract.Container) ContainerSummary {
	return ContainerSummary{ID: c.ID, Name: c.Name, Status: c.Status, ImageID: c.ImageID, ImageRef: c.ImageRef, Ports: append([]contract.PortBindingView{}, c.Ports...), CreatedAt: c.CreatedAt, StartedAt: c.StartedAt, RestartPolicy: c.RestartPolicy}
}
func imageSummary(c contract.ContainerImage) ImageSummary {
	var pulled *string
	if c.PulledAt != nil {
		value := *c.PulledAt
		pulled = &value
	}
	return ImageSummary{ID: c.ID, Name: c.Name, Tag: c.Tag, Digest: c.Digest, SizeMB: c.SizeMB, PulledAt: pulled, OtherTags: append([]string{}, c.OtherTags...)}
}
func (s *Service) inspectionDescriptors() []tools.Descriptor {
	id := tools.Schema{Type: tools.SchemaString, Description: "本地列表返回的完整对象 ID"}
	return []tools.Descriptor{
		{Name: "docker_container_inspect",
			Description: "只读查看指定本机容器，含用户自装容器；基础摘要含 id、name、status、imageId、imageRef、ports、createdAt、startedAt、restartPolicy。" +
				"detail=true 另返回 health、exitCode、oomKilled、networkMode、networks（name、id、ipv4、ipv6）、mounts（type、name、destination、writable）、" +
				"envKeys（环境变量名）、program（程序文件名）、argumentCount、compose、memoryLimitBytes、nanoCpus、cpuQuota、cpuPeriod、pidsLimit、restartMaxRetries、ownership、exposure。面板自身与内部容器拒绝",
			SearchNames: []string{"容器详情", "容器状态", "查看容器", "docker inspect container", "docker container inspect"},
			Parameters:  tools.Schema{Type: tools.SchemaObject, Required: []string{"id"}, Properties: map[string]tools.Schema{"id": id, "detail": {Type: tools.SchemaBoolean}}},
			Metadata:    tools.Metadata{Domain: "docker", Action: "inspect", Effect: "read", Exposure: "agent", ReadOnly: true, Default: true, ResourceType: "docker-container", ResourceKeyArgument: "id", Version: "6"},
			Handler: func(c *kardia.Context, args tools.Arguments) (any, error) {
				id, _ := tools.StringArg(args, "id")
				ctx := tools.Lifetime(c)
				version := tools.FrozenMetadata(ctx).Version
				if version != "5" && version != "6" {
					container, err := s.deps.Agent.InspectContainer(ctx, id)
					if err != nil {
						return nil, agentBusinessError(err)
					}
					return containerSummary(container), nil
				}
				detail, _ := args["detail"].(bool)
				container, extended, err := s.deps.Agent.InspectHostContainer(ctx, id, detail)
				if err != nil {
					return nil, agentBusinessError(err)
				}
				if !detail {
					return containerSummary(container), nil
				}
				return containerInspectDetail(containerSummary(container), extended, version), nil
			}},
		{Name: "docker_image_inspect", Description: "只读查看本机已安装镜像的完整 ID、名称、标签、摘要、大小和时间；不查询远程镜像库，不返回镜像构建历史或配置", SearchNames: []string{"本地镜像详情", "镜像信息", "镜像大小", "docker image inspect", "image inspect"}, Parameters: tools.Schema{Type: tools.SchemaObject, Required: []string{"id"}, Properties: map[string]tools.Schema{"id": id}}, Metadata: tools.Metadata{Domain: "docker", Action: "inspect", Effect: "read", Exposure: "agent", ReadOnly: true, Default: true, ResourceType: "docker-image", ResourceKeyArgument: "id", Version: "1"}, Handler: func(c *kardia.Context, args tools.Arguments) (any, error) {
			id, _ := tools.StringArg(args, "id")
			image, err := s.deps.Agent.InspectImage(tools.Lifetime(c), id)
			if err != nil {
				return nil, agentBusinessError(err)
			}
			return imageSummary(image), nil
		}},
	}
}
