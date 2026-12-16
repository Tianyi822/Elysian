package database

import (
	"context"
	"errors"

	"elysian/server/internal/shared"
)

// Web waits for the original task to commit. Only its public receipt goes to disk.
type webProvisionResult struct {
	value any
	err   error
}

func (f *AgentFacade) runWebProvision(ctx context.Context, requestID, digest string, prepare func(context.Context) (provisionSpec, error)) (any, error) {
	done := make(chan webProvisionResult, 1)
	_, err := f.submitProvision(ctx, requestID, digest, func(ctx context.Context) (provisionSpec, error) {
		spec, err := prepare(ctx)
		spec.webDone = done
		return spec, err
	})
	if err != nil {
		var rejected *AgentProvisionError
		if errors.As(err, &rejected) {
			return nil, shared.Conflict(rejected.Message)
		}
		return nil, err
	}
	select {
	case r := <-done:
		return r.value, r.err
	case <-ctx.Done():
		return nil, ctx.Err()
	}
}
func (f *AgentFacade) CreateInstance(ctx context.Context, body any) (any, error) {
	if !f.Available() {
		return nil, shared.Unavailable("数据库容器管理不可用")
	}
	request, err := validateCreateRequest(body)
	if err != nil {
		return nil, err
	}
	return f.createInstance(ctx, request)
}

func (f *AgentFacade) createInstance(ctx context.Context, request createRequest) (createResponse, error) {
	if request.ImageID == "" {
		return createResponse{}, shared.InvalidRequest("镜像 ID 无效")
	}
	requestID, _ := provisionDigest(newUUID())
	input := InstanceCreateInput{Engine: request.Engine, Version: request.VersionTag, InstanceName: request.ContainerName, NetworkScope: request.AccessScope, RequestID: requestID}
	if request.HostPort != nil {
		input.HostPort = *request.HostPort
	}
	target, _, err := input.Identity()
	if err != nil {
		return createResponse{}, err
	}
	digest, err := provisionDigest(request)
	if err != nil {
		return createResponse{}, err
	}
	value, err := f.runWebProvision(ctx, requestID, digest, func(ctx context.Context) (provisionSpec, error) {
		return f.service.prepareInstanceCreate(ctx, input, target, request.ImageID)
	})
	if err != nil {
		return createResponse{}, err
	}
	receipt := value.(instanceCreateReceipt)
	return createResponse{Instance: receipt.webInstance, FirewallPort: receipt.FirewallPort}, nil
}

func (f *AgentFacade) RemoveStoppedInstance(ctx context.Context, id, volumeName string) error {
	if !f.Available() {
		return shared.Unavailable("数据库容器管理不可用")
	}
	if !managedVolumeNamePattern.MatchString(volumeName) {
		return shared.InvalidRequest("请确认待删除的专属卷")
	}
	return f.deleteWeb(ctx, id, "", volumeName)
}

func (f *AgentFacade) RemoveLogical(ctx context.Context, id, logicalID string) error {
	if !sqlLogicalIDPattern.MatchString(logicalID) {
		return shared.InvalidRequest("请指定逻辑库登记 ID")
	}
	return f.deleteWeb(ctx, id, logicalID, "")
}

func (f *AgentFacade) deleteWeb(ctx context.Context, id, logicalID, volume string) error {
	if !containerIDPattern.MatchString(id) || id == f.service.deps.selfContainerID {
		return shared.InvalidRequest("数据库数据清理需要有效的完整容器 ID")
	}
	rows, err := f.service.rowsByContainer(id)
	if err != nil {
		return err
	}
	input := DeleteInput{ID: id, LogicalID: logicalID}
	if logicalID != "" {
		row, index, err := sqlMaintenanceTarget(rows, sqlMaintenanceView{Action: sqlDeleteDatabase, LogicalID: logicalID})
		if err != nil {
			return err
		}
		input.InstanceName, input.Database = row.ContainerName, row.Logical[index].Name
	} else {
		row := managedContainerRegistration(rows)
		if row == nil || row.VolumeName != volume {
			return shared.Conflict("数据库专属卷已变化，请刷新 Docker 页后重新确认")
		}
		input.InstanceName = row.ContainerName
	}
	input.RequestID, _ = provisionDigest(newUUID())
	target, digest, err := input.Identity()
	if err != nil {
		return err
	}
	_, err = f.runWebProvision(ctx, input.RequestID, digest, func(context.Context) (provisionSpec, error) {
		spec, err := f.service.prepareDelete(input)
		if err != nil {
			return spec, err
		}
		if spec.deletion.Volume != volume {
			return spec, shared.Conflict("数据库专属卷已变化，请重新确认")
		}
		spec.target = target
		return spec, nil
	})
	return err
}

// The caller already holds the database provision reservation, so adoption
// cannot start or end between this read and the ordinary Docker deletion.
func (f *AgentFacade) CheckGenericRemoval(ctx context.Context, id string) error {
	if !f.Available() {
		return shared.Unavailable("数据库登记管理不可用")
	}
	rows, err := f.service.deps.registry.list()
	if err != nil {
		return err
	}
	for _, row := range rows {
		if row.ContainerID != id {
			continue
		}
		if row.Source == sourceAdopted {
			return shared.Conflict("请先在数据库页解除接管，再删除容器")
		}
		return shared.Conflict("受管数据库请在 Docker 页使用“删除容器及数据”")
	}
	return nil
}
