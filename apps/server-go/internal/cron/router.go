package cron

import (
	"bytes"
	"errors"
	"fmt"
	"io"
	"net/http"
	"strconv"
	"strings"

	"github.com/go-chi/chi/v5"

	"elysian/server/internal/contract"
	"elysian/server/internal/middleware"
	"elysian/server/internal/seam"
	"elysian/server/internal/shared"
)

// 创建和编辑的总预算含环境变量、路径及 JSON 转义；64 个 4 KiB 参数最坏转义需 1.5 MiB。
const maxCronJobBodyBytes int64 = 2 << 20
const maxCronJSONBodyBytes int64 = 128 * 1024

type jobRequestBody struct {
	Name              string                  `json:"name"`
	Description       string                  `json:"description"`
	Enabled           *bool                   `json:"enabled"`
	Schedule          string                  `json:"schedule"`
	Payload           contract.CronPayload    `json:"payload"`
	RunAs             string                  `json:"runAs"`
	WorkingDir        string                  `json:"workingDir"`
	TimeoutSeconds    *int                    `json:"timeoutSeconds"`
	OverlapPolicy     string                  `json:"overlapPolicy"`
	Env               []contract.CronEnvInput `json:"env"`
	ExpectedUpdatedAt string                  `json:"expectedUpdatedAt"`
}

func (b jobRequestBody) toMutationInput(forAgent bool) JobMutationInput {
	return JobMutationInput{
		Name:              b.Name,
		Description:       b.Description,
		Enabled:           b.Enabled,
		Schedule:          b.Schedule,
		Payload:           b.Payload,
		RunAs:             b.RunAs,
		WorkingDir:        b.WorkingDir,
		TimeoutSeconds:    b.TimeoutSeconds,
		OverlapPolicy:     b.OverlapPolicy,
		Env:               b.Env,
		ExpectedUpdatedAt: b.ExpectedUpdatedAt,
		ForAgent:          forAgent,
	}
}

type runsListBody struct {
	Runs []contract.ScheduledRun `json:"runs"`
}

type okBody struct {
	OK bool `json:"ok"`
}

func newRouter(svc *service, available bool) chi.Router {
	r := chi.NewRouter()
	if !available || svc == nil {
		// chi 的 NotFound 不经过 Use 中间件，503 短路须以全捕获路由承载。
		unavailable := middleware.Unavailable(unavailableMsg)
		r.HandleFunc("/", unavailable)
		r.HandleFunc("/*", unavailable)
		return r
	}

	r.Use(middleware.EndpointErrorHandler)
	r.Use(middleware.SameOriginGuard())

	r.Get("/events", svc.store.events.serve)
	r.Get("/jobs", middleware.HandleError(func(w http.ResponseWriter, req *http.Request) error {
		report, err := seam.PanelAction(req.Context(), "cron_list", nil, func() (contract.ScheduledJobListReport, error) {
			return svc.List(req.Context())
		})
		if err != nil {
			return err
		}
		if report.Jobs == nil {
			report.Jobs = []contract.ScheduledJob{}
		}
		shared.SendJSON(w, http.StatusOK, report)
		return nil
	}))

	// 创建与更新可能携带敏感 env 明文，按 ADR-0093 面板敏感字段例外直调域服务，避免凭据进入工具参数层。
	r.Post("/jobs", middleware.HandleError(func(w http.ResponseWriter, req *http.Request) error {
		var body jobRequestBody
		if err := decodeJobBody(w, req, &body); err != nil {
			return err
		}
		job, err := svc.Create(req.Context(), body.toMutationInput(false))
		if err != nil {
			return err
		}
		shared.SendJSON(w, http.StatusCreated, job)
		return nil
	}))

	r.Get("/jobs/{id}", middleware.HandleError(func(w http.ResponseWriter, req *http.Request) error {
		id := chi.URLParam(req, "id")
		job, err := seam.PanelAction(req.Context(), "cron_get", map[string]any{"id": id}, func() (contract.ScheduledJob, error) {
			return svc.Get(req.Context(), id)
		})
		if err != nil {
			return err
		}
		if job.Env == nil {
			job.Env = []contract.CronEnvView{}
		}
		shared.SendJSON(w, http.StatusOK, job)
		return nil
	}))

	r.Put("/jobs/{id}", middleware.HandleError(func(w http.ResponseWriter, req *http.Request) error {
		var body jobRequestBody
		if err := decodeJobBody(w, req, &body); err != nil {
			return err
		}
		job, err := svc.Update(req.Context(), chi.URLParam(req, "id"), body.toMutationInput(false), false)
		if err != nil {
			return err
		}
		shared.SendJSON(w, http.StatusOK, job)
		return nil
	}))

	r.Patch("/jobs/{id}/enabled", middleware.HandleError(func(w http.ResponseWriter, req *http.Request) error {
		var body struct {
			Enabled *bool `json:"enabled"`
		}
		if err := middleware.DecodeJSONBody(w, req, &body, maxCronJSONBodyBytes, middleware.DecodeJSONOptions{
			DisallowUnknownFields: true,
			InvalidFieldsMessage:  "启停请求参数无效",
			NonObjectMessage:      "启停请求体必须是 JSON 对象",
		}); err != nil {
			return err
		}
		if body.Enabled == nil {
			return shared.InvalidRequest("开关状态须为布尔值")
		}
		id := chi.URLParam(req, "id")
		enabled := *body.Enabled
		job, err := seam.PanelAction(req.Context(), "cron_toggle", map[string]any{"id": id, "enabled": enabled}, func() (contract.ScheduledJob, error) {
			return svc.Toggle(req.Context(), id, enabled)
		})
		if err != nil {
			return err
		}
		if job.Env == nil {
			job.Env = []contract.CronEnvView{}
		}
		shared.SendJSON(w, http.StatusOK, job)
		return nil
	}))

	r.Delete("/jobs/{id}", middleware.HandleError(func(w http.ResponseWriter, req *http.Request) error {
		id := chi.URLParam(req, "id")
		_, err := seam.PanelAction(req.Context(), "cron_delete", map[string]any{"id": id}, func() (map[string]bool, error) {
			if err := svc.Delete(req.Context(), id); err != nil {
				return nil, err
			}
			return map[string]bool{"ok": true}, nil
		})
		if err != nil {
			return err
		}
		shared.SendJSON(w, http.StatusOK, okBody{OK: true})
		return nil
	}))

	r.Post("/preview", middleware.HandleError(func(w http.ResponseWriter, req *http.Request) error {
		var body struct {
			Expression string `json:"expression"`
		}
		if err := middleware.DecodeJSONBody(w, req, &body, maxCronJSONBodyBytes, middleware.DecodeJSONOptions{
			DisallowUnknownFields: true,
			InvalidFieldsMessage:  "预览请求参数无效",
			NonObjectMessage:      "预览请求体必须是 JSON 对象",
		}); err != nil {
			return err
		}
		report, err := svc.Preview(req.Context(), body.Expression)
		if err != nil {
			return err
		}
		if report.NextRuns == nil {
			report.NextRuns = []string{}
		}
		shared.SendJSON(w, http.StatusOK, report)
		return nil
	}))

	r.Get("/jobs/{id}/run-request", middleware.HandleError(func(w http.ResponseWriter, req *http.Request) error {
		run, err := svc.LookupRun(chi.URLParam(req, "id"), req.URL.Query().Get("requestId"))
		if err != nil {
			return err
		}
		shared.SendJSON(w, http.StatusOK, map[string]*contract.ScheduledRun{"run": run})
		return nil
	}))

	r.Post("/jobs/{id}/run", middleware.HandleError(func(w http.ResponseWriter, req *http.Request) error {
		requestID, err := readOptionalRunRequestID(w, req)
		if err != nil {
			return err
		}
		id := chi.URLParam(req, "id")
		args := map[string]any{"id": id}
		if requestID != "" {
			args["requestId"] = requestID
		}
		run, err := seam.PanelAction(req.Context(), "cron_run_now", args, func() (contract.ScheduledRun, error) {
			return svc.RunNow(req.Context(), id, "manual", requestID)
		})
		if err != nil {
			return err
		}
		shared.SendJSON(w, http.StatusAccepted, run)
		return nil
	}))

	r.Get("/jobs/{id}/runs", middleware.HandleError(func(w http.ResponseWriter, req *http.Request) error {
		limit, err := parseLimitParam(req.URL.Query().Get("limit"))
		if err != nil {
			return err
		}
		id := chi.URLParam(req, "id")
		runs, err := seam.PanelAction(req.Context(), "cron_runs_list", map[string]any{"id": id, "limit": limit}, func() ([]contract.ScheduledRun, error) {
			return svc.ListRuns(req.Context(), id, limit)
		})
		if err != nil {
			return err
		}
		if runs == nil {
			runs = []contract.ScheduledRun{}
		}
		shared.SendJSON(w, http.StatusOK, runsListBody{Runs: runs})
		return nil
	}))

	r.Get("/jobs/{id}/runs/{runId}/logs", middleware.HandleError(func(w http.ResponseWriter, req *http.Request) error {
		offset, err := parseOffsetParam(req.URL.Query().Get("offset"))
		if err != nil {
			return err
		}
		id := chi.URLParam(req, "id")
		runID := chi.URLParam(req, "runId")
		page, err := seam.PanelAction(req.Context(), "cron_run_logs", map[string]any{"id": id, "runId": runID, "offset": offset}, func() (contract.CronRunLogsPage, error) {
			return svc.RunLogs(req.Context(), id, runID, offset, DefaultHTTPLogWindowBytes)
		})
		if err != nil {
			return err
		}
		if page.Lines == nil {
			page.Lines = []string{}
		}
		w.Header().Set("Cache-Control", "no-store")
		shared.SendJSON(w, http.StatusOK, page)
		return nil
	}))

	r.Post("/jobs/{id}/runs/{runId}/cancel", middleware.HandleError(func(w http.ResponseWriter, req *http.Request) error {
		id := chi.URLParam(req, "id")
		runID := chi.URLParam(req, "runId")
		run, err := seam.PanelAction(req.Context(), "cron_run_cancel", map[string]any{"id": id, "runId": runID}, func() (contract.ScheduledRun, error) {
			return svc.CancelRun(req.Context(), id, runID)
		})
		if err != nil {
			return err
		}
		shared.SendJSON(w, http.StatusOK, run)
		return nil
	}))

	notFound := func(w http.ResponseWriter, req *http.Request) {
		path := strings.TrimPrefix(req.URL.Path, shared.CronMount)
		if path == "" {
			path = "/"
		}
		shared.SendError(w, http.StatusNotFound, fmt.Sprintf("未知定时任务端点：%s %s", req.Method, path))
	}
	r.NotFound(notFound)
	r.MethodNotAllowed(notFound)

	return r
}

func decodeJobBody(w http.ResponseWriter, req *http.Request, dst *jobRequestBody) error {
	return middleware.DecodeJSONBody(w, req, dst, maxCronJobBodyBytes, middleware.DecodeJSONOptions{
		DisallowUnknownFields: true,
		InvalidFieldsMessage:  "定时任务请求参数无效",
		NonObjectMessage:      "定时任务请求体必须是 JSON 对象",
	})
}

func readOptionalRunRequestID(w http.ResponseWriter, req *http.Request) (string, error) {
	if req.Body == nil {
		return "", nil
	}
	if req.Header.Get("Content-Type") == "" && req.ContentLength <= 0 {
		var probe [1]byte
		n, err := req.Body.Read(probe[:])
		if n == 0 && (err == nil || errors.Is(err, io.EOF)) {
			return "", nil
		}
		if err != nil && !errors.Is(err, io.EOF) {
			return "", err
		}
		req.Body = io.NopCloser(io.MultiReader(bytes.NewReader(probe[:n]), req.Body))
	}
	var body struct {
		RequestID runRequestID `json:"requestId"`
	}
	if err := middleware.DecodeJSONBody(w, req, &body, maxCronJSONBodyBytes, middleware.DecodeJSONOptions{
		DisallowUnknownFields: true,
		InvalidFieldsMessage:  "触发请求参数无效",
		NonObjectMessage:      "触发请求体必须是 JSON 对象",
	}); err != nil {
		return "", err
	}
	return string(body.RequestID), nil
}

func parseLimitParam(raw string) (int, error) {
	trimmed := strings.TrimSpace(raw)
	if trimmed == "" {
		return 20, nil
	}
	val, err := strconv.Atoi(trimmed)
	if err != nil || val <= 0 {
		return 0, shared.InvalidRequest("limit 参数必须是大于 0 的整数")
	}
	if val > MaxRunsPerJob {
		return MaxRunsPerJob, nil
	}
	return val, nil
}

func parseOffsetParam(raw string) (int64, error) {
	trimmed := strings.TrimSpace(raw)
	if trimmed == "" {
		return 0, nil
	}
	val, err := strconv.ParseInt(trimmed, 10, 64)
	if err != nil || val < 0 {
		return 0, shared.InvalidRequest("offset 参数必须是大于等于 0 的整数")
	}
	return val, nil
}
