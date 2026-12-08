package database

import (
	"context"

	"elysian/server/internal/shared"
)

// These entry points are mounted by the authenticated Docker router. Agent
// dispatch continues to go through its independently authorized bridge.
func (f *AgentFacade) CreateInstance(ctx context.Context, body any) (any, error) {
	if !f.Available() {
		return nil, shared.Unavailable("数据库容器管理不可用")
	}
	request, err := validateCreateRequest(body)
	if err != nil {
		return nil, err
	}
	return f.service.Create(ctx, request)
}

func (f *AgentFacade) RemoveStoppedInstance(ctx context.Context, id, volumeName string) error {
	if !f.Available() {
		return shared.Unavailable("数据库容器管理不可用")
	}
	s := f.service
	if !containerIDPattern.MatchString(id) || id == s.deps.selfContainerID {
		return shared.InvalidRequest("数据库数据清理需要有效的完整容器 ID")
	}
	if !managedVolumeNamePattern.MatchString(volumeName) {
		return shared.InvalidRequest("请确认待删除的专属卷")
	}
	s.mutationMu.Lock()
	defer s.mutationMu.Unlock()
	return s.removeRegisteredContainer(ctx, id, volumeName)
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
