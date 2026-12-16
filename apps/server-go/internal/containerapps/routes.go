package containerapps

import (
	"context"
	"errors"
	"io"
	"net/http"
	"time"

	"github.com/go-chi/chi/v5"

	"elysian/server/internal/middleware"
	"elysian/server/internal/seam"
	"elysian/server/internal/shared"
)

// maxCreateBodyBytes 建工作区与构建请求的 JSON 体上限：远小于读体守卫的缺省值即可。
const maxCreateBodyBytes int64 = 8 * 1024

// notReadyBuildMsg 引擎不可用时六个构建端点整组 503 的固定文案（与 docker 域
// notReadyPrefix 同句）；文件端点不受影响。
const notReadyBuildMsg = "Docker 服务未就绪"

// AppView 交给界面的工作区视图：登记事实加当场扫出的文件清单。
type AppView struct {
	Slug        string      `json:"slug"`
	DisplayName string      `json:"displayName"`
	CreatedAt   string      `json:"createdAt"`
	Directory   string      `json:"directory"`
	Files       []FileEntry `json:"files"`
}

// createInput 建工作区的请求体。
type createInput struct {
	Slug        string `json:"slug"`
	DisplayName string `json:"displayName"`
}

// contentBody 读文本的响应体。
type contentBody struct {
	Path    string    `json:"path"`
	Content string    `json:"content"`
	File    FileEntry `json:"file"`
}

// Now 注入当前时间，测试可替换。
type Now func() time.Time

// Handler 是挂载用的路由构造器。构建相关字段（ADR-0021）与 websites 片 Deps 同款
// 注入形状：引擎事实由装配层给，EngineAvailable 为假时六个构建端点整组 503。
type Handler struct {
	Registry *Registry
	Time     Now
	// EngineAvailable 容器片就绪事实（docker.Stack.Ready）。
	EngineAvailable bool
	// Engine Engine API 传输器（构建预览的占用回查用）。
	Engine seam.DockerTransport
	// Policy 镜像源校验（docker 域 CheckRegistryHost 注入）。
	Policy func(ctx context.Context, host string) error
	// Logs 操作日志接缝（提交与取消构建记审计）。
	Logs seam.Logs
	// Builds 构建任务机；nil 视同引擎不可用（装配防御）。
	Builds *BuildManager
}

func (h Handler) workspace() workspaceService {
	return workspaceService{registry: h.Registry, builds: h.Builds}
}

// Router 构造容器工作区的 chi 路由。挂载点 /api/container-apps，
// 与其余域片一样经鉴权中间件（app 装配层在 app 级 requireSession 已覆盖全部 /api/*）。
func (h Handler) Router() chi.Router {
	r := chi.NewRouter()
	r.Use(middleware.EndpointErrorHandler)
	r.Use(middleware.SameOriginGuard())

	r.Get("/", h.list)
	r.Post("/", h.create)
	r.Route("/{slug}", func(r chi.Router) {
		r.Delete("/", h.remove)
		r.Get("/files", h.listFiles)
		r.Put("/files", h.uploadFile)
		r.Delete("/files", h.deleteFile)
		r.Get("/content", h.readContent)
		r.Put("/content", h.writeContent)
		r.Get("/compose-check", h.checkCompose)
		r.Post("/builds/preview", h.buildEndpoint(h.previewBuild))
		r.Post("/builds", h.buildEndpoint(h.submitBuild))
		r.Get("/builds", h.buildEndpoint(h.listBuilds))
		r.Get("/builds/{taskId}", h.buildEndpoint(h.getBuild))
		r.Get("/builds/{taskId}/logs", h.buildEndpoint(h.getBuildLogs))
		r.Post("/builds/{taskId}/cancel", h.buildEndpoint(h.cancelBuild))
	})
	return r
}

// buildsReady 判构建端点是否可用：引擎事实 + 传输器 + 任务机三件齐备。
func (h Handler) buildsReady() bool {
	return h.EngineAvailable && h.Engine != nil && h.Builds != nil
}

func (h Handler) buildEndpoint(ready http.HandlerFunc) http.HandlerFunc {
	if !h.buildsReady() {
		return middleware.Unavailable(notReadyBuildMsg)
	}
	return ready
}

// view 组装单个工作区的界面视图。
func (h Handler) view(ctx context.Context, record Record) (AppView, error) {
	dir := WorkspaceDir(h.Registry.MountRoot, record.Slug)
	files, err := seam.PanelAction(ctx, "workspace_list_files", map[string]any{"slug": record.Slug}, func() ([]FileEntry, error) { return ListFiles(dir) })
	if err != nil {
		return AppView{}, err
	}
	return AppView{
		Slug:        record.Slug,
		DisplayName: record.DisplayName,
		CreatedAt:   record.CreatedAt,
		Directory:   dir,
		Files:       files,
	}, nil
}

func (h Handler) list(w http.ResponseWriter, r *http.Request) {
	records, err := seam.PanelRead(r.Context(), "app_list", h.Registry.List)
	if err != nil {
		writeError(w, err)
		return
	}
	apps := make([]AppView, 0, len(records))
	for _, record := range records {
		view, viewErr := h.view(r.Context(), record)
		if viewErr != nil {
			writeError(w, viewErr)
			return
		}
		apps = append(apps, view)
	}
	shared.SendJSON(w, http.StatusOK, map[string]any{"apps": apps})
}

func (h Handler) create(w http.ResponseWriter, r *http.Request) {
	var input createInput
	if err := middleware.DecodeJSONBody(w, r, &input, maxCreateBodyBytes, middleware.DecodeJSONOptions{
		DisallowUnknownFields: true,
		InvalidFieldsMessage:  "工作区请求字段无效",
	}); err != nil {
		writeError(w, err)
		return
	}
	record, err := seam.PanelAction(r.Context(), "app_workspace_create", map[string]any{"slug": input.Slug, "name": input.DisplayName}, func() (Record, error) { return h.createWorkspace(r.Context(), input.Slug, input.DisplayName) })
	if err != nil {
		writeError(w, err)
		return
	}
	view, err := h.view(r.Context(), record)
	if err != nil {
		writeError(w, err)
		return
	}
	shared.SendJSON(w, http.StatusCreated, view)
}

func (h Handler) remove(w http.ResponseWriter, r *http.Request) {
	slug := chi.URLParam(r, "slug")
	_, err := seam.PanelAction(r.Context(), "app_workspace_remove", map[string]any{"slug": slug}, func() (map[string]bool, error) { return nil, h.workspace().remove(r.Context(), slug, "") })
	if err != nil {
		writeError(w, err)
		return
	}
	w.WriteHeader(http.StatusNoContent)
}

func (h Handler) listFiles(w http.ResponseWriter, r *http.Request) {
	slug := chi.URLParam(r, "slug")
	record, err := seam.PanelAction(r.Context(), "app_lookup", map[string]any{"slug": slug}, func() (Record, error) { return h.Registry.Lookup(slug) })
	if err != nil {
		writeError(w, err)
		return
	}
	view, err := h.view(r.Context(), record)
	if err != nil {
		writeError(w, err)
		return
	}
	shared.SendJSON(w, http.StatusOK, map[string]any{"files": view.Files})
}

func (h Handler) uploadFile(w http.ResponseWriter, r *http.Request) {
	slug := chi.URLParam(r, "slug")
	workspace := h.workspace()
	release, lockErr := workspace.lockEditable(r.Context(), slug)
	if lockErr != nil {
		writeError(w, lockErr)
		return
	}
	defer release()
	dir, rel, err := workspace.resolvePath(slug, r.URL.Query().Get("path"))
	if err != nil {
		writeError(w, err)
		return
	}
	if ContentType(r) != "application/octet-stream" {
		writeError(w, &ContentTypeError{Got: r.Header.Get("Content-Type")})
		return
	}
	limited := http.MaxBytesReader(w, r.Body, maxFileBytes+1)
	entry, err := Upload(dir, rel, limited, r.ContentLength)
	if err != nil {
		writeError(w, err)
		return
	}
	shared.SendJSON(w, http.StatusOK, entry)
}

func (h Handler) deleteFile(w http.ResponseWriter, r *http.Request) {
	_, err := h.editText(r, "", true)
	if err != nil {
		writeError(w, err)
		return
	}
	w.WriteHeader(http.StatusNoContent)
}
func (h Handler) readContent(w http.ResponseWriter, r *http.Request) {
	slug, path := chi.URLParam(r, "slug"), r.URL.Query().Get("path")
	body, err := seam.PanelAction(r.Context(), "workspace_read_file", map[string]any{"slug": slug, "path": path}, func() (contentBody, error) { return h.workspace().read(slug, path) })
	if err != nil {
		writeError(w, err)
		return
	}
	shared.SendJSON(w, http.StatusOK, body)
}
func (h Handler) editText(r *http.Request, content string, remove bool) (any, error) {
	slug, path := chi.URLParam(r, "slug"), r.URL.Query().Get("path")
	args := map[string]any{"slug": slug, "path": path}
	if remove {
		args["remove"] = true
	} else {
		args["content"] = content
	}
	return seam.PanelAction(r.Context(), "app_workspace_write", args, func() (any, error) { return h.workspace().edit(r.Context(), slug, path, content, "", remove) })
}
func (h Handler) writeContent(w http.ResponseWriter, r *http.Request) {
	if ContentType(r) != "text/plain" {
		writeError(w, &TextTypeError{})
		return
	}
	raw, err := io.ReadAll(io.LimitReader(r.Body, maxTextBytes+1))
	if err != nil {
		writeError(w, err)
		return
	}
	entry, err := h.editText(r, string(raw), false)
	if err != nil {
		writeError(w, err)
		return
	}
	shared.SendJSON(w, http.StatusOK, entry)
}
func (h Handler) checkCompose(w http.ResponseWriter, r *http.Request) {
	slug, path := chi.URLParam(r, "slug"), r.URL.Query().Get("path")
	result, err := seam.PanelAction(r.Context(), "compose_check", map[string]any{"slug": slug, "compose": path}, func() (CheckResult, error) { return h.workspace().checkCompose(slug, path) })
	if err != nil {
		writeError(w, err)
		return
	}
	shared.SendJSON(w, http.StatusOK, result)
}

// TextTypeError 内容编辑的 Content-Type 不符；映射 415。
type TextTypeError struct{}

// Error 实现 error；消息是 API 契约（中文，逐字）。
func (e *TextTypeError) Error() string { return "编辑内容必须以 text/plain 提交" }

// writeError 按错误类型映射响应；未知错误交回 middleware 一律 500，不伪装成 4xx。
func writeError(w http.ResponseWriter, err error) {
	var notFound *NotFoundError
	var fileNotFound *FileNotFoundError
	var exists *AlreadyExistsError
	var tooLarge *TooLargeError
	var contentType *ContentTypeError
	var typeError *TextTypeError
	switch {
	case errors.As(err, &notFound):
		shared.SendError(w, http.StatusNotFound, err.Error())
	case errors.As(err, &fileNotFound):
		shared.SendError(w, http.StatusNotFound, err.Error())
	case errors.As(err, &exists):
		shared.SendError(w, http.StatusConflict, err.Error())
	case errors.As(err, &tooLarge):
		shared.SendError(w, http.StatusRequestEntityTooLarge, err.Error())
	case errors.As(err, &contentType):
		shared.SendError(w, http.StatusUnsupportedMediaType, err.Error())
	case errors.As(err, &typeError):
		shared.SendError(w, http.StatusUnsupportedMediaType, err.Error())
	default:
		middleware.WriteError(w, err)
	}
}

// ---------- 镜像构建端点（ADR-0021） ----------

// decodeBuildInput 读并校验构建请求体：DisallowUnknownFields + 两模式互斥字段面，
// 不符一律 400「构建请求字段无效」。
func (h Handler) decodeBuildInput(w http.ResponseWriter, r *http.Request, forSubmit bool) (BuildPlanInput, error) {
	var input BuildPlanInput
	if err := middleware.DecodeJSONBody(w, r, &input, maxCreateBodyBytes, middleware.DecodeJSONOptions{
		DisallowUnknownFields: true,
		InvalidFieldsMessage:  buildInputInvalidMessage,
	}); err != nil {
		return BuildPlanInput{}, err
	}
	if err := input.validateBuildInputShape(forSubmit); err != nil {
		return BuildPlanInput{}, err
	}
	return input, nil
}

// buildWorkspaceDir 解析 slug 并给出工作区绝对目录（构建端点专用，不带 path 参数）。
func (h Handler) buildWorkspaceDir(w http.ResponseWriter, r *http.Request) (string, string, bool) {
	slug := chi.URLParam(r, "slug")
	if err := ValidateSlug(slug); err != nil {
		writeError(w, err)
		return "", "", false
	}
	dir, err := h.Registry.Directory(slug)
	if err != nil {
		writeError(w, err)
		return "", "", false
	}
	return dir, slug, true
}

// previewBuild POST /{slug}/builds/preview：构建预览（只读不构建），做引擎镜像占用
// 回查与 FROM 源 DNS 校验。
func (h Handler) previewBuild(w http.ResponseWriter, r *http.Request) {
	workspaceDir, slug, ok := h.buildWorkspaceDir(w, r)
	if !ok {
		return
	}
	input, err := h.decodeBuildInput(w, r, false)
	if err != nil {
		writeError(w, err)
		return
	}
	if call := seam.PanelCall(r.Context()); call != nil {
		preview, err := call(r.Context(), "app_build_preview", map[string]any{"slug": slug, "input": input})
		if err != nil {
			writeError(w, err)
			return
		}
		shared.SendJSON(w, http.StatusOK, preview)
		return
	}
	switch input.Mode {
	case buildModeDockerfile:
		preview, err := PreviewDockerfileBuild(r.Context(), h.Engine, workspaceDir, slug, input, h.Policy)
		if err != nil {
			writeError(w, err)
			return
		}
		shared.SendJSON(w, http.StatusOK, preview)
	case buildModeCompose:
		preview, err := PreviewComposeBuild(r.Context(), h.Engine, workspaceDir, slug, input.Compose, h.Policy)
		if err != nil {
			writeError(w, err)
			return
		}
		shared.SendJSON(w, http.StatusOK, preview)
	default:
		writeError(w, buildInputInvalid())
	}
}

// submitBuild POST /{slug}/builds：提交构建任务（202 + 任务对象；幂等同参返回原任务）。
func (h Handler) submitBuild(w http.ResponseWriter, r *http.Request) {
	workspaceDir, slug, ok := h.buildWorkspaceDir(w, r)
	if !ok {
		return
	}
	input, err := h.decodeBuildInput(w, r, true)
	if err != nil {
		writeError(w, err)
		return
	}
	task, err := seam.PanelAction(r.Context(), "app_build_submit", map[string]any{"slug": slug, "input": input}, func() (BuildTask, error) {
		task, _, err := h.Builds.Submit(r.Context(), workspaceDir, slug, input)
		return task, err
	})
	if err != nil {
		h.recordBuildOperation(r, slug, "提交应用镜像构建", http.StatusAccepted, err)
		writeError(w, err)
		return
	}
	h.recordBuildOperation(r, slug, "提交应用镜像构建", http.StatusAccepted, nil)
	shared.SendJSON(w, http.StatusAccepted, task)
}

// listBuilds GET /{slug}/builds：按创建时间倒序列出任务（no-store）。
func (h Handler) listBuilds(w http.ResponseWriter, r *http.Request) {
	_, slug, ok := h.buildWorkspaceDir(w, r)
	if !ok {
		return
	}
	w.Header().Set("Cache-Control", "no-store")
	builds, err := seam.PanelAction(r.Context(), "build_list", map[string]any{"slug": slug}, func() ([]BuildTask, error) { return h.Builds.List(slug), nil })
	if err != nil {
		writeError(w, err)
		return
	}
	shared.SendJSON(w, http.StatusOK, map[string]any{"builds": builds})
}

// getBuild GET /{slug}/builds/{taskId}：单任务（no-store）。
func (h Handler) getBuild(w http.ResponseWriter, r *http.Request) {
	_, slug, ok := h.buildWorkspaceDir(w, r)
	if !ok {
		return
	}
	id := chi.URLParam(r, "taskId")
	task, err := seam.PanelAction(r.Context(), "build_get", map[string]any{"slug": slug, "task": id}, func() (BuildTask, error) { return h.Builds.Get(slug, id) })
	if err != nil {
		writeError(w, err)
		return
	}
	w.Header().Set("Cache-Control", "no-store")
	shared.SendJSON(w, http.StatusOK, task)
}

// getBuildLogs GET /{slug}/builds/{taskId}/logs?offset=0：分页日志（与 websites 部署
// 日志同形状：lines/next/total，单次最多 64 KiB）。
func (h Handler) getBuildLogs(w http.ResponseWriter, r *http.Request) {
	_, slug, ok := h.buildWorkspaceDir(w, r)
	if !ok {
		return
	}
	id, cursor := chi.URLParam(r, "taskId"), r.URL.Query().Get("offset")
	page, err := seam.PanelAction(r.Context(), "app_build_logs", map[string]any{"slug": slug, "taskId": id, "cursor": cursor}, func() (any, error) { return h.Builds.ReadLogWindow(slug, id, cursor) })
	if err != nil {
		writeError(w, err)
		return
	}
	shared.SendJSON(w, http.StatusOK, page)
}

// cancelBuild POST /{slug}/builds/{taskId}/cancel：取消活跃任务（排队中直接终态，
// 构建中取消引擎流）。
func (h Handler) cancelBuild(w http.ResponseWriter, r *http.Request) {
	_, slug, ok := h.buildWorkspaceDir(w, r)
	if !ok {
		return
	}
	taskID := chi.URLParam(r, "taskId")
	_, err := seam.PanelAction(r.Context(), "build_cancel", map[string]any{"slug": slug, "task": taskID}, func() (BuildTask, error) { return BuildTask{}, h.Builds.Cancel(slug, taskID) })
	if err != nil {
		h.recordBuildOperation(r, slug, "取消应用镜像构建", http.StatusAccepted, err)
		writeError(w, err)
		return
	}
	h.recordBuildOperation(r, slug, "取消应用镜像构建", http.StatusAccepted, nil)
	shared.SendJSON(w, http.StatusAccepted, map[string]bool{"ok": true})
}

// recordBuildOperation 提交/取消构建的操作审计（Category containers，Result 随错误
// 有无定 success/failure；对齐 docker 终端先例）。
func (h Handler) recordBuildOperation(r *http.Request, slug, action string, successStatus int, failure error) {
	if h.Logs == nil {
		return
	}
	status := successStatus
	result := "success"
	if failure != nil {
		result = "failure"
		var invalid *shared.InvalidRequestError
		var guard *shared.EndpointGuardError
		switch {
		case errors.As(failure, &invalid):
			status = invalid.Status
		case errors.As(failure, &guard):
			status = guard.Status
		default:
			status = http.StatusInternalServerError
		}
	}
	target := slug
	h.Logs.RecordOperation(seam.OperationRecord{
		Category:   "containers",
		Action:     action,
		Target:     &target,
		Result:     result,
		Method:     r.Method,
		Path:       r.URL.Path,
		HTTPStatus: &status,
	})
}
