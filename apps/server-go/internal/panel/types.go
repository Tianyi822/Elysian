// Package panel 管理 systemd 安装版自身；系统访问收口在 Host 接口，域包不互相导入。
package panel

import (
	"context"
	"elysian/server/internal/config"
	"time"
)

const panelRepository = "Tianyi822/Elysian"
const installRoot = "/opt/elysian"
const serviceName = "elysian"

// 构建脚本经 -ldflags 注入，导出的源码无需 Git 工作树。
var Commit = "unknown"
var BuildTime = "unknown"
var ReleaseTag = ""

type UpdateChannel string

const (
	ChannelCommit  UpdateChannel = "commit"
	ChannelRelease UpdateChannel = "release"
)

func normalizeChannel(channel UpdateChannel) UpdateChannel {
	if channel == "" {
		return ChannelRelease
	}
	return channel
}

// 旧任务缺少 channel 时按当时的默认提交策略对账。
func legacyTaskChannel(channel UpdateChannel) UpdateChannel {
	if channel == "" {
		return ChannelCommit
	}
	return channel
}

func validChannel(channel UpdateChannel) bool {
	return channel == ChannelCommit || channel == ChannelRelease
}

type UpdateSource string

const (
	SourceAuto   UpdateSource = "auto"
	SourceGitHub UpdateSource = "github"
	SourceGitee  UpdateSource = "gitee"
)

func normalizeSource(source UpdateSource) UpdateSource {
	if source == "" || source == SourceAuto {
		return SourceGitHub
	}
	return source
}

func validSource(source UpdateSource) bool {
	return normalizeSource(source) == SourceGitHub || normalizeSource(source) == SourceGitee
}

type WorkerStatus string

const (
	WorkerAlive   WorkerStatus = "alive"
	WorkerDead    WorkerStatus = "dead"
	WorkerUnknown WorkerStatus = "unknown"
)

type cliRegistration struct {
	Status string `json:"status"`
	Error  string `json:"error,omitempty"`
}

type Task struct {
	Download        *downloadProgress   `json:"download,omitempty"`
	FailedPhase     string              `json:"failedPhase,omitempty"`
	CLIRegistration *cliRegistration    `json:"cliRegistration,omitempty"`
	ID              string              `json:"id"`
	Kind            string              `json:"kind"`
	State           string              `json:"state"`
	Phase           string              `json:"phase"`
	CreatedAt       time.Time           `json:"createdAt"`
	UpdatedAt       time.Time           `json:"updatedAt"`
	OldPorts        config.PanelNetwork `json:"oldPorts"`
	NewPorts        config.PanelNetwork `json:"newPorts"`
	TargetCommit    string              `json:"targetCommit"`
	UpdateChannel   UpdateChannel       `json:"updateChannel,omitempty"`
	UpdateDelivery  string              `json:"updateDelivery,omitempty"`
	UpdateSource    UpdateSource        `json:"updateSource,omitempty"`
	ReleaseTag      string              `json:"releaseTag,omitempty"`
	Error           string              `json:"error"`
	// WorkerDead 保留旧客户端兼容，仅在明确探测到进程退出时为真。
	WorkerDead   bool         `json:"workerDead,omitempty"`
	WorkerStatus WorkerStatus `json:"workerStatus,omitempty"`
}

// downloadProgress 仅表示当前安装包的真实传输量，不表示整个维护任务的完成比例。
type downloadProgress struct {
	FileName       string    `json:"fileName"`
	Status         string    `json:"status"` // downloading / verifying / ready
	CompletedBytes int64     `json:"completedBytes"`
	TotalBytes     int64     `json:"totalBytes"`
	BytesPerSecond int64     `json:"bytesPerSecond"`
	UpdatedAt      time.Time `json:"updatedAt"`
}

type taskRecord struct {
	Task
	RequestID        string   `json:"requestId"`
	Origin           string   `json:"origin"`
	Worker           string   `json:"worker"`
	PreviousBinary   string   `json:"previousBinary"`
	Candidate        string   `json:"candidate"`
	Snapshot         string   `json:"snapshot"`
	SnapshotReady    bool     `json:"snapshotReady"`
	Activated        bool     `json:"activated"`
	Committed        bool     `json:"committed"`
	FirewallBefore   []string `json:"firewallBefore"`
	FirewallCaptured bool     `json:"firewallCaptured"`
	// CLI 链接事务事实：本次任务新建的 ely 链接（回滚时移除）与改指前的原目标（回滚时
	// 恢复）；外部占用只告警、不产生记录。ensureCLILink 变更后先落账再做版本校验。
	CLICreated        bool             `json:"cliCreated,omitempty"`
	CLIRelinkedFrom   string           `json:"cliRelinkedFrom,omitempty"`
	RetryDownload     bool             `json:"retryDownload,omitempty"`
	ResourcePlan      *ResourcePlan    `json:"resourcePlan,omitempty"`
	ResourceTargets   []resourceTarget `json:"resourceTargets,omitempty"`
	ResourceStops     []resourceStop   `json:"resourceStops,omitempty"`
	PanelStopIntent   bool             `json:"panelStopIntent,omitempty"`
	PanelRestored     bool             `json:"panelRestored,omitempty"`
	ResourceFinalizer bool             `json:"resourceFinalizer,omitempty"`
}

func taskActive(state string) bool { return state == "queued" || state == "running" }

type Update struct {
	Delivery string `json:"delivery,omitempty"`

	Channel       UpdateChannel `json:"channel"`
	Source        UpdateSource  `json:"source"`
	ReleaseTag    string        `json:"releaseTag"`
	Repository    string        `json:"repository"`
	Branch        string        `json:"branch"`
	CurrentCommit string        `json:"currentCommit"`
	TargetCommit  string        `json:"targetCommit"`
	Message       string        `json:"message"`
	Available     bool          `json:"available"`
}

// ReleaseLog 是上游仓库的一条正式发版记录；更新日志按版本与发版说明展示。
type ReleaseLog struct {
	Source UpdateSource `json:"source,omitempty"`

	Tag   string     `json:"tag"`
	Notes string     `json:"notes"`
	Time  *time.Time `json:"time,omitempty"`
}

type Source interface {
	Check(context.Context, UpdateChannel) (Update, error)
	Releases(context.Context, int) ([]ReleaseLog, error)
	Download(context.Context, string, string) error
}

type Host interface {
	Available() bool
	Preflight(context.Context, config.PanelNetwork, config.PanelNetwork) error
	Dispatch(context.Context, string, string) error
	ProbeWorker(context.Context, string) WorkerStatus
	PrepareRelease(context.Context, string, string, string) (string, error)
	Stop(context.Context) error
	Start(context.Context) error
	Healthy(context.Context, config.PanelNetwork, string) error
	Rules(context.Context) ([]string, error)
	AddRule(context.Context, string) error
	DeleteRule(context.Context, string) error
	VerifyRules(context.Context, config.PanelNetwork) error
}

func sourceLabel(source UpdateSource) string {
	if normalizeSource(source) == SourceGitee {
		return "Gitee"
	}
	return "GitHub"
}
