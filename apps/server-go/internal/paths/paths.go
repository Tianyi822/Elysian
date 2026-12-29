// Package paths 是 ~/.Elysian 路径表的唯一出口（go-plan §3.2），与
// apps/server/src/shared/elysianPaths.ts 逐条同名等价。
//
// 以 os.UserHomeDir() 解析 home（TS os.homedir() 等价物）；容器内 /root/.Elysian →
// /var/lib/elysian 的符号链接由 compose 启动命令建立，代码不感知链接，一律经
// UserHomeDir 走真实路径。
//
// 面板自管数据统一放部署机器的 ~/.Elysian 下、按类别分目录：data/（metrics.sqlite、
// firewall.sqlite、cron.sqlite、harness.sqlite）、logs/（sshd.log、cron/）、state/（启停与密码重置时间戳）、backups/
// （写系统文件前的应用侧备份）、tmp/（密钥生成工作区、cron/ 临时脚本）、config/（面板凭据、单点登录
// 回跳白名单、数据库与网站登记）。系统自身文件（/etc/ufw、/etc/ssh/sshd_config、
// authorized_keys）不属于面板数据，路径常量定义在各域内。MetricsSqlite 仅保留路径常量
// （服务端无 metrics 域）。
package paths

import (
	"fmt"
	"os"
	"path/filepath"
)

// HarnessSQLiteFilename 由生产路径表及其只读检查器共用。
const HarnessSQLiteFilename = "harness.sqlite"

var (
	resolvedHome, homeErr = resolveHome()
	// ElysianHome 面板自管数据根：~/.Elysian。$HOME 未定义时保持空串，由入口在需要时经 RequireHome 报错。
	ElysianHome = joinIfHome(resolvedHome, ".Elysian")
	// DataDir 数据库：metrics 指标库、防火墙规则时间账本、定时任务与 Agent 任务事实库。
	DataDir = joinIfHome(ElysianHome, "data")
	// LogsDir 日志：面板托管的 sshd 定向日志。
	LogsDir = joinIfHome(ElysianHome, "logs")
	// platformLogsDir 平台日志根：面板自己写、自己管的运行日志与操作日志（不含 sshd.log）。
	platformLogsDir = joinIfHome(LogsDir, "platform")
	// StateDir 状态：面板自己记录的事实时间戳（启停、密码重置）。
	StateDir = joinIfHome(ElysianHome, "state")
	// BackupsDir 备份：写系统文件前的应用侧备份（如 before.rules）。
	BackupsDir = joinIfHome(ElysianHome, "backups")
	// TmpDir 临时：密钥生成等工作区，即生即灭。
	TmpDir = joinIfHome(ElysianHome, "tmp")
	// ConfigDir 配置：面板自管的配置文件（凭据、数据库与网站登记）。
	ConfigDir = joinIfHome(ElysianHome, "config")
	// agentConfigDir Agent 独立配置目录。
	agentConfigDir = joinIfHome(ConfigDir, "agent")
)

// ElysianPaths ~/.Elysian 下的具体文件路径表（TS 侧 ELYSIAN_PATHS 的等价物）。
type ElysianPaths struct {
	// MetricsSqlite metrics 指标库路径（仅保留常量，服务端无 metrics 域）。
	MetricsSqlite string
	// FirewallSqlite 防火墙规则时间账本。
	FirewallSqlite string
	// LogsSqlite 面板日志库（运行/操作/登录三表）。
	LogsSqlite string
	// CronSqlite 定时任务定义、执行历史与触发去重库。
	CronSqlite string
	// HarnessSqlite Agent 任务、运行、工具调用与事件事实库。
	HarnessSqlite string
	// AgentModels 模型配置与仅父进程读取的凭据。
	AgentModels     string
	AgentSkills     string
	AgentMCPServers string
	AgentExecution  string
	AgentRuntime    string
	SkillPackages   string
	AgentWorkspaces string
	// SshdLog 面板托管的 sshd 定向日志。
	SshdLog string
	// PanelPasswordAudit 改密安全审计 JSONL（auth 域 HTTP 与 CLI 两条改密线追加，0600，
	// 保留 30 天/1 MiB）：执行主体、来源与结果，不含密码内容。
	PanelPasswordAudit string
	// PlatformLogsDir 平台日志根。
	PlatformLogsDir string
	// CronLogsDir 定时任务执行输出日志目录。
	CronLogsDir string
	// SshChangedAt SSH 配置最近变更时间戳。
	SshChangedAt string
	// SshRootPasswordResetAt root 密码最近重置时间戳。
	SshRootPasswordResetAt string
	// PanelCredentials 面板登录凭据（单用户 admin，scrypt 哈希，0600）。
	PanelCredentials string
	// SsoReturnOrigins 单点登录的回跳白名单（用户手写、面板只读；缺失即不开放跳转）。
	SsoReturnOrigins string
	// PanelSessions 面板会话文件（服务端权威，0600）：重启不掉线、改密即全失效的载体。
	PanelSessions string
	// WebsiteRuntimeCatalog 网站运行时目录缓存。
	WebsiteRuntimeCatalog string
	// KeygenWorkspace 密钥生成工作区。
	KeygenWorkspace string
	// CronTmpDir 定时任务临时脚本工作区。
	CronTmpDir string
}

// Default 按当前用户 home 计算的路径表；进程内共享同一份。
var Default = buildPaths()

func buildPaths() ElysianPaths {
	if ElysianHome == "" {
		return ElysianPaths{}
	}
	return ElysianPaths{
		MetricsSqlite:          filepath.Join(DataDir, "metrics.sqlite"),
		FirewallSqlite:         filepath.Join(DataDir, "firewall.sqlite"),
		LogsSqlite:             filepath.Join(DataDir, "logs.sqlite"),
		CronSqlite:             filepath.Join(DataDir, "cron.sqlite"),
		HarnessSqlite:          filepath.Join(DataDir, HarnessSQLiteFilename),
		AgentModels:            filepath.Join(agentConfigDir, "models.json"),
		AgentSkills:            filepath.Join(agentConfigDir, "skills.json"),
		AgentMCPServers:        filepath.Join(agentConfigDir, "mcp-servers.json"),
		AgentExecution:         filepath.Join(agentConfigDir, "execution.json"),
		AgentRuntime:           filepath.Join(agentConfigDir, "runtime.json"),
		SkillPackages:          filepath.Join(DataDir, "skills"),
		AgentWorkspaces:        filepath.Join(DataDir, "agent-workspaces"),
		SshdLog:                filepath.Join(LogsDir, "sshd.log"),
		PanelPasswordAudit:     filepath.Join(LogsDir, "panel-password-audit.jsonl"),
		PlatformLogsDir:        platformLogsDir,
		CronLogsDir:            filepath.Join(LogsDir, "cron"),
		SshChangedAt:           filepath.Join(StateDir, "ssh-changed-at"),
		SshRootPasswordResetAt: filepath.Join(StateDir, "ssh-root-password-reset-at"),
		PanelCredentials:       filepath.Join(ConfigDir, "panel-credentials.json"),
		SsoReturnOrigins:       filepath.Join(ConfigDir, "sso-return-origins.json"),
		PanelSessions:          filepath.Join(StateDir, "panel-sessions.json"),
		WebsiteRuntimeCatalog:  filepath.Join(StateDir, "website-runtime-catalog.json"),
		KeygenWorkspace:        filepath.Join(TmpDir, "ssh-keygen"),
		CronTmpDir:             filepath.Join(TmpDir, "cron"),
	}
}

func resolveHome() (string, error) {
	home, err := os.UserHomeDir()
	if err != nil {
		return "", err
	}
	if home == "" {
		return "", fmt.Errorf("$HOME 为空")
	}
	return home, nil
}

func joinIfHome(base string, elem ...string) string {
	if base == "" {
		return ""
	}
	return filepath.Join(append([]string{base}, elem...)...)
}

// RequireHome 核实当前进程已解析到有效用户主目录；依赖 ~/.Elysian 路径表的入口
// 必须先调用，避免把面板数据误写到相对路径或默认 /root。无状态子命令（如 release-info、
// docker-firewall-*）不调用本检查，可在未注入 $HOME 的 systemd 临时单元中正常运行。
func RequireHome() error {
	if homeErr != nil {
		return fmt.Errorf("无法解析用户主目录：%w", homeErr)
	}
	if ElysianHome == "" {
		return fmt.Errorf("无法解析用户主目录：$HOME 为空")
	}
	return nil
}
