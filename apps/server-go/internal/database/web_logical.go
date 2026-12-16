package database

import (
	"context"
	"crypto/sha256"
	"encoding/hex"
	"encoding/json"
	"errors"
	"net/http"
	"slices"
	"strings"

	"github.com/go-chi/chi/v5"

	"elysian/server/internal/middleware"
	"elysian/server/internal/seam"
	"elysian/server/internal/shared"
)

type webLogicalInput struct {
	InstanceID string
	Database   string
	Username   string
	RequestID  string
}

type webLogicalTask struct {
	Action     string `json:"action,omitempty"`
	ID         string `json:"id"`
	InstanceID string `json:"instanceId"`
	RequestID  string `json:"requestId"`
	Database   string `json:"database"`
	State      string `json:"state"`
	Message    string `json:"message,omitempty"`
	UpdatedAt  string `json:"updatedAt"`
}

func projectWebLogicalTask(task ProvisionTask) webLogicalTask {
	database := task.Target[strings.LastIndex(task.Target, "/")+1:]
	view := webLogicalTask{ID: task.ID, InstanceID: task.InstanceID, RequestID: task.RequestID, Database: database, State: task.State, Message: task.Message, UpdatedAt: task.UpdatedAt}
	if task.WebSynchronous {
		view.Action, view.Database = "create-instance", task.InstanceName
		if task.Deletion != nil {
			view.Action = "delete-instance"
			if task.Deletion.LogicalID != "" {
				view.Action, view.Database = "delete-logical", task.Deletion.Database
			}
		}
		if task.Resolution != nil {
			view.State, view.Message = ProvisionFailed, "已核实原任务结束，请刷新核对剩余资源"
			if task.Resolution.Decision == "confirmed-completed" {
				view.State, view.Message = ProvisionSucceeded, "操作已核实完成"
			}
		}
		return view
	}
	if task.Resolution != nil && task.Resolution.Decision == "confirmed-completed" {
		view.State, view.Message = ProvisionSucceeded, "已核实数据库、用户与授权"
	} else if task.Resolution != nil {
		view.State = ProvisionFailed
		view.Message = "已核实任务结束，数据库未完成创建"
		if task.Resolution.Effect == ProvisionEffectPartial {
			view.Message = "已核实任务结束，实例内留有部分变更"
		}
	}
	return view
}

func (f *AgentFacade) submitWebLogical(ctx context.Context, input webLogicalInput) (ProvisionTask, error) {
	raw, err := json.Marshal(input)
	if err != nil {
		return ProvisionTask{}, err
	}
	digest := sha256.Sum256(append([]byte("web-logical-database/v1\n"), raw...))
	return f.submitProvision(ctx, input.RequestID, hex.EncodeToString(digest[:]), func(ctx context.Context) (provisionSpec, error) {
		rows, err := f.service.rowsByContainer(input.InstanceID)
		if err != nil {
			return provisionSpec{}, err
		}
		row := rows[0]
		if row.Engine != engineMySQL && row.Engine != engineMariaDB {
			return provisionSpec{}, shared.InvalidRequest("只支持在 MySQL 或 MariaDB 实例内新建逻辑库")
		}
		spec, err := f.service.prepareProvision(ctx, ProvisionInput{
			Engine: row.Engine, Version: row.VersionTag, Database: input.Database, Username: input.Username,
			Instance: input.InstanceID, RequestID: input.RequestID,
		})
		if err != nil {
			return provisionSpec{}, err
		}
		if spec.plan.Action != planReuse || spec.instanceID != input.InstanceID || spec.create != nil {
			return provisionSpec{}, shared.Conflict("选定的数据库实例不可用")
		}
		spec.webLogical = true
		return spec, nil
	})
}

func (rt *router) webLogicalInstance(r *http.Request) (*AgentFacade, string, error) {
	f := rt.deps.provisioning
	if !f.Available() {
		return nil, "", shared.Unavailable("逻辑库管理不可用")
	}
	id := chi.URLParam(r, "id")
	if !containerIDPattern.MatchString(id) || id == f.service.deps.selfContainerID {
		return nil, "", shared.InvalidRequest("需要有效的完整实例 ID")
	}
	return f, id, nil
}

func (rt *router) createLogical(w http.ResponseWriter, r *http.Request) error {
	f, id, err := rt.webLogicalInstance(r)
	if err != nil {
		return err
	}
	body, err := middleware.ReadJSONBody(w, r, 4096)
	if err != nil {
		return err
	}
	fields := obj(body)
	input := webLogicalInput{InstanceID: id}
	for key, value := range fields {
		text, ok := value.(string)
		if !ok {
			return shared.InvalidRequest("建库参数应为文本")
		}
		switch key {
		case "database":
			input.Database = text
		case "username":
			input.Username = text
		case "requestId":
			input.RequestID = text
		default:
			return shared.InvalidRequest("不支持该建库参数")
		}
	}
	if !provisionIDPattern.MatchString(input.RequestID) {
		return shared.InvalidRequest("建库请求标识无效")
	}
	if err := validateSchemaDatabase(input.Database); err != nil {
		return err
	}
	task, err := seam.PanelAction(r.Context(), "database_provision", map[string]any{"input": input}, func() (ProvisionTask, error) { return f.submitWebLogical(r.Context(), input) })
	if err != nil {
		var rejected *AgentProvisionError
		if errors.As(err, &rejected) && rejected.NotDispatched {
			return shared.Conflict(rejected.Message)
		}
		return err
	}
	shared.SendJSON(w, http.StatusAccepted, projectWebLogicalTask(task))
	return nil
}

func (rt *router) logicalTasks(w http.ResponseWriter, r *http.Request) error {
	f, instanceID, err := rt.webLogicalInstance(r)
	if err != nil {
		return err
	}
	requestID := r.URL.Query().Get("requestId")
	if requestID != "" && !provisionIDPattern.MatchString(requestID) {
		return shared.InvalidRequest("建库请求标识无效")
	}
	f.operationMu.Lock()
	err = f.loadProvisions()
	tasks := []webLogicalTask{}
	if err == nil {
		for _, task := range f.operations {
			if (task.WebLogical || task.WebSynchronous && task.State == ProvisionUnknown && task.Resolution == nil) && task.InstanceID == instanceID && (requestID == "" || task.RequestID == requestID) {
				tasks = append(tasks, projectWebLogicalTask(task))
			}
		}
	}
	f.operationMu.Unlock()
	if err != nil {
		return err
	}
	slices.SortFunc(tasks, func(a, b webLogicalTask) int {
		if a.State != b.State {
			aOpen := a.State == ProvisionRunning || a.State == ProvisionUnknown
			bOpen := b.State == ProvisionRunning || b.State == ProvisionUnknown
			if aOpen && !bOpen {
				return -1
			}
			if bOpen && !aOpen {
				return 1
			}
		}
		if a.UpdatedAt == b.UpdatedAt {
			return strings.Compare(a.ID, b.ID)
		}
		return strings.Compare(b.UpdatedAt, a.UpdatedAt)
	})
	shared.SendJSON(w, http.StatusOK, tasks[:min(len(tasks), 20)])
	return nil
}

func (rt *router) reconcileLogical(w http.ResponseWriter, r *http.Request) error {
	f, instanceID, err := rt.webLogicalInstance(r)
	if err != nil {
		return err
	}
	ctx := r.Context()
	task, err := f.InspectProvision(ctx, chi.URLParam(r, "taskId"))
	if err != nil {
		return err
	}
	if (!task.WebLogical && !task.WebSynchronous) || task.InstanceID != instanceID {
		return shared.NotFound("该实例没有对应的建库任务")
	}
	if task.State == ProvisionUnknown && task.Resolution == nil {
		resolution := ProvisionResolution{ID: "web/" + task.ID, TaskID: task.ID, RequestID: task.RequestID, Target: task.Target, Digest: task.Digest, Evidence: "管理员发起核实，面板回读目标资源及原操作结束证据", Decision: "confirmed-completed"}
		if err := f.ReconcileProvision(ctx, resolution); err != nil {
			resolution.Decision = "confirmed-stopped"
			if err := f.ReconcileProvision(ctx, resolution); err != nil {
				return err
			}
		}
		task, err = f.InspectProvision(ctx, task.ID)
		if err != nil {
			return err
		}
	}
	shared.SendJSON(w, http.StatusOK, projectWebLogicalTask(task))
	return nil
}

func (f *AgentFacade) SubmitLogical(ctx context.Context, value any) (ProvisionTask, error) {
	if err := f.checkProvision(ctx); err != nil {
		return ProvisionTask{}, err
	}
	return f.submitWebLogical(ctx, value.(webLogicalInput))
}
