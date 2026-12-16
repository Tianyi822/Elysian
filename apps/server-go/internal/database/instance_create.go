package database

import (
	"context"
	"crypto/sha256"
	"encoding/hex"
	"encoding/json"
	"slices"
	"strings"

	"elysian/server/internal/contract"
	"elysian/server/internal/shared"
)

const instanceCreateTargetPrefix = "instance/"

func (task ProvisionTask) IsInstanceCreate() bool {
	return strings.HasPrefix(task.Target, instanceCreateTargetPrefix)
}

// InstanceCreateInput is the instance-only Agent contract. The container name is
// present in the approved arguments even when the model proposes a default.
type InstanceCreateInput struct {
	Engine       string `json:"engine"`
	Version      string `json:"version"`
	InstanceName string `json:"instanceName"`
	ResourceTier string `json:"resourceTier"`
	NetworkScope string `json:"networkScope"`
	HostPort     int    `json:"hostPort,omitempty"`
	RequestID    string `json:"requestId"`
}

type instanceCreateReceipt struct {
	webInstance     containerInstance
	Action          string                     `json:"action"`
	Instance        InstanceView               `json:"instance"`
	CredentialsNote string                     `json:"credentialsNote"`
	FirewallPort    *contract.FirewallPortSync `json:"firewallPort,omitempty"`
}

// Identity is shared by submission, missing-task verification and reconciliation.
func (input InstanceCreateInput) Identity() (target, digest string, err error) {
	if !provisionIDPattern.MatchString(input.RequestID) {
		return "", "", shared.InvalidRequest("创建数据库实例需要稳定的 64 位小写十六进制请求标识 requestId")
	}
	if engineRepository[input.Engine] == "" {
		return "", "", shared.InvalidRequest("创建数据库实例支持 MySQL、MariaDB 与 Redis")
	}
	if !validDatabaseVersion(input.Version) {
		return "", "", shared.InvalidRequest("必须指定明确的官方数据库版本，不能使用 latest")
	}
	if !containerNamePattern.MatchString(input.InstanceName) {
		return "", "", shared.InvalidRequest("实例名称只能使用字母、数字、下划线、点和短横线，且不超过 64 个字符")
	}
	target = instanceCreateTargetPrefix + input.Engine + "/" + input.Version + "/" + input.InstanceName
	raw, err := json.Marshal(input)
	if err != nil {
		return "", "", err
	}
	sum := sha256.Sum256(append([]byte("database-instance-create/v1\n"), raw...))
	return target, hex.EncodeToString(sum[:]), nil
}

func (f *AgentFacade) SubmitInstanceCreate(ctx context.Context, input InstanceCreateInput) (ProvisionTask, error) {
	if err := f.checkProvision(ctx); err != nil {
		return ProvisionTask{}, err
	}
	target, digest, err := input.Identity()
	if err != nil {
		return ProvisionTask{}, provisionRejected(err)
	}
	return f.submitProvision(ctx, input.RequestID, digest, func(ctx context.Context) (provisionSpec, error) {
		return f.service.prepareInstanceCreate(ctx, input, target, "")
	})
}

func (s *databaseService) prepareInstanceCreate(ctx context.Context, input InstanceCreateInput, target, imageID string) (provisionSpec, error) {
	tags, err := s.localImageTags(ctx, input.Engine)
	if err != nil {
		return provisionSpec{}, err
	}
	if !slices.Contains(tags, input.Version) {
		return provisionSpec{}, shared.InvalidRequest("本地缺少官方镜像 " + engineRepository[input.Engine] + ":" + input.Version + "，请先经审批拉取；未创建实例")
	}
	instance, err := s.prepareInstance(ctx, provisionInstance{name: input.InstanceName, imageID: imageID,
		tier: input.ResourceTier, networkScope: input.NetworkScope, hostPort: input.HostPort})
	if err != nil {
		return provisionSpec{}, err
	}
	if err := s.assertInstanceContainerNameFree(ctx, input.InstanceName); err != nil {
		return provisionSpec{}, err
	}
	rows, err := s.deps.registry.list()
	if err != nil {
		return provisionSpec{}, err
	}
	for _, row := range rows {
		if row.ContainerName == input.InstanceName {
			if imageID != "" {
				return provisionSpec{}, shared.Conflict("数据库容器已登记")
			}
			return provisionSpec{}, shared.InvalidRequest("实例名称 " + input.InstanceName + " 已被登记使用，未创建实例")
		}
	}
	return provisionSpec{plan: ProvisionPlan{Engine: input.Engine, Version: input.Version}, create: instance, target: target, instanceOnly: true}, nil
}

func (s *databaseService) assertInstanceContainerNameFree(ctx context.Context, name string) error {
	containers, err := s.deps.listContainers(ctx)
	if err != nil {
		return shared.InvalidRequest("无法核对容器名称是否可用，未创建实例")
	}
	for _, container := range containers {
		if strings.TrimPrefix(container.Name, "/") == name {
			return shared.InvalidRequest("容器名称 " + name + " 已被占用，未创建实例")
		}
	}
	return nil
}

func (s *databaseService) executeInstanceCreate(ctx context.Context, spec provisionSpec, stage func(string), recordInstance func(string) error) (instanceCreateReceipt, error) {
	stage("creating-instance")
	row, err := s.createProvisionInstance(ctx, spec, recordInstance)
	if err != nil {
		return instanceCreateReceipt{}, err
	}
	stage("waiting-ready")
	if _, err := s.inspectCreatedInstance(ctx, row); err != nil {
		return instanceCreateReceipt{}, err
	}
	if err := s.deps.admin.waitReady(ctx, adminTarget{containerID: row.ContainerID, engine: row.Engine, admin: row.Admin}); err != nil {
		if ctx.Err() != nil {
			return instanceCreateReceipt{}, ctx.Err()
		}
		if _, inspectErr := s.inspectCreatedInstance(ctx, row); inspectErr != nil {
			return instanceCreateReceipt{}, inspectErr
		}
		return instanceCreateReceipt{}, provisionFailureOf(ProvisionEffectPartial, "受管实例已创建，但引擎尚未确认就绪；请在数据库页核对")
	}
	stage("verifying")
	info, err := s.inspectCreatedInstance(ctx, row)
	if err != nil {
		return instanceCreateReceipt{}, err
	}
	row.State = stateActive
	instance, ok := s.projectContainer(ctx, info, []databaseRecord{row}, "")
	if !ok {
		return instanceCreateReceipt{}, shared.Conflict("数据库实例回读失败")
	}
	if err := ctx.Err(); err != nil {
		return instanceCreateReceipt{}, err
	}
	receipt := instanceCreateReceipt{webInstance: instance, Action: "create", Instance: instanceView(instance), CredentialsNote: "管理员凭据可在数据库页该实例卡片复制"}
	if spec.create.networkScope == scopeAnyHost {
		if instance.Address == nil || instance.Address.Host != "0.0.0.0" || instance.Address.Port != spec.create.hostPort {
			return instanceCreateReceipt{}, shared.Conflict("数据库实例的宿主端口映射无法核实")
		}
		write := provisionWrite{Stage: "sync-firewall-port", InstanceID: row.ContainerID, Volume: row.VolumeName}
		if err := recordProvisionWrite(ctx, write); err != nil {
			return instanceCreateReceipt{}, err
		}
		firewall := s.openFirewallPort(ctx, spec.create.hostPort, "Elysian 数据库 "+row.ContainerName)
		receipt.FirewallPort = &firewall
		write.Finished = true
		if err := recordProvisionWrite(ctx, write); err != nil {
			return instanceCreateReceipt{}, err
		}
	}
	if err := s.deps.registry.put(row); err != nil {
		return instanceCreateReceipt{}, err
	}
	return receipt, nil
}

func (s *databaseService) inspectCreatedInstance(ctx context.Context, row databaseRecord) (map[string]any, error) {
	info, err := s.deps.docker.assertEngine(ctx, row.ContainerID, row.Engine, row.VersionTag)
	if err != nil {
		return nil, err
	}
	if !matchesCreatedInstance(info, row) || !inspectRunning(info) {
		return nil, shared.Conflict("数据库实例的容器、持久卷或运行状态无法核实")
	}
	return info, nil
}

func matchesCreatedInstance(info map[string]any, row databaseRecord) bool {
	labels := obj(field(obj(field(info, "Config")), "Labels"))
	return row.Source == sourceManaged && asString(field(info, "Id")) == row.ContainerID &&
		strings.TrimPrefix(asString(field(info, "Name")), "/") == row.ContainerName &&
		labels["elysian.managed"] == "true" && labels["elysian.database"] == "true" &&
		labels["elysian.database.engine"] == row.Engine && labels["elysian.database.version"] == row.VersionTag &&
		labels["elysian.database.volume"] == row.VolumeName && inspectVolumeMounted(info, row.VolumeName)
}
