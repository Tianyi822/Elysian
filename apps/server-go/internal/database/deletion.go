package database

import (
	"context"
	"errors"
	"net/url"
	"regexp"
	"slices"
	"strings"

	"elysian/server/internal/seam"
	"elysian/server/internal/shared"
)

const (
	logicalDeleteTarget  = "delete-logical/"
	instanceDeleteTarget = "delete-instance/"
)

var sqlLogicalIDPattern = regexp.MustCompile(`^[a-f0-9]{8}-[a-f0-9]{4}-[a-f0-9]{4}-[a-f0-9]{4}-[a-f0-9]{12}$`)

// DeleteInput binds the approval to the listed instance and, for logical
// deletion, to one specific registration even if the name is reused later.
type DeleteInput struct {
	ID           string `json:"id"`
	InstanceName string `json:"instanceName"`
	LogicalID    string `json:"logicalId,omitempty"`
	Database     string `json:"database,omitempty"`
	RequestID    string `json:"requestId"`
}

func (input DeleteInput) Identity() (target, digest string, err error) {
	if !containerIDPattern.MatchString(input.ID) || !containerNamePattern.MatchString(input.InstanceName) ||
		!provisionIDPattern.MatchString(input.RequestID) {
		return "", "", shared.InvalidRequest("需要清单中的完整实例 ID、实例名称和有效请求编号")
	}
	target = instanceDeleteTarget + input.ID
	if input.LogicalID != "" || input.Database != "" {
		if !sqlLogicalIDPattern.MatchString(input.LogicalID) || validateSchemaDatabase(input.Database) != nil {
			return "", "", shared.InvalidRequest("需要清单中的逻辑库登记 ID 和库名")
		}
		target = logicalDeleteTarget + input.ID + "/" + input.LogicalID
	}
	digest, err = provisionDigest(input)
	return target, digest, err
}

type databaseDeletion struct {
	LogicalID string `json:"logicalId,omitempty"`
	Database  string `json:"database,omitempty"`
	Volume    string `json:"volume,omitempty"`
}

func (task ProvisionTask) IsDeletion() bool {
	return strings.HasPrefix(task.Target, logicalDeleteTarget) || strings.HasPrefix(task.Target, instanceDeleteTarget)
}

func (f *AgentFacade) SubmitDelete(ctx context.Context, input DeleteInput) (ProvisionTask, error) {
	if err := f.checkProvision(ctx); err != nil {
		return ProvisionTask{}, err
	}
	target, digest, err := input.Identity()
	if err != nil {
		return ProvisionTask{}, deletionRejected(err)
	}
	task, err := f.submitProvision(ctx, input.RequestID, digest, func(context.Context) (provisionSpec, error) {
		spec, err := f.service.prepareDelete(input)
		spec.target = target
		if err != nil {
			return spec, deletionRejected(err)
		}
		return spec, nil
	})
	return ProvisionAgentReceipt(task), err
}

func (f *AgentFacade) SealUnacceptedDelete(ctx context.Context, input DeleteInput) (ProvisionTask, error) {
	target, digest, err := input.Identity()
	if err != nil {
		return ProvisionTask{}, err
	}
	return f.sealUnacceptedProvision(ctx, input.RequestID, target, digest, input.ID, input.InstanceName)
}

func deletionRejected(err error) *AgentProvisionError {
	var invalid *shared.InvalidRequestError
	if errors.As(err, &invalid) {
		return &AgentProvisionError{Code: "database-delete-rejected", Message: invalid.Message, NotDispatched: true}
	}
	return &AgentProvisionError{Code: "database-delete-rejected", Message: "无法核对数据库删除目标，未执行删除", NotDispatched: true}
}

func (s *databaseService) prepareDelete(input DeleteInput) (provisionSpec, error) {
	spec := provisionSpec{
		instanceID: input.ID,
		plan:       ProvisionPlan{Instance: &InstanceView{Name: input.InstanceName}},
		deletion:   &databaseDeletion{LogicalID: input.LogicalID, Database: input.Database},
	}
	if seam.IsSelfContainer(s.deps.selfContainerID, input.ID) {
		return spec, shared.Conflict("不能删除面板自身的容器")
	}
	rows, err := s.rowsByContainer(input.ID)
	if err != nil {
		return spec, err
	}
	if input.LogicalID != "" {
		_, _, err := deletionLogicalTarget(rows, *spec.deletion)
		return spec, err
	}
	row := managedContainerRegistration(rows)
	if row == nil || !managedVolumeNamePattern.MatchString(row.VolumeName) {
		return spec, shared.Conflict("只可删除面板受管实例及其专属卷")
	}
	spec.deletion.Volume = row.VolumeName
	return spec, nil
}

func deletionLogicalTarget(rows []databaseRecord, deletion databaseDeletion) (databaseRecord, int, error) {
	row, index, err := sqlMaintenanceTarget(rows, sqlMaintenanceView{Action: sqlDeleteDatabase, LogicalID: deletion.LogicalID})
	if err != nil {
		return row, index, err
	}
	if row.SQLMaintenance != nil || row.Logical[index].Name != deletion.Database {
		return row, index, shared.Conflict("逻辑库名称已变化，或存在需先在数据库页核实的操作")
	}
	return row, index, nil
}

type deleteReceipt struct {
	InstanceID string `json:"instanceId"`
	Database   string `json:"database,omitempty"`
	LogicalID  string `json:"logicalId,omitempty"`
	Volume     string `json:"volume,omitempty"`
	Deleted    bool   `json:"deleted"`
}

func (s *databaseService) executeDelete(ctx context.Context, spec provisionSpec, stage func(string)) (deleteReceipt, error) {
	s.mutationMu.Lock()
	defer s.mutationMu.Unlock()
	id, name := spec.instanceTarget()
	deletion := *spec.deletion
	receipt := deleteReceipt{InstanceID: id, Database: deletion.Database, LogicalID: deletion.LogicalID, Volume: deletion.Volume}
	rows, err := s.rowsByContainer(id)
	if err != nil {
		return receipt, err
	}
	stage("deleting-database")
	if deletion.LogicalID == "" {
		row := managedContainerRegistration(rows)
		if row == nil || row.VolumeName != deletion.Volume {
			return receipt, shared.Conflict("数据库容器或专属卷登记已变化")
		}
		info, err := s.deps.docker.inspect(ctx, id)
		if err != nil && !isDatabaseNotFound(err) {
			return receipt, err
		}
		if (err == nil && !matchesDeletionContainer(info, id, name)) || (err != nil && missingContainer(rows).Name != name) {
			return receipt, shared.Conflict("容器的 ID 或名称与审批目标不一致，请重新核对")
		}
		if err := s.deps.docker.removeManagedStopped(ctx, id, row.VolumeName, row.Engine, row.VersionTag); err != nil {
			return receipt, err
		}
		if err := s.deps.docker.verifyRemoved(ctx, id, row.VolumeName); err != nil {
			return receipt, err
		}
		if err := recordProvisionWrite(ctx, provisionWrite{Stage: "instance-delete-verified", InstanceID: id, Volume: row.VolumeName, Finished: true}); err != nil {
			return receipt, err
		}
		if err := s.deps.registry.removeByContainer(id); err != nil {
			return receipt, err
		}
	} else {
		row, index, err := deletionLogicalTarget(rows, deletion)
		if err != nil {
			return receipt, err
		}
		docker, info, target, err := s.sqlMaintenanceConnection(ctx, row)
		if err != nil {
			return receipt, err
		}
		if !matchesDeletionContainer(info, id, name) {
			return receipt, shared.Conflict("容器的 ID 或名称与审批目标不一致，请重新核对")
		}
		operation := &sqlMaintenance{sqlMaintenanceView: sqlMaintenanceView{Action: sqlDeleteDatabase, LogicalID: deletion.LogicalID}}
		if err := docker.maintainMySQLLogical(ctx, target, row.Logical[index], operation); err != nil {
			return receipt, err
		}
		// Preserve the positive readback even if writing the terminal task
		// receipt fails after the registration has already been cleared.
		if err := recordProvisionWrite(ctx, provisionWrite{Stage: "logical-delete-verified", InstanceID: id, Finished: true}); err != nil {
			return receipt, err
		}
		if err := s.clearLogicalRegistration(row, index); err != nil {
			return receipt, err
		}
	}
	receipt.Deleted = true
	return receipt, nil
}

func matchesDeletionContainer(info map[string]any, id, name string) bool {
	return asString(info["Id"]) == id && strings.TrimPrefix(asString(info["Name"]), "/") == name
}

func (s *databaseService) clearLogicalRegistration(row databaseRecord, index int) error {
	row.Logical = slices.Delete(slices.Clone(row.Logical), index, index+1)
	return s.deps.registry.put(row)
}

// Reconciliation can read the engine and finish registration cleanup. It never
// sends another DROP or Docker DELETE.
func (f *AgentFacade) verifyDeleteResolution(ctx context.Context, task ProvisionTask, decision string) (string, error) {
	s := f.service
	s.mutationMu.Lock()
	defer s.mutationMu.Unlock()
	if task.Deletion == nil {
		return "", shared.Conflict("没有待核实的删除记录")
	}
	if decision == "confirmed-stopped" && len(task.Writes) == 0 {
		return ProvisionEffectNotDispatched, nil
	}
	deletion := *task.Deletion
	if deletion.LogicalID == "" {
		if !managedVolumeNamePattern.MatchString(deletion.Volume) || task.Target != instanceDeleteTarget+task.InstanceID {
			return "", shared.Conflict("无法核对原删除实例及专属卷身份")
		}
		if decision == "confirmed-completed" {
			if err := s.deps.docker.verifyRemoved(ctx, task.InstanceID, deletion.Volume); err != nil {
				return "", shared.Conflict("容器和专属卷尚未同时确认删除")
			}
			return "", s.deps.registry.removeByContainer(task.InstanceID)
		}
		return s.verifyStoppedInstanceDelete(ctx, task.InstanceID, deletion.Volume)
	}

	if !sqlLogicalIDPattern.MatchString(deletion.LogicalID) || task.Target != logicalDeleteTarget+task.InstanceID+"/"+deletion.LogicalID {
		return "", shared.Conflict("无法核对原逻辑库删除身份")
	}
	row, index, err := s.findLogicalDeletion(ctx, task, deletion)
	if err != nil {
		return "", err
	}
	if index < 0 {
		if decision == "confirmed-completed" && slices.ContainsFunc(task.Writes, func(write provisionWrite) bool {
			return write.Stage == "logical-delete-verified" && write.InstanceID == task.InstanceID && write.Finished
		}) {
			return "", nil
		}
		return "", shared.Conflict("逻辑库登记已不存在，缺少原删除回读证据")
	}
	docker, _, target, err := s.sqlMaintenanceConnection(ctx, row)
	if err != nil {
		return "", err
	}
	database, user, err := docker.mysqlLogicalPresence(ctx, target, row.Logical[index])
	if err != nil {
		return "", err
	}
	if decision == "confirmed-completed" && !database && !user {
		if err := f.recordProvisionWrite(task.ID, provisionWrite{Stage: "logical-delete-verified", InstanceID: task.InstanceID, Finished: true}); err != nil {
			return "", err
		}
		return "", s.clearLogicalRegistration(row, index)
	}
	if decision == "confirmed-stopped" && database != user {
		return ProvisionEffectPartial, nil
	}
	return "", shared.Conflict("逻辑库及专属账号的实际状态与核实决定不符")
}

func (s *databaseService) findLogicalDeletion(ctx context.Context, task ProvisionTask, deletion databaseDeletion) (databaseRecord, int, error) {
	if err := ctx.Err(); err != nil {
		return databaseRecord{}, -1, err
	}
	rows, err := s.rowsByContainer(task.InstanceID)
	var row databaseRecord
	index := -1
	if err == nil {
		row, index, err = deletionLogicalTarget(rows, deletion)
	}
	if isDatabaseNotFound(err) {
		err = nil
	}
	return row, index, err
}

func (s *databaseService) verifyStoppedInstanceDelete(ctx context.Context, id, volumeName string) (string, error) {
	docker, ok := s.deps.docker.(*dockerAPI)
	if !ok {
		return "", shared.Unavailable("数据库容器管理不可用")
	}
	_, err := docker.inspect(ctx, id)
	if err != nil && !isDatabaseNotFound(err) {
		return "", shared.Conflict("无法核实容器是否仍然存在")
	}
	volume, volumeErr := docker.request(ctx, "GET", "/volumes/"+url.PathEscape(volumeName), nil, nil)
	if volumeErr != nil || volume.Status != 200 {
		return "", shared.Conflict("未确认专属卷仍然存在，请核实是否已完成删除")
	}
	if err != nil {
		return ProvisionEffectPartial, nil
	}
	return ProvisionEffectNoChange, nil
}

func isDatabaseNotFound(err error) bool {
	var invalid *shared.InvalidRequestError
	return errors.As(err, &invalid) && invalid.Status == 404
}
