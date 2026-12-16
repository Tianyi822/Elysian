package database

import (
	"context"
	"net/http"

	"github.com/go-chi/chi/v5"

	"elysian/server/internal/middleware"
	"elysian/server/internal/seam"
	"elysian/server/internal/shared"
)

const (
	sqlResetPassword  = "reset-password"
	sqlDeleteDatabase = "delete-database"
)

type sqlMaintenanceView struct {
	Action    string `json:"action"`
	LogicalID string `json:"logicalId,omitempty"`
}

// Persist the replacement credential and the exact Exec identity before a
// write can run. Reveal continues to reject this target until readback commits.
type sqlMaintenance struct {
	sqlMaintenanceView
	Password string              `json:"password,omitempty"`
	Accounts []mysqlAdminAccount `json:"accounts,omitempty"`
	Write    *provisionWrite     `json:"write,omitempty"`
}

func (s *databaseService) requireNoSQLMaintenance(id string) error {
	rows, err := s.deps.registry.list()
	if err != nil {
		return err
	}
	for _, row := range rows {
		if row.ContainerID == id && row.SQLMaintenance != nil {
			return shared.Conflict("该实例有待核实的数据库操作，请在数据库页完成核实")
		}
	}
	return nil
}

func (rt *router) resetAdminPassword(w http.ResponseWriter, r *http.Request) error {
	return rt.applySQLMaintenance(w, r, sqlResetPassword, "")
}

func (rt *router) resetLogicalPassword(w http.ResponseWriter, r *http.Request) error {
	return rt.applySQLMaintenance(w, r, sqlResetPassword, chi.URLParam(r, "logicalId"))
}

func (rt *router) removeLogical(w http.ResponseWriter, r *http.Request) error {
	body, err := middleware.ReadJSONBody(w, r, 1024)
	if err != nil {
		return err
	}
	if obj(body)["confirm"] != "DELETE_LOGICAL_DATABASE" {
		return shared.InvalidRequest("必须确认删除逻辑库及其专属账号")
	}
	f, id, err := rt.webLogicalInstance(r)
	if err != nil {
		return err
	}
	logical := chi.URLParam(r, "logicalId")
	_, err = seam.PanelAction(r.Context(), "database_logical_delete", map[string]any{"id": id, "logicalId": logical}, func() (bool, error) { return true, f.RemoveLogical(r.Context(), id, logical) })
	if err != nil {
		return err
	}
	w.WriteHeader(http.StatusNoContent)
	return nil
}

func (rt *router) applySQLMaintenance(w http.ResponseWriter, r *http.Request, action, logicalID string) error {
	f, id, err := rt.webLogicalInstance(r)
	if err != nil {
		return err
	}
	if err := f.maintainSQL(r.Context(), id, sqlMaintenanceView{Action: action, LogicalID: logicalID}); err != nil {
		return err
	}
	w.WriteHeader(http.StatusNoContent)
	return nil
}

func (f *AgentFacade) maintainSQL(ctx context.Context, id string, intent sqlMaintenanceView) error {
	s := f.service
	s.mutationMu.Lock()
	defer s.mutationMu.Unlock()
	rows, err := s.rowsByContainer(id)
	if err != nil {
		return err
	}
	row, logicalIndex, err := sqlMaintenanceTarget(rows, intent)
	if err != nil {
		return err
	}
	// Use the same reservation as provision and Docker, without excluding a
	// retry of this operation's own pending journal.
	release, err := f.lockProvisionTarget(ctx, id, row.ContainerName, false)
	if err != nil {
		return err
	}
	defer release()
	f.operationMu.Lock()
	err = f.checkProvisionConflictLocked(id, row.ContainerName)
	f.operationMu.Unlock()
	if err != nil {
		return err
	}
	if err := s.checkContainerMutation(ctx, id, row.ContainerName); err != nil {
		return err
	}
	docker, info, target, err := s.sqlMaintenanceConnection(ctx, row)
	if err != nil {
		return err
	}
	operation := row.SQLMaintenance
	var logical logicalDatabaseRecord
	if logicalIndex >= 0 {
		logical = row.Logical[logicalIndex]
	}
	if operation == nil {
		operation, err = docker.prepareSQLMaintenance(ctx, target, row.Source == sourceManaged, info, intent, logical)
		if err != nil {
			return err
		}
		row.SQLMaintenance = operation
		if err := s.deps.registry.put(row); err != nil {
			return err
		}
	} else {
		if operation.Write != nil && !operation.Write.Finished {
			if _, err := docker.inspectAdminExec(ctx, operation.Write.ExecID, id); err != nil {
				return shared.Conflict("上次数据库命令尚未确认结束，请稍后重试核实")
			}
		}
		copy := *operation
		operation, row.SQLMaintenance = &copy, &copy
	}
	ctx = context.WithValue(ctx, provisionJournalKey{}, func(write provisionWrite) error {
		operation.Write = &write
		return s.deps.registry.put(row)
	})
	if logicalIndex < 0 {
		err = docker.resetMySQLAdmin(ctx, target, info, operation)
	} else {
		err = docker.maintainMySQLLogical(ctx, target, logical, operation)
	}
	if err != nil {
		return err
	}
	if logicalIndex < 0 {
		row.Admin.Password = operation.Password
	} else if intent.Action == sqlDeleteDatabase {
		row.SQLMaintenance = nil
		return s.clearLogicalRegistration(row, logicalIndex)
	} else {
		row.Logical = append([]logicalDatabaseRecord(nil), row.Logical...)
		users := append([]logicalUser(nil), logical.Users...)
		users[0].Password = operation.Password
		row.Logical[logicalIndex].Users = users
	}
	row.SQLMaintenance = nil
	return s.deps.registry.put(row)
}

func (s *databaseService) sqlMaintenanceConnection(ctx context.Context, row databaseRecord) (*dockerAPI, map[string]any, adminTarget, error) {
	target := adminTarget{containerID: row.ContainerID, engine: row.Engine, admin: row.Admin}
	docker, ok := s.deps.docker.(*dockerAPI)
	if !ok {
		return nil, nil, target, shared.Unavailable("实例内数据库管理不可用")
	}
	info, err := docker.assertEngine(ctx, row.ContainerID, row.Engine, row.VersionTag)
	if err != nil {
		return nil, nil, target, err
	}
	if !inspectRunning(info) || (row.Source == sourceManaged && !inspectVolumeMounted(info, row.VolumeName)) {
		return nil, nil, target, shared.Conflict("请先在 Docker 页启动并核对原数据库容器")
	}
	return docker, info, target, nil
}

func sqlMaintenanceTarget(rows []databaseRecord, intent sqlMaintenanceView) (databaseRecord, int, error) {
	var found databaseRecord
	index := -1
	for _, row := range rows {
		if row.SQLMaintenance != nil && row.SQLMaintenance.sqlMaintenanceView != intent {
			return found, index, shared.Conflict("该实例有待核实的数据库操作，请先完成原操作")
		}
		if intent.LogicalID == "" && intent.Action == sqlResetPassword && row.Admin.Password != "" {
			if found.ID != "" {
				return found, index, shared.Conflict("实例的管理员登记不唯一")
			}
			found = row
		}
		for i, logical := range row.Logical {
			if logical.ID != intent.LogicalID || intent.LogicalID == "" {
				continue
			}
			if found.ID != "" || logical.Kind != logicalKindDatabase || logical.State != logicalStateActive ||
				len(logical.Users) != 1 || logical.Users[0].Host != "%" || logical.Users[0].Password == "" ||
				validateSchemaDatabase(logical.Name) != nil || validateLogicalUser(logical.Users[0].Username, row.Admin.Username) != nil {
				return found, index, shared.Conflict("只能维护已经核验的业务库及其专属账号")
			}
			found, index = row, i
		}
	}
	if found.ID == "" {
		return found, index, shared.NotFound("未找到对应的数据库登记")
	}
	if (found.Engine != engineMySQL && found.Engine != engineMariaDB) || (found.Source != sourceManaged && found.Source != sourceAdopted) || found.Admin.Password == "" || found.State != stateActive {
		return found, index, shared.Conflict("数据库实例或管理员凭据尚未核验")
	}
	return found, index, nil
}
