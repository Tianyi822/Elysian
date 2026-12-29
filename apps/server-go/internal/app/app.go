// Package app 是装配层（go-plan §2）：app.New 逐域挂载与跨域注入 + 跨域 import 守卫
// 测试。本包是唯一允许 import 全部域包的位置。
//
// 完整经手次序（go-plan §3.5，次序即行为）：
//
//	RequestID → StripTailSlash → OperationAudit(logs，仅 /api/*) →
//	RequireSession(auth) → health → auth → platform(memory→dependencies) →
//	firewall → ssh → users → files → terminals → logs → docker →
//	databases → websites → /api 兜底 404（纯文本）→ 非 /api SPA。
//
// OperationAudit 在 RequireSession 之前（401 也落审计），RequireSession 挡全部片
// （豁免恰好四条：/api/health 与 auth 三端点，以 StripTailSlash 剥层前的原始路径剥
// 单个尾斜杠后精确匹配——双尾斜杠形不在豁免清单，无会话必 401）。挂载次序
// 对齐 TS app.ts:153-216 的同一次序。
package app

import (
	"context"
	"crypto/sha256"
	"elysian/server/internal/agent/hostexec"
	toolhost "elysian/server/internal/agent/tools/hostexec"
	"encoding/json"
	"errors"
	"fmt"
	"net/http"
	"path"
	"path/filepath"
	"runtime/debug"
	"strings"
	"time"

	execconfig "elysian/server/internal/agent/execution/config"
	"elysian/server/internal/agent/harness"
	"elysian/server/internal/agent/harness/sessionstore/sqlite"
	"elysian/server/internal/agent/harness/toolbridge"
	"elysian/server/internal/agent/kardia"
	"elysian/server/internal/agent/recovery"
	"elysian/server/internal/agent/tools"
	toolcron "elysian/server/internal/agent/tools/cron"
	tooldatabase "elysian/server/internal/agent/tools/database"
	tooldocker "elysian/server/internal/agent/tools/docker"
	toolfiles "elysian/server/internal/agent/tools/files"
	toolfirewall "elysian/server/internal/agent/tools/firewall"
	toollogs "elysian/server/internal/agent/tools/logs"
	toolpanel "elysian/server/internal/agent/tools/panel"
	toolplatform "elysian/server/internal/agent/tools/platform"
	toolsecurity "elysian/server/internal/agent/tools/security"
	toolwebfetch "elysian/server/internal/agent/tools/webfetch"
	toolwebsites "elysian/server/internal/agent/tools/websites"
	"elysian/server/internal/agent/webfetch"
	"elysian/server/internal/applog"
	"elysian/server/internal/auth"
	"elysian/server/internal/config"
	"elysian/server/internal/contract"
	"elysian/server/internal/cron"
	"elysian/server/internal/database"
	"elysian/server/internal/docker"
	"elysian/server/internal/files"
	"elysian/server/internal/firewall"
	"elysian/server/internal/logs"
	"elysian/server/internal/metrics"
	"elysian/server/internal/middleware"
	"elysian/server/internal/panel"
	"elysian/server/internal/paths"
	"elysian/server/internal/platform"
	"elysian/server/internal/seam"
	"elysian/server/internal/security"
	"elysian/server/internal/shared"
	"elysian/server/internal/terminals"
	"elysian/server/internal/websites"
	"elysian/server/web"

	"github.com/go-chi/chi/v5"
)

// New 装配完整 HTTP Runtime，调用方退出时必须调用 Close 回收后台任务资源。
//
// 签名在集成期带 logs 显式注入，与冻结形状的偏差及理由：main 启动序列的
// 「首启凭据运行日志」与「服务已启动」两条 lifecycle 日志必须与审计中间件、
// 各域写进同一个日志服务实例（TS 侧 index.ts 即把 logs.service 传进 createApp）；
// 若装配层自开一份，同库双连接、启动日志与运行日志分家。nil 时装配层按缺省路径
// 自行打开并关闭；非 nil 的注入实例仍由调用方管理。
func New(cfg *config.Config, appLogs seam.Logs) (*Runtime, error) {
	return NewWithTerminal(cfg, appLogs, nil)
}
func NewWithTerminal(cfg *config.Config, appLogs seam.Logs, terminal *hostexec.Service) (*Runtime, error) {
	return assemble(cfg, appLogs, terminal, auth.Deps{
		// 生产恒开启鉴权；dev 固定账号与 Cookie Secure 由 env 快照注入。
		Enabled:      true,
		DevAccount:   cfg.AuthDev,
		CookieSecure: cfg.CookieSecure,
	})
}

// terminalAvailableOverride 装配测试注入点：非 nil 时终端片的可用性由测试给出
// （生产恒为 cfg.HostOpsAvailable()，本地演示装配借此走到真实终端路由做端到端验证）。
// 先例是 docker 域的 assemblyTransportOverride。
var terminalAvailableOverride func(cfg *config.Config) bool

// newAssembly 实际装配：authDeps 由调用方给全（生产给 Enabled/DevAccount/
// CookieSecure，测试可注 Enabled=false 或内存 store）。共享实例在装配期创建一次：
// 会话撤销表穿 auth 片（触发端）与 terminals 片（登记端），会话 store 穿
// RequireSession 与 auth 片——漏穿只有静默缺断连/滑动丢失，没有测试会红。
func newAssembly(cfg *config.Config, appLogs seam.Logs, authDeps auth.Deps, factories ...harnessFactory) (_ *Runtime, resultErr error) {
	return assemble(cfg, appLogs, nil, authDeps, factories...)
}
func assemble(cfg *config.Config, appLogs seam.Logs, terminal *hostexec.Service, authDeps auth.Deps, factories ...harnessFactory) (_ *Runtime, resultErr error) {
	if cfg.Mode() != config.ModeLocalDemo {
		if err := cfg.LoadAgentRuntime(paths.Default.AgentRuntime); err != nil {
			return nil, err
		}
	}
	var ownedLogs *logs.Service
	if appLogs == nil {
		// 生产便利路径：按缺省路径打开（打开失败内部降级为不可用实现，不返回错误）。
		ownedLogs = logs.OpenService(paths.Default.LogsSqlite, nil)
		appLogs = ownedLogs
		defer func() {
			if resultErr != nil {
				if err := ownedLogs.Close(); err != nil {
					applog.Default().Printf("装配失败后关闭日志服务：%v", err)
				}
			}
		}()
	}

	// 会话撤销表：auth 路由触发撤销，聊天流鉴权与 terminals 的 WS 登记 closer，
	// 三处必须共享同一实例（go-plan §3.6，terminals 盘点风险 10）；
	// 测试注入非 nil 时以注入件为准（auth 与 terminals 穿同一注入件）。
	sessionConns := authDeps.SessionConns
	if sessionConns == nil {
		sessionConns = auth.NewSessionConnections()
		authDeps.SessionConns = sessionConns
	}
	// 会话 store：文件版首载后不重读文件，RequireSession 与 auth 片必须共享同一
	// 内存镜像（两个实例各自持镜像会导致滑动过期丢失）；显式构造一次注入两侧，
	// 不依赖 auth 包内的进程级单例。测试注入非 nil 时以注入件为准。
	if authDeps.Sessions == nil {
		authDeps.Sessions = auth.NewFileSessionStore(paths.Default.PanelSessions, authDeps.Now)
	}

	// 终端登记簿：会话归属面板唯一管理员身份，登出／顶替／过期只断接管连接；改密、
	// 改用户名、CLI resetpwd 与凭据不可读由登记簿的每秒代次轮询发现并结束全部会话。
	// kit 三方共享（terminals 路由、docker 域、装配层的 Runtime.Close）。
	terminalRegistry, terminalKit := terminals.NewRegistry(terminals.RegistryDeps{
		Epoch:        auth.CurrentPwdEpoch(authDeps),
		HostMax:      terminals.TERMINAL_MAX_SESSIONS,
		ContainerMax: docker.ExecMaxSessions,
		Logs:         appLogs,
	})

	// 终端片可用性：生产恒取 cfg.HostOpsAvailable()；装配测试注入点可放行本地演示
	// 装配走到真实终端路由（规格 10.2 的端到端用例）。其余容器门禁域不受影响。
	terminalAvailable := cfg.HostOpsAvailable()
	if terminalAvailableOverride != nil {
		terminalAvailable = terminalAvailableOverride(cfg)
	}

	agentAuthorize := func(ctx context.Context) error { return tools.ConsumeBackend(ctx, tools.DispatchID(ctx)) }

	// 防火墙片：可用性统一取 cfg.HostOpsAvailable()；端口自动开放接缝与防火墙片
	// 同源（防火墙不可用时恒 skipped，行为与装配层注入 NoopPortOpener 一致）。
	// 先提供写入接缝，再将 Docker 的实时绑定查询注入防火墙。
	var dockerEngine seam.DockerTransport
	firewallDeps := firewall.Deps{
		AgentAuthorize: agentAuthorize,
		PublishedPorts: func(ctx context.Context) ([]contract.DockerPublishedPort, error) {
			return docker.ReadPublishedPorts(ctx, dockerEngine)
		},
		Available: cfg.HostOpsAvailable(),
		Ports:     cfg.PanelPorts(),
		Mode:      cfg.Mode(),
		DBPath:    paths.Default.FirewallSqlite,
	}
	// 宿主容量读取器：docker 与 database 两个域在创建容器前共用同一份读数与判定口径。
	capacity := platform.NewHostCapacity()
	portOpener := firewall.NewPortOpener(firewallDeps)
	containerFirewall := firewall.NewContainerFirewall(firewallDeps, filepath.Join(paths.DataDir, "docker-firewall-ownership.json"),
		func(ctx context.Context, withBindings bool) (map[string]bool, []contract.DockerPublishedPort, error) {
			return docker.ReadContainerFirewallInventory(ctx, dockerEngine, withBindings)
		})

	// 容器管理片在依赖它的域（database/websites）之前装配：可用性与引擎事实由它分发。
	stack, err := docker.Assemble(docker.Deps{
		AgentAuthorize:       agentAuthorize,
		ReservedPorts:        []int{22, cfg.PanelPorts().FrontendPort, cfg.PanelPorts().BackendPort},
		Mode:                 cfg.Mode(),
		SocketPath:           cfg.DockerSocket,
		MountRoot:            cfg.MountRoot,
		Logs:                 appLogs,
		Kit:                  terminalKit,
		SessionConns:         sessionConns,
		PortOpener:           portOpener,
		ContainerFirewall:    containerFirewall,
		AgentCredentialsPath: filepath.Join(paths.ConfigDir, "agent-service-containers.json"),
		HostCapacity:         capacity,
	})
	if err != nil {
		return nil, fmt.Errorf("装配容器管理片失败：%w", err)
	}
	dockerEngine = stack.Engine
	firewallRouter, firewallAgent, err := firewall.AssembleAgent(firewallDeps)
	if err != nil {
		return nil, fmt.Errorf("防火墙入口恢复失败：%w", err)
	}

	securityDeps := security.Deps{Available: cfg.HostOpsAvailable(), Mode: cfg.Mode(), SshPorts: firewall.NewSshPortOpener(firewallDeps), AgentAuthorize: agentAuthorize}
	securityDeps.AgentFacade = security.NewAgentFacade(securityDeps)
	platformDeps := platform.Deps{
		AgentAuthorize: agentAuthorize,
		Transports:     docker.NewTransportFactory(),
		CaddyAdmins:    websites.NewCaddyAdminFactory(),
		DockerSocket:   cfg.DockerSocket,
		CaddySocket:    cfg.CaddySocket,
	}
	platformDeps.AgentFacade = platform.NewAgentFacade(platformDeps)
	platformRouter := platform.NewRouter(platformDeps)

	panelStore := panel.Store{Root: paths.ElysianHome, Inspector: sqlite.Inspector{}}
	panelManager := panel.Manager{Store: panelStore, Host: panel.SystemHost{Store: panelStore, DockerSocket: cfg.DockerSocket, AgentRecovery: recovery.Maintenance{}}, Source: panel.DefaultSource(), Ports: cfg.PanelPorts(), Enabled: cfg.BareMetal}
	websiteDeps := websites.Deps{EngineAvailable: stack.Ready, Engine: stack.Engine, Views: stack.Views, SelfID: stack.SelfID, PortOpener: portOpener, Logs: appLogs, Cfg: cfg, AgentAuthorize: agentAuthorize}
	websiteDeps.AgentFacade = websites.NewAgentFacade(websiteDeps)
	cronStack, err := cron.Assemble(cron.Deps{
		Available:      cfg.HostOpsAvailable(),
		DBPath:         paths.Default.CronSqlite,
		LogsDir:        paths.Default.CronLogsDir,
		Accounts:       security.NewSystemAccounts(),
		GroupIDs:       security.SystemGroupIDs,
		Logs:           appLogs,
		AgentAuthorize: agentAuthorize,
	})
	if err != nil {
		return nil, fmt.Errorf("装配定时任务片失败：%w", err)
	}
	defer func() {
		if resultErr != nil && cronStack.Close != nil {
			if closeErr := cronStack.Close(context.Background()); closeErr != nil {
				applog.Default().Printf("装配失败后关闭定时任务服务：%v", closeErr)
			}
		}
	}()
	plugins := []*kardia.Plugin{toolplatform.Plugin(toolplatform.Deps{Facade: platformDeps.AgentFacade}, toolplatform.Config{})}
	plugins = append(plugins, toolpanel.Plugin(toolpanel.Deps{Manager: panelManager, Authorize: agentAuthorize}, toolpanel.Config{}))
	plugins = append(plugins, toolwebfetch.Plugin(toolwebfetch.Deps{Fetcher: webfetch.New(webfetch.Options{}), Authorize: agentAuthorize}))
	if securityDeps.AgentFacade.Available() {
		plugins = append(plugins, toolsecurity.Plugin(toolsecurity.Deps{Facade: securityDeps.AgentFacade}, toolsecurity.Config{}))
	}
	if firewallAgent.Available() {
		plugins = append(plugins, toolfirewall.Plugin(toolfirewall.Deps{Facade: firewallAgent}, toolfirewall.Config{}))
	}
	logsAgent := logs.NewAgentFacade(appLogs, agentAuthorize)
	if logsAgent.Available() {
		plugins = append(plugins, toollogs.Plugin(toollogs.Deps{Facade: logsAgent}, toollogs.Config{}))
	}
	databaseDeps := database.Deps{EngineAvailable: stack.Ready, SqliteAvailable: cfg.HostOpsAvailable(), Engine: stack.Engine, Views: stack.Views, SelfID: stack.SelfID, PortOpener: portOpener,
		AgentAuthorize: agentAuthorize, HostCapacity: capacity}
	databaseDeps.AgentFacade = database.NewAgentFacade(databaseDeps)
	if stack.Agent != nil {
		stack.Agent.SetDatabaseContainers(databaseDeps.AgentFacade.ContainerBridge(tools.Revalidate))
		stack.Agent.SetDatabaseMutationLease(databaseDeps.AgentFacade.BeginContainerMutation)
		stack.Agent.SetWebDatabaseContainers(databaseDeps.AgentFacade)
		databaseDeps.AgentFacade.SetContainerOperationGuard(stack.Agent.CheckContainerMutation)
		if websiteDeps.AgentFacade != nil {
			stack.Agent.SetWebsiteContainers(websiteDeps.AgentFacade.WebsiteContainerBridge(tools.Revalidate))
		}
	}
	if databaseDeps.AgentFacade.Available() {
		plugins = append(plugins, tooldatabase.Plugin(tooldatabase.Deps{Facade: databaseDeps.AgentFacade}, tooldatabase.Config{}))
	}
	filesDeps := files.Deps{Available: cfg.HostOpsAvailable(), Accounts: security.NewSystemAccounts()}
	var filesAgent *files.AgentFacade
	filesAgent, filesAgentErr := files.NewAgentFacade(filesDeps, files.AgentOptions{Authorize: agentAuthorize, Roots: configuredAgentFileRoots(cfg), ResolveRoot: func(ctx context.Context, root string, write bool) (files.AgentRootAuthorization, error) {
		operation, ok := tools.Payload(ctx).(harness.Operation)
		if !ok {
			return files.AgentRootAuthorization{}, errors.New("文件操作缺少已确认派发授权")
		}
		if operation.Access == nil {
			return filesAgent.ConfiguredRoot(root, write)
		}
		if operation.FileRoot == nil || operation.Authorization == nil {
			return files.AgentRootAuthorization{}, errors.New("业务目录尚未授权")
		}
		identity := operation.FileRoot
		return files.AgentRootAuthorization{Path: identity.Path, Writable: identity.Writable, Device: identity.Device, Inode: identity.Inode}, nil
	}})
	if filesAgentErr != nil {
		appLogs.Runtime("error", "server.agent", "Agent 文件范围不可用")
	}
	filesDeps.AgentFacade = filesAgent
	if filesAgent.Available() {
		plugins = append(plugins, toolfiles.Plugin(toolfiles.Deps{Facade: filesAgent}, toolfiles.Config{}))
	}
	if stack.Views != nil {
		plugins = append(plugins, tooldocker.Plugin(tooldocker.Deps{Views: stack.Views, Agent: stack.Agent}, tooldocker.Config{ListLookahead: true}))
	}
	if websiteDeps.AgentFacade != nil {
		plugins = append(plugins, toolwebsites.Plugin(toolwebsites.Deps{Facade: websiteDeps.AgentFacade}, toolwebsites.Config{}))
	}
	var prepareCronPlan func(context.Context, string, []byte) (*contract.CronPlan, error)
	if cronStack.Agent.Available() {
		prepareCronPlan = cronStack.Agent.PreparePlan
		plugins = append(plugins, toolcron.Plugin(toolcron.Deps{
			Facade: cronStack.Agent,
			ExpectedPlan: func(ctx context.Context) *contract.CronPlan {
				op, _ := tools.Payload(ctx).(harness.Operation)
				return op.CronPlan
			},
		}, toolcron.Config{}))
	}
	if terminal != nil {
		plugins = append(plugins, toolhost.Plugin(terminal, func(ctx context.Context) (*hostexec.Plan, *hostexec.Approval) {
			op, _ := tools.Payload(ctx).(harness.Operation)
			return op.HostPlan, op.Human
		}))
	}
	bridge, err := toolbridge.NewWithPlugins(stack.Views, plugins...)
	if err != nil {
		return nil, err
	}
	authority := tools.NewAuthority()
	if err := bridge.SetAuthority(authority); err != nil {
		return nil, errors.Join(err, bridge.Close(context.Background()))
	}
	factory := harnessFactory(func(config *config.Config, views seam.DockerViews) (http.Handler, func(context.Context) error, error) {
		legacy := database.LegacyTaskLedger{StateDir: paths.StateDir}
		inspect := agentTaskInspector(websiteDeps.AgentFacade, stack.Agent, legacy, databaseDeps.AgentFacade)
		var describeTarget func(context.Context, string) (harness.ApprovalTarget, error)
		var describeRecreate func(context.Context, string, string) []string
		if stack.Agent != nil {
			describeRecreate = func(ctx context.Context, runID, arguments string) []string {
				if ctx.Err() != nil {
					return nil
				}
				var input docker.RecreateInput
				if json.Unmarshal([]byte(arguments), &input) != nil {
					return nil
				}
				preview, ok := stack.Agent.RecreatePreviewForApproval(input, "agent:"+runID)
				if !ok {
					return []string{"重建预览已失效，请重新预览"}
				}
				notes := []string{"沿用原启动命令。原容器保留为停用恢复副本"}
				if preview.Running {
					notes = append(notes, "切换期间服务短暂停止")
				}
				if preview.HealthWaitSeconds > 0 {
					notes = append(notes, fmt.Sprintf("新容器健康核验最多等待 %d 秒", preview.HealthWaitSeconds))
				}
				for _, target := range preview.RetainedMountTargets {
					notes = append(notes, "沿用挂载 · "+target)
				}
				for _, change := range preview.Changes {
					line := change.Field
					if change.Before != "" {
						line += " · 原值 " + change.Before
					}
					if change.After != "" {
						line += " · 目标 " + change.After
					}
					notes = append(notes, line)
				}
				return notes
			}
			describeTarget = func(ctx context.Context, id string) (harness.ApprovalTarget, error) {
				target, err := stack.Agent.DescribeContainer(ctx, id)
				return harness.ApprovalTarget{Kind: "docker-container", Key: id, Label: target.Name, Notes: target.Notes}, err
			}
		}
		return assembleProductionHarness(config, views, harnessAssemblyOptions{
			Terminal: terminal,
			Approver: func(ctx context.Context) *hostexec.Approval {
				session, ok := auth.VerifiedSession(ctx)
				if !ok || session.Client == auth.SessionClientCLI || session.ID == "" || session.PwdEpoch == "none" {
					return nil
				}
				return &hostexec.Approval{User: session.Username, Session: fmt.Sprintf("%x", sha256.Sum256([]byte(session.ID))), Epoch: session.PwdEpoch}
			},
			ApprovalActive: func(a hostexec.Approval) bool {
				epoch, err := auth.CurrentPwdEpoch(authDeps)()
				if err != nil || a.Epoch != epoch {
					return false
				}
				sessions, err := authDeps.Sessions.List()
				if err != nil {
					return false
				}
				for _, session := range sessions {
					if session.PwdEpoch == a.Epoch && session.Username == a.User && fmt.Sprintf("%x", sha256.Sum256([]byte(session.ID))) == a.Session {
						return true
					}
				}
				return false
			},
			DescribeTarget:   describeTarget,
			DescribeRecreate: describeRecreate,
			Paths:            paths.Default, Home: paths.ElysianHome, Bridge: bridge, Authority: authority,
			CancelTask:  agentTaskCanceller(websiteDeps.AgentFacade, stack.Agent, legacy, databaseDeps.AgentFacade),
			InspectTask: inspect, VerifyTask: agentTaskVerifier(stack.Agent, databaseDeps.AgentFacade),
			LookupTask:      agentTaskLookup(websiteDeps.AgentFacade, stack.Agent, legacy, databaseDeps.AgentFacade),
			ReconcileTask:   agentTaskReconciler(inspect, stack.Agent, databaseDeps.AgentFacade),
			PrepareCronPlan: prepareCronPlan,
		})
	})
	if len(factories) > 0 && factories[0] != nil {
		factory = factories[0]
	}
	agentRouter, closeAgent, agentErr := factory(cfg, stack.Views)
	if agentErr != nil {
		appLogs.Runtime("error", "server.agent", "Agent 任务运行服务不可用："+agentErr.Error())
		agentRouter = harness.UnavailableRouter("Agent 任务存储或工具装配不可用，请查看面板运行日志")
	}
	runtime := &Runtime{
		closeDone:  make(chan struct{}),
		drainFuncs: make([]func(context.Context) error, 0, 5),
		closeFuncs: make([]func(context.Context) error, 0, 10),
	}
	// 阶段 A（DrainConnections）：先以 4004 优雅结束终端会话，再吊销全部会话流、关闭
	// SSE hub 与在途文件传输，让 HTTP Server 快速排空常规请求后再进入阶段 C 关闭 Agent 与 SQLite。
	// 终端会话清理必须排在 sessionConns.RevokeAll 之前，确保接管连接收到 4004 而非 1008。
	runtime.drainFuncs = append(runtime.drainFuncs, func(context.Context) error {
		if err := terminalRegistry.Close("面板正在关闭，终端会话已结束", 3*time.Second); err != nil {
			appLogs.Runtime("error", "server.terminals", "面板关闭时终端会话清理未确认："+err.Error())
		}
		return nil
	})
	runtime.drainFuncs = append(runtime.drainFuncs, func(context.Context) error {
		sessionConns.RevokeAll()
		return nil
	})
	if cronStack.CloseEvents != nil {
		runtime.drainFuncs = append(runtime.drainFuncs, func(context.Context) error {
			cronStack.CloseEvents()
			return nil
		})
	}
	if stack.CloseEventsHub != nil {
		runtime.drainFuncs = append(runtime.drainFuncs, func(context.Context) error {
			stack.CloseEventsHub()
			return nil
		})
	}
	if cfg.BareMetal {
		runtime.closeFuncs = append(runtime.closeFuncs, panelManager.StartCLIRegistration())
	}
	if closeAgent != nil {
		runtime.closeFuncs = append(runtime.closeFuncs, closeAgent)
	}
	runtime.closeFuncs = append(runtime.closeFuncs, bridge.Close)
	if cronStack.Close != nil {
		// 运行时自身对调用者限时。后续日志资源要等定时任务最后一次结算完成。
		runtime.closeFuncs = append(runtime.closeFuncs, func(ctx context.Context) error {
			return cronStack.Close(context.WithoutCancel(ctx))
		})
	}
	if containerFirewall != nil {
		runtime.closeFuncs = append(runtime.closeFuncs, firewall.WatchContainerFirewall(containerFirewall, func(err error) {
			appLogs.Runtime("warn", "server.firewall", "Docker 放行规则清理未确认："+err.Error())
		}))
	}
	if websiteDeps.AgentFacade != nil {
		runtime.closeFuncs = append(runtime.closeFuncs, websiteDeps.AgentFacade.Close)
	}
	if firewallAgent != nil {
		runtime.closeFuncs = append(runtime.closeFuncs, firewallAgent.Close)
	}
	// 运行服务先停（取消在途运行），再收尾各域的后台任务。
	runtime.closeFuncs = append(runtime.closeFuncs, databaseDeps.AgentFacade.Close)
	if stack.Agent != nil {
		runtime.closeFuncs = append(runtime.closeFuncs, stack.Agent.Close)
	}
	var fileTransfers *files.TransferManager
	if cfg.HostOpsAvailable() {
		fileTransfers = files.NewTransferManager(paths.TmpDir+"/files-downloads", security.NewSystemAccounts())
		runtime.drainFuncs = append(runtime.drainFuncs, fileTransfers.Close)
	}
	filesDeps.Transfers = fileTransfers

	// metrics 域（仪表盘真实资源采样）：存储打开失败仅降级（实时事件流照常、
	// 历史恒空），不阻断面板启动；采样失败由服务自身经 Warn 落进程文本日志。
	metricsStore, metricsStoreErr := metrics.OpenStore(paths.Default.MetricsSqlite)
	if metricsStoreErr != nil {
		appLogs.Runtime("error", "server.metrics", "指标库不可用（历史查询恒空，实时读数不受影响）："+metricsStoreErr.Error())
		metricsStore = nil
	}
	metricsService := metrics.NewService(metrics.Deps{
		Store: metricsStore,
		Warn:  func(message string) { applog.Default().Printf("server.metrics: %s", message) },
	})
	runtime.drainFuncs = append(runtime.drainFuncs, func(context.Context) error {
		metricsService.CloseStreams()
		return nil
	})
	runtime.closeFuncs = append(runtime.closeFuncs, metricsService.Close)
	if ownedLogs != nil {
		runtime.closeFuncs = append(runtime.closeFuncs, func(context.Context) error { return ownedLogs.Close() })
	}

	r := chi.NewRouter()
	r.Use(middleware.RequestID)
	r.Use(shared.SecurityHeadersMiddleware)
	r.Use(middleware.StripTailSlash)
	// 失败请求（/api/* 且 ≥400）落进程文本日志 panel.log：面板自身故障时（页面不可用、
	// 端点 404/5xx）运维能在文件系统上直接定位，不依赖面板页面与 journalctl。
	r.Use(applog.FailureLogMiddleware)

	// /api/*：审计先于鉴权（401 也落审计），鉴权先于全部域挂载（401 先于 503/403/404）。
	r.Group(func(api chi.Router) {
		api.Use(logs.OperationAuditMiddleware(appLogs))
		api.Use(panelSessionGuardWithDrain(authDeps, runtime.isDraining))
		api.Use(panelManager.WriteGuard)
		api.Use(panelTools(bridge.Runtime(), authority))
		api.Mount("/api/panel", panelManager.Router())
		api.Mount(agentMount, agentRouter)

		// 存活检查：鉴权豁免清单之首，供容器存活检查。
		api.Get(shared.HealthPath, func(w http.ResponseWriter, r *http.Request) {
			if cfg.BareMetal {
				panelManager.Health(w, r)
				return
			}
			shared.SendJSON(w, http.StatusOK, healthBody{OK: true})
		})

		// 挂载次序对齐 TS app.ts:153-216（次序即行为：越晚挂载越难被路径前缀遮蔽）。
		api.Mount(shared.AuthMount, auth.NewRouter(authDeps))
		api.Mount(shared.PlatformMount, platformRouter)
		api.Mount(shared.FirewallMount, firewallRouter)
		api.Mount(shared.SshMount, security.NewSshRouter(securityDeps))
		api.Mount(shared.UsersMount, security.NewUsersRouter(securityDeps))
		api.Mount(shared.FilesMount, files.NewRouter(filesDeps))
		api.Mount(shared.TerminalMount, terminals.NewRouter(terminals.Deps{
			Available:    terminalAvailable,
			SessionConns: sessionConns,
			Registry:     terminalRegistry,
			Kit:          terminalKit,
		}))
		api.Mount(shared.LogsMount, logs.NewRouter(logs.Deps{Service: appLogs}))
		api.Mount(shared.DockerMount, stack.Router)
		api.Mount(shared.DatabaseMount, database.NewRouter(databaseDeps))
		api.Mount(shared.WebsitesMount, websites.NewRouter(websiteDeps))
		api.Mount(shared.CronMount, cronStack.Router)
		// metrics 域两个根级端点（无共同前缀，不走 Mount）：仪表盘历史查询与事件流。
		metrics.Register(api, metricsService)

		// 全局 /api 404：会话有效而未匹配任何域挂载的请求回纯文本正文（对齐 Hono
		// 缺省 404；正文不承诺逐字、前端不消费）。各域内 404 才是
		// {"error":"未知…端点…"} JSON。
		api.HandleFunc("/api/*", func(w http.ResponseWriter, r *http.Request) {
			http.Error(w, "404 Not Found", http.StatusNotFound)
		})
	})

	// 非 /api 路径：嵌入前端静态资源 + SPA 回落 index.html，禁目录列表（go-plan §8）。
	dist, err := web.Dist()
	if err != nil {
		return nil, fmt.Errorf("加载静态资源清单失败：%w", err)
	}
	r.HandleFunc("/*", spaHandler(dist))

	// 父层兜底：panic 经 recover 落 server.http 运行日志后回固定内部错误文案
	//（TS app.onError 等价物；各片内部错误由片自身映射与审计中间件记录，不到这里）。
	runtime.handler = parentErrorHandler(r, appLogs)
	return runtime, nil
}

func configuredAgentFileRoots(cfg *config.Config) []files.AgentRoot {
	if !cfg.HostOpsAvailable() {
		return nil
	}
	store, err := execconfig.Open(paths.Default.AgentExecution, execconfig.Options{MountRoot: cfg.MountRoot})
	if err != nil {
		return nil
	}
	defer store.Close()
	grants, err := store.ListGrants()
	if err != nil {
		return nil
	}
	byPath := map[string]bool{}
	for _, grant := range grants {
		if !grant.Enabled {
			continue
		}
		for _, directory := range grant.Directories {
			byPath[directory.Path] = byPath[directory.Path] || directory.Access == "rw"
		}
	}
	roots := make([]files.AgentRoot, 0, len(byPath))
	for path, writable := range byPath {
		roots = append(roots, files.AgentRoot{Path: path, Writable: writable})
	}
	return roots
}

// parentErrorHandler 父层错误边界：只有「公共中间件或装配层抛出」的错误（Go 语义
// 是 panic）到得了这里——先记一条 server.http 运行日志（消息格式与 TS app.onError
// 逐字一致），再回固定 500 文案；panic 值的原始文本可能携带内部细节，绝不回显给
// 客户端。
func parentErrorHandler(next http.Handler, appLogs seam.Logs) http.Handler {
	return http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		defer func() {
			rec := recover()
			if rec == nil {
				return
			}
			if rec == http.ErrAbortHandler {
				panic(rec)
			}
			err, ok := rec.(error)
			if !ok {
				err = fmt.Errorf("%v", rec)
			}
			// panic 栈先落进程文本日志（panel.log），SQLite 运行日志只留一行消息。
			applog.Default().PanicStack(debug.Stack())
			if appLogs != nil {
				appLogs.Runtime("error", "server.http",
					fmt.Sprintf("请求处理失败：%s %s — %s", r.Method, r.URL.Path, err.Error()))
			}
			shared.SendError(w, http.StatusInternalServerError, "服务内部错误")
		}()
		next.ServeHTTP(w, r)
	})
}

// healthBody 存活检查响应体；键序即 JSON 输出序。
type healthBody struct {
	OK bool `json:"ok"`
}

// spaHandler 只解析清单内的路径。未命中或打开失败时回落入口文件。
func spaHandler(dist web.Bundle) http.HandlerFunc {
	return func(w http.ResponseWriter, r *http.Request) {
		if r.Method != http.MethodGet && r.Method != http.MethodHead {
			http.Error(w, "404 Not Found", http.StatusNotFound)
			return
		}
		name := strings.TrimPrefix(path.Clean("/"+r.URL.Path), "/")
		if name != "" && serveStatic(dist, w, r, name) {
			return
		}
		if !serveStatic(dist, w, r, "index.html") {
			http.Error(w, "404 Not Found", http.StatusNotFound)
		}
	}
}
