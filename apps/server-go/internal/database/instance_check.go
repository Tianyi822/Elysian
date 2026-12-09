package database

import (
	"context"
	"errors"
	"strings"

	"elysian/server/internal/seam"
	"elysian/server/internal/shared"
)

const (
	instanceLoginNotChecked = "not-checked"
	instanceLoginFailed     = "failed"
	instanceLoginVerified   = "verified"
)

// InstanceCheck separates container and registration facts from an actual
// login probe. It never carries a credential or raw client output.
type InstanceCheck struct {
	ID                string `json:"id"`
	Name              string `json:"name"`
	Engine            string `json:"engine"`
	Version           string `json:"version"`
	Status            string `json:"status"`
	RegistrationState string `json:"registrationState"`
	AdminLogin        string `json:"adminLogin"`
	Reason            string `json:"reason,omitempty"`
}

func (f *AgentFacade) CheckInstance(ctx context.Context, id string) (InstanceCheck, error) {
	if err := f.checkProvision(ctx); err != nil {
		return InstanceCheck{}, err
	}
	return f.service.checkInstance(ctx, id)
}

// The first registered administrator is also the one exposed by Reveal.
func instanceAdminRegistration(rows []databaseRecord) databaseRecord {
	for _, row := range rows {
		if row.Admin.Password != "" {
			return row
		}
	}
	return rows[0]
}

func (s *databaseService) inspectRegisteredInstance(ctx context.Context, row databaseRecord) (map[string]any, error) {
	info, err := s.deps.docker.assertEngine(ctx, row.ContainerID, row.Engine, row.VersionTag)
	if err != nil {
		return nil, err
	}
	if row.VolumeName != "" && !inspectVolumeMounted(info, row.VolumeName) {
		return nil, shared.Conflict("容器没有挂载登记的数据库持久卷")
	}
	return info, nil
}

func (s *databaseService) verifyRegisteredAdmin(ctx context.Context, row databaseRecord) (string, error) {
	if row.SQLMaintenance != nil && row.SQLMaintenance.LogicalID == "" {
		return instanceLoginNotChecked, shared.Conflict("管理员密码重设尚未确认，请先核实原操作")
	}
	if row.Admin.Username == "" || row.Admin.Password == "" {
		return instanceLoginNotChecked, shared.Conflict("实例缺少已登记的管理员凭据")
	}
	if s.deps.admin == nil {
		return instanceLoginNotChecked, shared.Unavailable("实例内管理员核对不可用")
	}
	if err := s.deps.admin.verify(ctx, adminTarget{containerID: row.ContainerID, engine: row.Engine, admin: row.Admin}); err != nil {
		if ctx.Err() != nil {
			return instanceLoginFailed, ctx.Err()
		}
		return instanceLoginFailed, shared.Conflict("无法使用登记的管理员凭据完成实例内只读查询")
	}
	return instanceLoginVerified, nil
}

func (s *databaseService) checkInstance(ctx context.Context, id string) (InstanceCheck, error) {
	if !containerIDPattern.MatchString(id) || seam.IsSelfContainer(s.deps.selfContainerID, id) {
		return InstanceCheck{}, shared.InvalidRequest("需要有效的完整数据库实例 ID")
	}
	check := InstanceCheck{ID: id, RegistrationState: "unregistered", AdminLogin: instanceLoginNotChecked}
	rows, err := s.rowsByContainer(id)
	if err != nil && !isDatabaseNotFound(err) {
		return check, shared.Unavailable("无法读取数据库登记")
	}
	var row databaseRecord
	if len(rows) != 0 {
		row = instanceAdminRegistration(rows)
		check.Name, check.Engine, check.Version = row.ContainerName, row.Engine, row.VersionTag
		check.RegistrationState = stateActive
		for _, registration := range rows {
			if registration.State != stateActive {
				check.RegistrationState = stateNeedsAttention
				break
			}
		}
	}
	info, err := s.deps.docker.inspect(ctx, id)
	if err != nil {
		if ctx.Err() != nil {
			return check, ctx.Err()
		}
		if isDatabaseNotFound(err) {
			if len(rows) == 0 {
				return check, shared.NotFound("数据库实例不存在")
			}
			check.Status, check.Reason = statusMissing, "登记的数据库容器已不存在"
			return check, nil
		}
		return check, shared.Unavailable("无法读取数据库容器状态")
	}
	check.Name = strings.TrimPrefix(asString(field(info, "Name")), "/")
	check.Status = statusStopped
	if inspectRunning(info) {
		check.Status = statusRunning
	}
	if len(rows) == 0 {
		check.Engine, check.Version, _, err = s.adoptedEngine(ctx, info)
		if err != nil {
			return check, shared.InvalidRequest("未找到对应的数据库实例登记或官方数据库镜像")
		}
		check.Reason = "面板未登记该实例的管理员凭据"
		return check, nil
	}
	if check.Status == statusStopped {
		check.Reason = "数据库容器未运行"
		return check, nil
	}
	if _, err := s.inspectRegisteredInstance(ctx, row); err != nil {
		if ctx.Err() != nil {
			return check, ctx.Err()
		}
		check.Reason = "容器镜像或专属卷与登记的身份无法核实"
		return check, nil
	}
	check.AdminLogin, err = s.verifyRegisteredAdmin(ctx, row)
	var rejected *shared.InvalidRequestError
	if errors.As(err, &rejected) {
		check.Reason = rejected.Message
		return check, nil
	}
	return check, err
}
