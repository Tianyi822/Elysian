package websites

import (
	"context"
	"crypto/x509"
	"encoding/json"
	"net/http"
	"os"
	"path/filepath"
	"time"

	"github.com/go-chi/chi/v5"

	"elysian/server/internal/config"
	"elysian/server/internal/contract"
	"elysian/server/internal/middleware"
	"elysian/server/internal/paths"
	"elysian/server/internal/seam"
	"elysian/server/internal/shared"
)

/*
 * 网站管理片路由（websitesRoutes.ts 逐字移植）。守卫链对齐 database 片：
 * available 为假整片 503 → sameOriginGuard（跨源写 403）→ 各端点 readJsonBody
 * （415/413/400 三拦）。删除是破坏性动作，必须带确认正文 DELETE_WEBSITE_AND_DATA，
 * 缺确认 400。GET 列表与日志保持只读无副作用。
 *
 * 片内次序：503（可用性）→ 403（同源）→ 415/413/400（读体）→ 端点 → 404 兜底
 * （Hono 缺省纯文本 404——TS 版未注册 notFound，正文不承诺逐字、前端不消费）。
 * 体读取上限分两档：POST / 与 PUT /:id/access 用 256 KiB，其余写端点用缺省 64 KiB。
 */

// unavailableMsg 整片不可用的固定文案（非 Docker 模式与容器闸门不满足同文案）。
const unavailableMsg = "网站管理服务不可用"

// Deps 网站片的依赖注入。前七个字段是 go-plan §3.8 冻结的跨域形状；其余为域内
// 可注入项（测试用；nil/空落生产实现）。
type Deps struct {
	AgentFacade    *AgentFacade
	AgentAuthorize func(context.Context) error
	// EngineAvailable 容器片就绪事实（docker.Stack.Ready）：仅动态服务、构建及 Git 获取依赖它。
	EngineAvailable bool
	// Engine Engine API 传输器（HTTP-over-unix，/v1.41 由传输层拼接）。
	Engine seam.DockerTransport
	// Views 容器片共享视图（镜像/容器列表、挂载根策略、自容器 ID）。
	Views seam.DockerViews
	// SelfID 面板自身容器 ID（空串 = 未识别；删除时自容器保护）。
	SelfID string
	// PortOpener 直连端口的防火墙自动开放（firewall 域实现；nil 恒 skipped）。
	PortOpener seam.PortOpener
	// Logs 日志接缝（本域无 WS/显式记录路径，保留冻结形状；当前不消费）。
	Logs seam.Logs
	// Cfg 运行配置（CaddySocket / MountRoot）；nil 落缺省值。
	Cfg *config.Config

	// ---- 域内可注入项（测试用） ----
	// Registry 网站登记；nil 用文件版 ~/.Elysian/config/websites.json。
	Registry Registry
	// RegistryPath 文件版登记路径覆盖（Registry 为 nil 时生效）。
	RegistryPath string
	// Certificates 证书存储；nil 用文件版 ~/.Elysian/config/website-certificates。
	Certificates CertificateStore
	// CertificatesDir 文件版证书目录覆盖（Certificates 为 nil 时生效）。
	CertificatesDir string
	// TrustedRoots 证书校验受信根；nil 用系统根池。
	TrustedRoots []*x509.Certificate
	// RuntimeCatalog 版本目录服务；nil 用官方抓取 + 文件缓存版。
	RuntimeCatalog catalogSource
	// CatalogCachePath 版本目录持久缓存路径覆盖。
	CatalogCachePath string
	// Caddy Caddy 通道覆盖（缺省按 Cfg.CaddySocket 拨真实 socket）。
	Caddy caddyChannel
	// Docker 引擎操作层覆盖（缺省经 Engine/Views 组装）。
	Docker dockerOps
	// PortBindings 宿主端口绑定视图覆盖（缺省摊平 Views.ListContainers）。
	PortBindings func(ctx context.Context) ([]contract.PortBindingView, error)
	// Now 可控时钟；nil 用 time.Now。
	Now func() time.Time
}

// websiteServiceInterface 路由层的服务视图（生产实现与测试假件共用形状）。
type websiteServiceInterface interface {
	RuntimeCatalog(ctx context.Context) (runtimeCatalogReport, error)
	List(ctx context.Context) (websiteListReport, error)
	Create(ctx context.Context, input createRequest) (mutateResult, error)
	Update(ctx context.Context, id string, input updateRequest) (websiteProject, error)
	SetAccess(ctx context.Context, id string, access accessInput) (mutateResult, error)
	SetRunning(ctx context.Context, id string, running bool) (websiteProject, error)
	Logs(ctx context.Context, id string) ([]string, error)
	Remove(ctx context.Context, id string) error
	ReconcileProxy(ctx context.Context) (websiteProxyStatus, error)
}

// NewRouter 复用装配层创建的网站服务和部署管理器。宿主操作可用时静态站不依赖 Docker。
func NewRouter(deps Deps) chi.Router {
	r := chi.NewRouter()
	if deps.AgentFacade == nil || deps.AgentFacade.service == nil {
		// chi 的 NotFound 不经过 Use 中间件，503 短路须以全捕获路由承载。
		unavailable := middleware.Unavailable(unavailableMsg)
		r.Handle("/", unavailable)
		r.Handle("/*", unavailable)
		return r
	}
	service := deps.AgentFacade.service
	mountService(r, service, service.deployments)
	return r
}

// newProductionService 按真实接线组装编排服务。
func newProductionService(deps Deps) *websiteService {
	caddySocket := CaddyDefaultSocketPath
	mountRoot := "/srv"
	if deps.Cfg != nil {
		if deps.Cfg.CaddySocket != "" {
			caddySocket = deps.Cfg.CaddySocket
		}
		if deps.Cfg.MountRoot != "" {
			mountRoot = deps.Cfg.MountRoot
		}
	}
	now := deps.Now
	if now == nil {
		now = time.Now
	}
	registry := deps.Registry
	if registry == nil {
		registryPath := deps.RegistryPath
		if registryPath == "" {
			registryPath = filepath.Join(paths.ConfigDir, "websites.json")
		}
		registry = NewFileWebsiteRegistry(registryPath)
	}
	certificates := deps.Certificates
	if certificates == nil {
		certificatesDir := deps.CertificatesDir
		if certificatesDir == "" {
			certificatesDir = filepath.Join(paths.ConfigDir, "website-certificates")
		}
		certificates = NewFileWebsiteCertificateStore(certificatesDir)
	}
	caddy := deps.Caddy
	if caddy == nil {
		caddy = caddyChannelAdapter{admin: NewCaddyAdmin(caddySocket), listen: CaddyAdminListen(caddySocket)}
	}
	docker := deps.Docker
	if docker == nil {
		if deps.Views == nil {
			docker = NewWebsiteDocker(deps.Engine, nil)
		} else {
			docker = NewWebsiteDocker(deps.Engine, deps.Views.ListImages)
		}
	}
	portBindings := deps.PortBindings
	if portBindings == nil {
		portBindings = func(ctx context.Context) ([]contract.PortBindingView, error) {
			if deps.Views == nil {
				return nil, errDockerUnavailable
			}
			containers, err := deps.Views.ListContainers(ctx)
			if err != nil {
				return nil, err
			}
			bindings := make([]contract.PortBindingView, 0, len(containers))
			for _, container := range containers {
				bindings = append(bindings, container.Ports...)
			}
			return bindings, nil
		}
	}
	opener := deps.PortOpener
	if opener == nil {
		opener = seam.NoopPortOpener()
	}
	catalog := deps.RuntimeCatalog
	if catalog == nil {
		cachePath := deps.CatalogCachePath
		if cachePath == "" {
			cachePath = paths.Default.WebsiteRuntimeCatalog
		}
		catalog = NewRuntimeCatalogService(func(ctx context.Context) (runtimeCatalog, error) {
			return FetchWebsiteRuntimeCatalog(ctx, nil, now().UTC().Format("2006-01-02"))
		}, now, NewFileRuntimeCatalogCache(cachePath), catalogCacheTTL)
	}
	reserved := panelReservedPorts
	if deps.Views != nil {
		reserved = deps.Views.Policy().ReservedPorts
	} else if deps.Cfg != nil {
		p := deps.Cfg.PanelPorts()
		reserved = []int{22, p.FrontendPort, p.BackendPort}
	}
	service := NewWebsiteService(serviceDeps{
		probeHost: os.Getenv("ELYSIAN_CADDY_PROBE_HOST"), dockerDisabled: !deps.EngineAvailable || deps.Views == nil,
		registry:         registry,
		docker:           docker,
		caddy:            caddy,
		certificates:     certificates,
		trustedRoots:     deps.TrustedRoots,
		mountRoot:        mountRoot,
		reservedPorts:    reserved,
		runtimeCatalog:   catalog,
		listPortBindings: portBindings,
		selfContainerID:  deps.SelfID,
		openFirewallPort: func(ctx context.Context, port int, note string) contract.FirewallPortSync {
			return opener.EnsurePortRule(ctx, port, note)
		},
	})
	service.deployments = productionDeploymentManager(service, deploymentEngine{transport: deps.Engine})
	service.startCaddyMonitor()
	return service
}

// caddyChannelAdapter seam.CaddyAdmin + adminListen 的服务视图适配。
type caddyChannelAdapter struct {
	admin  seam.CaddyAdmin
	listen string
}

func (a caddyChannelAdapter) AdminListen() string { return a.listen }

func (a caddyChannelAdapter) CurrentConfig(ctx context.Context) (json.RawMessage, *seam.CaddyChannelError) {
	return a.admin.CurrentConfig(ctx)
}

func (a caddyChannelAdapter) Load(ctx context.Context, config []byte) *seam.CaddyChannelError {
	return a.admin.Load(ctx, config)
}

// mountService 可用态的端点注册（同源守卫 → 错误映射 → 九个端点 → 404 兜底）。
func mountService(r chi.Router, service websiteServiceInterface, deployments *deploymentManager) {
	r.Use(middleware.SameOriginGuard())
	r.Use(middleware.EndpointErrorHandler)
	if deployments != nil {
		mountDeploymentRoutes(r, deployments)
		r.Get("/{id}/access-logs", deployments.service.serveAccessLogs)
	}

	r.Get("/", func(w http.ResponseWriter, req *http.Request) {
		report, err := seam.PanelRead(req.Context(), "website_list", func() (websiteListReport, error) { return service.List(req.Context()) })
		if err != nil {
			middleware.WriteError(w, err)
			return
		}
		shared.SendJSON(w, http.StatusOK, report)
	})
	r.Get("/runtimes", func(w http.ResponseWriter, req *http.Request) {
		report, err := seam.PanelRead(req.Context(), "website_runtimes", func() (runtimeCatalogReport, error) { return service.RuntimeCatalog(req.Context()) })
		if err != nil {
			middleware.WriteError(w, err)
			return
		}
		w.Header().Set("Cache-Control", "no-store")
		shared.SendJSON(w, http.StatusOK, report)
	})
	r.Post("/", func(w http.ResponseWriter, req *http.Request) {
		body, err := middleware.ReadJSONBody(w, req, 256*1024)
		if err != nil {
			middleware.WriteError(w, err)
			return
		}
		input, err := validateWebsiteCreateRequest(body)
		if err != nil {
			middleware.WriteError(w, err)
			return
		}
		result, err := service.Create(req.Context(), input)
		if err != nil {
			middleware.WriteError(w, err)
			return
		}
		shared.SendJSON(w, http.StatusCreated, result)
	})
	r.Put("/{id}", func(w http.ResponseWriter, req *http.Request) {
		body, err := middleware.ReadJSONBody(w, req, 0)
		if err != nil {
			middleware.WriteError(w, err)
			return
		}
		input, err := validateWebsiteUpdateRequest(body)
		if err != nil {
			middleware.WriteError(w, err)
			return
		}
		project, err := service.Update(req.Context(), chi.URLParam(req, "id"), input)
		if err != nil {
			middleware.WriteError(w, err)
			return
		}
		shared.SendJSON(w, http.StatusOK, project)
	})
	r.Put("/{id}/access", func(w http.ResponseWriter, req *http.Request) {
		body, err := middleware.ReadJSONBody(w, req, 256*1024)
		if err != nil {
			middleware.WriteError(w, err)
			return
		}
		input, err := validateWebsiteAccessRequest(body)
		if err != nil {
			middleware.WriteError(w, err)
			return
		}
		id := chi.URLParam(req, "id")
		result, err := seam.PanelAction(req.Context(), "website_access_set", map[string]any{"id": id, "access": input}, func() (mutateResult, error) { return service.SetAccess(req.Context(), id, input) })
		if err != nil {
			middleware.WriteError(w, err)
			return
		}
		shared.SendJSON(w, http.StatusOK, result)
	})
	r.Post("/{id}/running", func(w http.ResponseWriter, req *http.Request) {
		body, err := middleware.ReadJSONBody(w, req, 0)
		if err != nil {
			middleware.WriteError(w, err)
			return
		}
		running, ok := object(body)["running"].(bool)
		if !ok {
			middleware.WriteError(w, shared.InvalidRequest("启停状态须为布尔值"))
			return
		}
		id := chi.URLParam(req, "id")
		action := "website_stop"
		if running {
			action = "website_start"
		}
		project, err := seam.PanelAction(req.Context(), action, map[string]any{"id": id}, func() (websiteProject, error) { return service.SetRunning(req.Context(), id, running) })
		if err != nil {
			middleware.WriteError(w, err)
			return
		}
		shared.SendJSON(w, http.StatusOK, project)
	})
	r.Get("/{id}/logs", func(w http.ResponseWriter, req *http.Request) {
		id := chi.URLParam(req, "id")
		lines, err := seam.PanelAction(req.Context(), "website_logs", map[string]any{"id": id}, func() ([]string, error) { return service.Logs(req.Context(), id) })
		if err != nil {
			middleware.WriteError(w, err)
			return
		}
		w.Header().Set("Cache-Control", "no-store")
		w.Header().Set("Pragma", "no-cache")
		shared.SendJSON(w, http.StatusOK, logsBody{Logs: lines})
	})
	r.Post("/proxy/reconcile", func(w http.ResponseWriter, req *http.Request) {
		proxy, err := service.ReconcileProxy(req.Context())
		if err != nil {
			middleware.WriteError(w, err)
			return
		}
		shared.SendJSON(w, http.StatusOK, reconcileBody{
			Proxy:   proxy,
			Applied: proxy.State == ProxyStateActive && proxy.Detail == nil,
		})
	})
	r.Delete("/{id}", func(w http.ResponseWriter, req *http.Request) {
		body, err := middleware.ReadJSONBody(w, req, 0)
		if err != nil {
			middleware.WriteError(w, err)
			return
		}
		if text, _ := object(body)["confirm"].(string); text != "DELETE_WEBSITE_AND_DATA" {
			middleware.WriteError(w, shared.InvalidRequest("必须确认删除站点及数据"))
			return
		}
		id := chi.URLParam(req, "id")
		_, err = seam.PanelAction(req.Context(), "website_remove", map[string]any{"id": id}, func() (map[string]bool, error) { return nil, service.Remove(req.Context(), id) })
		if err != nil {
			middleware.WriteError(w, err)
			return
		}
		shared.SendJSON(w, http.StatusOK, okBody{OK: true})
	})

	attachFallback(r)
}

// attachFallback 404 兜底：TS 版 websitesRoutes 未注册 notFound，未知路径与方法
// 回落 Hono 缺省纯文本 404（正文不承诺逐字、前端不消费）。
func attachFallback(r chi.Router) {
	fallback := func(w http.ResponseWriter, req *http.Request) {
		http.Error(w, "404 Not Found", http.StatusNotFound)
	}
	r.NotFound(fallback)
	r.MethodNotAllowed(fallback)
}

// logsBody / reconcileBody / okBody 响应形状（键序即输出序）。
type logsBody struct {
	Logs []string `json:"logs"`
}

type reconcileBody struct {
	Proxy   websiteProxyStatus `json:"proxy"`
	Applied bool               `json:"applied"`
}

type okBody struct {
	OK bool `json:"ok"`
}
