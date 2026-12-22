package websites

import (
	"context"
	"crypto/sha256"
	"encoding/hex"
	"encoding/json"
	"net/http"
	"net/url"
	"os"
	"path/filepath"
	"reflect"
	"strconv"
	"time"

	"elysian/server/internal/middleware"
	"elysian/server/internal/seam"
	"elysian/server/internal/shared"
	"elysian/server/internal/tasklog"
	"github.com/go-chi/chi/v5"
)

func decodeDeployment(w http.ResponseWriter, r *http.Request, v any) error {
	return middleware.DecodeJSONBody(w, r, v, 256<<10, middleware.DecodeJSONOptions{
		InvalidFieldsMessage: "部署请求格式无效",
	})
}
func mountDeploymentRoutes(r chi.Router, m *deploymentManager) {
	r.Post("/sources/archive", func(w http.ResponseWriter, r *http.Request) {
		mode := r.URL.Query().Get("mode")
		if mode == "" {
			mode = "source"
		}
		r.Body = http.MaxBytesReader(w, r.Body, m.engine.limits.ArchiveBytes+1)
		name, _ := url.QueryUnescape(r.Header.Get("X-File-Name"))
		src, err := m.archive(r.Context(), name, mode, r.Body)
		if err != nil {
			middleware.WriteError(w, err)
			return
		}
		shared.SendJSON(w, 201, src)
	})
	r.Post("/sources/git", func(w http.ResponseWriter, r *http.Request) {
		var in struct {
			URL   string `json:"url"`
			Ref   string `json:"ref"`
			Token string `json:"token"`
			Mode  string `json:"mode"`
		}
		if err := decodeDeployment(w, r, &in); err != nil {
			middleware.WriteError(w, err)
			return
		}
		if in.Mode == "" {
			in.Mode = "source"
		}
		src, err := m.git(in.URL, in.Ref, in.Token, in.Mode)
		if err != nil {
			middleware.WriteError(w, err)
			return
		}
		shared.SendJSON(w, 202, src)
	})
	r.Get("/sources/{sourceId}", func(w http.ResponseWriter, r *http.Request) {
		id := chi.URLParam(r, "sourceId")
		src, err := seam.PanelAction(r.Context(), "website_source_get", map[string]any{"sourceId": id}, func() (sourceRecord, error) { return m.getSource(id) })
		if err != nil {
			middleware.WriteError(w, err)
			return
		}
		w.Header().Set("Cache-Control", "no-store")
		shared.SendJSON(w, 200, src)
	})
	r.Get("/sources/{sourceId}/analysis", func(w http.ResponseWriter, r *http.Request) {
		id := chi.URLParam(r, "sourceId")
		src, err := seam.PanelAction(r.Context(), "website_source_get", map[string]any{"sourceId": id}, func() (sourceRecord, error) { return m.getSource(id) })
		if err != nil {
			middleware.WriteError(w, err)
			return
		}
		if src.Report == nil {
			shared.SendError(w, 409, "来源尚未识别完成")
			return
		}
		shared.SendJSON(w, 200, src.Report)
	})
	r.Delete("/sources/{sourceId}", func(w http.ResponseWriter, r *http.Request) {
		id := chi.URLParam(r, "sourceId")
		m.mu.Lock()
		defer m.mu.Unlock()
		for _, t := range m.tasks {
			if t.SourceID == id && (activeDeployment(t.State) || t.State == "awaiting-config") {
				shared.SendError(w, 409, "来源正在被部署任务使用")
				return
			}
		}
		if cancel := m.cancel[id]; cancel != nil {
			cancel()
		}
		if !safeDeploymentID(id) {
			shared.SendError(w, 400, "来源标识无效")
			return
		}
		delete(m.sources, id)
		_ = os.RemoveAll(filepath.Join(m.sourceRoot, id))
		shared.SendJSON(w, 200, map[string]bool{"ok": true})
	})
	r.Post("/deployments", func(w http.ResponseWriter, r *http.Request) {
		var in deploymentInput
		if err := decodeDeployment(w, r, &in); err != nil {
			middleware.WriteError(w, err)
			return
		}
		task, err := seam.PanelAction(r.Context(), "website_deployment_submit", map[string]any{"deployment": in}, func() (deploymentTask, error) { return m.submit(r.Context(), in) })
		if err != nil {
			middleware.WriteError(w, err)
			return
		}
		shared.SendJSON(w, 202, deploymentResponse(task))
	})
	r.Get("/deployments", func(w http.ResponseWriter, r *http.Request) {
		rows, err := seam.PanelRead(r.Context(), "website_deployments_list", func() ([]deploymentTask, error) { return m.taskRows(""), nil })
		if err != nil {
			middleware.WriteError(w, err)
			return
		}
		rows, err = m.reportTasks(r.Context(), rows)
		if err != nil {
			middleware.WriteError(w, err)
			return
		}
		w.Header().Set("Cache-Control", "no-store")
		shared.SendJSON(w, 200, rows)
	})
	r.Get("/deployments/{taskId}", func(w http.ResponseWriter, r *http.Request) {
		id := chi.URLParam(r, "taskId")
		task, err := seam.PanelAction(r.Context(), "website_deployment_get", map[string]any{"taskId": id}, func() (deploymentTask, error) { return m.getTask(id) })
		if err != nil {
			middleware.WriteError(w, err)
			return
		}
		rows, err := m.reportTasks(r.Context(), []deploymentTask{task})
		if err != nil {
			middleware.WriteError(w, err)
			return
		}
		w.Header().Set("Cache-Control", "no-store")
		shared.SendJSON(w, 200, rows[0])
	})
	r.Get("/deployments/{taskId}/logs", func(w http.ResponseWriter, r *http.Request) {
		id := chi.URLParam(r, "taskId")

		offset, _ := strconv.ParseInt(r.URL.Query().Get("offset"), 10, 64)
		if offset < 0 {
			shared.SendError(w, 400, "日志偏移无效")
			return
		}
		page, err := seam.PanelAction(r.Context(), "website_deployment_logs", map[string]any{"taskId": id, "offset": offset}, func() (tasklog.Page, error) { return m.logPage(id, offset) })
		if err != nil {
			middleware.WriteError(w, err)
			return
		}
		shared.SendJSON(w, 200, page)
	})
	r.Post("/deployments/{taskId}/cancel", func(w http.ResponseWriter, r *http.Request) {
		id := chi.URLParam(r, "taskId")
		_, err := seam.PanelAction(r.Context(), "website_deployment_cancel", map[string]any{"taskId": id}, func() (deploymentTask, error) {
			task, err := m.getTask(id)
			if err == nil {
				err = m.cancelTask(task)
			}
			return task, err
		})
		if err != nil {
			middleware.WriteError(w, err)
			return
		}
		shared.SendJSON(w, 202, map[string]bool{"ok": true})
	})
	r.Post("/deployments/{taskId}/resume", func(w http.ResponseWriter, r *http.Request) {
		id := chi.URLParam(r, "taskId")
		task, err := m.getTask(id)
		if err != nil {
			middleware.WriteError(w, err)
			return
		}
		if task.State != "awaiting-config" {
			shared.SendError(w, 409, "任务没有等待补充配置")
			return
		}
		var cfg buildConfig
		if err = decodeDeployment(w, r, &cfg); err != nil {
			middleware.WriteError(w, err)
			return
		}
		allowed := task.Config
		allowed.Artifact = cfg.Artifact
		if allowed.Target == "service" {
			allowed.Entry, allowed.Command = cfg.Entry, cfg.Command
		}
		if !reflect.DeepEqual(cfg, allowed) {
			shared.SendError(w, 400, "构建已完成，仅可补充入口、产物和启动命令")
			return
		}
		if cfg.Artifact == "" {
			shared.SendError(w, 400, "请填写部署产物路径")
			return
		}
		src, err := m.getSource(task.SourceID)
		if err == nil {
			c, e := candidateFor(src, cfg.CandidateID)
			if e == nil {
				e = validateDeploymentOptions(src, c, cfg)
			}
			if e != nil {
				err = shared.InvalidRequest(e.Error())
			}
		}
		if err != nil {
			middleware.WriteError(w, err)
			return
		}
		m.mu.Lock()
		t := m.tasks[id]
		if t == nil || t.State != "awaiting-config" || !reflect.DeepEqual(t.Config, task.Config) {
			m.mu.Unlock()
			shared.SendError(w, 409, "任务已经继续执行")
			return
		}
		expiry, _ := time.Parse(time.RFC3339, src.ExpiresAt)
		if !expiry.After(time.Now()) || !exists(filepath.Join(m.sourceRoot, id+"-output", ".ready")) {
			m.mu.Unlock()
			m.cleanup()
			shared.SendError(w, 409, "来源已过期或已构建工作区丢失，请取消原任务并重新部署")
			return
		}
		updated := task
		updated.Config = cfg
		updated.Input.Config = cfg
		updated.State = "queued"
		updated.Stage = "等待继续发布"
		updated.Artifacts = nil
		updated.SuggestedCommand = ""
		updated.Error = ""
		updated.UpdatedAt = time.Now().UTC().Format(time.RFC3339)
		err = m.publishTaskLocked(id, &updated)
		if err != nil {
			m.mu.Unlock()
			middleware.WriteError(w, err)
			return
		}
		ctx, cancel := context.WithCancel(context.Background())
		m.cancel[id] = cancel
		m.mu.Unlock()
		go m.execute(ctx, id, true)
		copy, _ := m.getTask(id)
		shared.SendJSON(w, 202, deploymentResponse(copy))
	})
	r.Post("/deployments/rollback/{projectId}", func(w http.ResponseWriter, r *http.Request) {
		id := chi.URLParam(r, "projectId")
		task, err := seam.PanelAction(r.Context(), "website_rollback", map[string]any{"id": id}, func() (deploymentTask, error) { return m.rollback(r.Context(), id) })
		if err != nil {
			middleware.WriteError(w, err)
			return
		}
		shared.SendJSON(w, 202, deploymentResponse(task))
	})
}
func (m *deploymentManager) logPage(id string, offset int64) (tasklog.Page, error) {
	if _, err := m.getTask(id); err != nil {
		return tasklog.Page{}, err
	}
	return tasklog.ReadPage(filepath.Join(m.logRoot, id+".log"), offset, 64<<10)
}

func (m *deploymentManager) rollback(ctx context.Context, id string) (deploymentTask, error) {
	return m.rollbackRequest(ctx, id, "", "")
}

func (m *deploymentManager) rollbackRequest(ctx context.Context, id, requestID, releaseID string) (deploymentTask, error) {
	digest := ""
	if requestID != "" {
		if !safeDeploymentID(requestID) || !safeDeploymentID(releaseID) {
			return deploymentTask{}, shared.InvalidRequest("回滚需要固定请求标识和上一版本标识")
		}
		encoded, _ := json.Marshal([]string{"rollback", id, requestID, releaseID})
		sum := sha256.Sum256(encoded)
		digest = hex.EncodeToString(sum[:])
		m.mu.Lock()
		for _, task := range m.tasks {
			if task.Input.RequestID == requestID {
				copy := *task
				m.mu.Unlock()
				if task.RequestDigest != digest {
					return deploymentTask{}, shared.InvalidRequest("请求标识已用于其他部署")
				}
				return copy, nil
			}
		}
		m.mu.Unlock()
	}
	if !m.service.inProgress.acquire(id) {
		return deploymentTask{}, shared.Conflict("项目正在执行其他操作")
	}
	started := false
	defer func() {
		if !started {
			m.service.inProgress.remove(id)
		}
	}()
	if m.blocked(id, "") {
		return deploymentTask{}, shared.Conflict("项目已有未结束的部署任务")
	}
	row, err := m.service.record(ctx, id)
	if err != nil {
		return deploymentTask{}, err
	}
	if row.PreviousRelease == nil {
		return deploymentTask{}, shared.InvalidRequest("没有上一成功版本可回滚")
	}
	if err = checkTarget(row, row.PreviousRelease.Target); err != nil {
		return deploymentTask{}, err
	}
	if releaseID != "" && row.PreviousRelease.ID != releaseID {
		return deploymentTask{}, shared.InvalidRequest("上一成功版本已变化，请重新读取并审批")
	}
	taskID := newDeploymentID()
	now := time.Now().UTC().Format(time.RFC3339)
	t := deploymentTask{RequestDigest: digest, Port: row.Port, ID: taskID, SourceID: row.PreviousRelease.SourceID, ProjectID: id, Name: row.Name, State: "queued", Stage: "等待回滚", CreatedAt: now, UpdatedAt: now, TestResult: "skipped", Input: deploymentInput{ProjectID: id, RequestID: requestID}, Config: buildConfig{SPAFallback: row.PreviousRelease.SPAFallback, HealthCheck: row.PreviousRelease.HealthCheck, CandidateID: "rollback", Target: row.PreviousRelease.Target, Command: row.PreviousRelease.Command, RuntimeVersion: row.PreviousRelease.RuntimeVersion, BuildVersion: row.PreviousRelease.BuildVersion, SkipTests: true}}
	parent, cancelTask := context.WithCancel(context.Background())
	m.mu.Lock()
	for _, other := range m.tasks {
		if conflictsWithDeployment(other, id, row.Name) {
			m.mu.Unlock()
			cancelTask()
			return deploymentTask{}, shared.Conflict("项目已有未结束的部署任务")
		}
	}
	err = m.publishTaskLocked(taskID, &t)
	if err == nil {
		m.cancel[taskID] = cancelTask
	}
	m.mu.Unlock()
	if err != nil {
		cancelTask()
		return deploymentTask{}, err
	}
	started = true
	go func() {
		defer cancelTask()
		var finish func(*deploymentTask)
		defer func() { m.finishExecution(taskID, finish, parent.Err() != nil) }()
		defer m.service.inProgress.remove(id)
		ctx, cancel := context.WithTimeout(parent, m.engine.limits.Timeout)
		defer cancel()
		select {
		case m.workers <- struct{}{}:
		case <-ctx.Done():
			m.fail(taskID, ctx.Err(), true)
			return
		}
		defer func() { <-m.workers }()
		if err := m.service.assertRecordContainer(ctx, row); err != nil {
			m.fail(taskID, err, ctx.Err() == context.Canceled)
			return
		}
		previousRunning := false
		if row.ContainerID != nil {
			info, e := m.service.deps.docker.Inspect(ctx, *row.ContainerID)
			if e != nil {
				m.fail(taskID, e, false)
				return
			}
			previousRunning, _ = object(info["State"])["Running"].(bool)
		}
		oldRelease := *row.PreviousRelease
		if err := validateHealthCheck(oldRelease.HealthCheck); err != nil {
			m.fail(taskID, err, false)
			return
		}
		if staticSite(row) {
			updated := copyRecord(row)
			updated.Enabled = true
			updated.CurrentRelease = &oldRelease
			updated.PreviousRelease = row.CurrentRelease
			updated.BuildRuntimeVersion = oldRelease.BuildVersion
			var persisted bool
			if err = m.publishStatic(ctx, taskID, &row, updated, t, &persisted); err != nil {
				m.fail(taskID, err, ctx.Err() != nil)
				return
			}
			finish = finishSuccessfulRelease
			return
		}
		if err := m.prepareImages(ctx, taskID, oldRelease.RuntimeImage); err != nil {
			m.fail(taskID, err, ctx.Err() == context.Canceled)
			return
		}
		updated := releaseAsRecord(row, oldRelease)
		updated.PreviousRelease = row.CurrentRelease
		name := m.service.deps.docker.NewContainerName()
		creation := time.Now()
		container, err := m.service.deps.docker.Create(ctx, containerCreateInput{ImageRef: oldRelease.RuntimeImage, Kind: runtimeRecordKind(updated), Version: runtimeRecordVersion(updated), ProjectID: id, Port: row.Port, BindSource: oldRelease.Directory, AccessMode: row.AccessMode, Command: updated.DeployCommand, ContainerName: name})
		if err != nil {
			m.fail(taskID, err, ctx.Err() == context.Canceled)
			return
		}
		updated.ContainerID = stringPtr(container)
		updated.ContainerName = stringPtr(name)
		updated = syncReleaseRecord(updated)
		if err = m.mutate(taskID, func(t *deploymentTask) {
			t.State = "publishing"
			t.Phases = append(t.Phases, deploymentPhase{Name: "创建候选容器", Result: "passed", DurationMS: time.Since(creation).Milliseconds()})
			t.Stage = "切换上一成功版本"
			t.Previous = &row
			t.PreviousRunning = previousRunning
			t.Pending = &updated
		}); err != nil {
			m.engine.remove(container)
			m.fail(taskID, err, ctx.Err() == context.Canceled)
			return
		}
		err = m.switchRelease(ctx, taskID, &row, updated)
		if err != nil {
			m.fail(taskID, err, ctx.Err() == context.Canceled)
			return
		}
		retired := releaseAsRecord(row, oldRelease)
		if _, e := m.service.deps.docker.RemoveManaged(ctx, recordIdentity(retired, m.service.deps.selfContainerID)); e != nil {
			m.log(taskID, "回滚前的备用容器清理需要处理："+e.Error())
		}
		finish = finishSuccessfulRelease
	}()
	return t, nil
}

func (m *deploymentManager) cancelTask(task deploymentTask) error {
	m.mu.Lock()
	defer m.mu.Unlock()
	current := m.tasks[task.ID]
	if current == nil {
		return shared.NotFound("部署任务不存在")
	}
	if current.State == "unknown" {
		return shared.Conflict("清理或恢复尚未确认，请刷新核实结果")
	}
	if current.State == "awaiting-config" {
		updated := *current
		updated.State, updated.Stage = "cancelled", "已取消"
		updated.UpdatedAt = time.Now().UTC().Format(time.RFC3339)
		if err := m.publishTaskLocked(task.ID, &updated); err != nil {
			return err
		}
		m.releaseStagedCertificate(&updated)
		if cancel := m.cancel[task.ID]; cancel != nil {
			cancel()
		}
		return os.RemoveAll(filepath.Join(m.sourceRoot, task.ID+"-output"))
	}
	if cancel := m.cancel[task.ID]; cancel != nil && activeDeployment(current.State) && current.Release == nil {
		cancel()
		updated := *current
		updated.Stage = "正在取消并清理资源"
		return m.publishTaskLocked(task.ID, &updated)
	}
	return nil
}

func (m *deploymentManager) taskRows(project string) []deploymentTask {
	m.mu.Lock()
	defer m.mu.Unlock()
	rows := []deploymentTask{}
	for _, task := range m.tasks {
		if project != "" && agentTaskTarget(*task) != project {
			continue
		}
		raw, _ := json.Marshal(task)
		var copy deploymentTask
		_ = json.Unmarshal(raw, &copy)
		rows = append(rows, copy)
	}
	return rows
}

func deploymentResponse(t deploymentTask) deploymentTask {
	t.Pending, t.Previous, t.StagedCertificate = nil, nil, nil
	return t
}
