// Package seam 是跨域窄接口与跨域常量的唯一权威（go-plan §4.1）：域与域之间只允许
// 经由本包的类型对话，接口实现方与消费方见各接口注释。骨架阶段全部落地为签名与
// 桩实现；行为语义的逐字契约在各域盘点。
package seam

import (
	"context"
	"crypto/sha256"
	"encoding/json"
	"io"
	"net/url"
	"strings"
	"time"

	"elysian/server/internal/contract"
)

// ---------- 日志接缝（logs 域实现；terminals/docker/database/websites 与装配层消费） ----------

// OperationRecord 操作日志条目；Category 取值见 OPERATION_LOG_CATEGORIES。
type OperationRecord struct {
	Category   string // security|files|database|terminals|logs|containers|websites|auth
	Action     string
	Target     *string
	Summary    *string
	Result     string // "success" | "failure"
	Method     string // 大写；WS 升级记 "GET"
	Path       string
	HTTPStatus *int // 升级成功后记 nil
}

// Logs 日志服务接缝。Runtime 写运行日志；RecordOperation 写操作日志并落运行日志镜像。
type Logs interface {
	// Runtime 写一条运行日志（level: debug|info|warning|error）。
	Runtime(level, source, message string)
	// RecordOperation 写操作日志 + 运行日志镜像（`操作：<action>（成功|失败）`）；
	// 任何内部失败只进 stderr，绝不影响业务响应。
	RecordOperation(rec OperationRecord)
}

// ---------- 会话接缝（auth 域实现；terminals 消费；app 装配共享实例） ----------

const (
	// SessionCookieName 服务端会话 Cookie 名。
	SessionCookieName = "elysian_session"
	// SessionRevokedCloseCode 会话撤销时的 WS 关闭码。
	SessionRevokedCloseCode = 1008
	// SessionRevokedCloseReason 会话撤销时的 WS 关闭原因（中文，逐字契约）。
	SessionRevokedCloseReason = "面板会话已失效，连接已关闭"
)

// ParseSessionCookie 从 Cookie 头取最后一个 elysian_session 值；空串/缺失回 ("", false)。
// TS 版按最后一个 elysian_session= 段取值，多段以末段为准。
func ParseSessionCookie(cookieHeader string) (string, bool) {
	var last string
	found := false
	for _, part := range strings.Split(cookieHeader, ";") {
		part = strings.TrimSpace(part)
		if part == "" {
			continue
		}
		name, value, ok := strings.Cut(part, "=")
		if !ok || name != SessionCookieName {
			continue
		}
		last, found = value, true
	}
	if !found || last == "" {
		return "", false
	}
	return last, true
}

// SessionConnections 会话连接撤销表：新登录替换、登出、改密 pwdEpoch、退出其他
// 会话触发撤销，终端升级与会话输出流登记 closer。装配期创建一次，auth 片与
// terminals 片必须共享同一实例。
type SessionConnections interface {
	// Register 返回只注销本次登记的幂等回调；不同连接不得按函数代码地址识别。
	Register(sessionID string, closer func()) (unregister func())
	// Revoke 关闭该会话全部 closer，可重入。
	Revoke(sessionID string)
	RevokeOthers(keepSessionID string)
	RevokeAll()
}

// ---------- Docker Engine 接缝（docker 域实现；database/websites/platform 消费） ----------

// EngineAPIPrefix 固定版本前缀，不做协商（docker 盘点 §6）。
const EngineAPIPrefix = "/v1.41"

// EngineRequest 一次 Engine API 请求的形状。
type EngineRequest struct {
	Method         string // GET/POST/PUT/DELETE
	Path           string // 不含版本前缀，如 "/containers/json"
	Query          url.Values
	Body           []byte        // JSON；nil 表示无体
	BodyReader     io.Reader     // 有界流式文件输入；与 Body 互斥
	ContentType    string        // 流输入的媒体类型，缺省 application/json
	ResponseWriter io.Writer     // Stream 写入接收器时不聚合响应；写失败中止请求
	DiscardBody    bool          // Stream 只消费回调，不聚合进度
	Timeout        time.Duration // <=0 由实现取缺省
	MaxBytes       int64         // 响应体上限；<=0 由实现取缺省（4 MiB）
}

// EngineResponse 一次 Engine API 请求的响应。
type EngineResponse struct {
	Status int
	Body   []byte
}

// DockerTransport Engine 传输器（HTTP-over-unix；go-plan §11 D2：不引入 moby client）。
type DockerTransport interface {
	Request(ctx context.Context, req EngineRequest) (EngineResponse, error)
	// Stream 流式请求（events/pull/logs）：原始块回调 onChunk（不做行切分）；ctx 取消即中止。
	Stream(ctx context.Context, req EngineRequest, onChunk func(chunk []byte)) (EngineResponse, error)
}

// DockerTransportFactory 每次调用产出独立传输器（探测不缓存结果、不缓存连接状态）。
type DockerTransportFactory interface {
	New(socketPath string) DockerTransport
}

// DockerPolicy 挂载与端口策略事实（docker 域 Policy() 的返回形状）。
type DockerPolicy struct {
	MountRoot     string
	ReservedPorts []int // [22, 48100, 48101]
}

// DockerViews 镜像与容器视图（docker 域实现；database/websites 消费）。
type DockerViews interface {
	ListImages(ctx context.Context) ([]contract.ContainerImage, error)
	ListContainers(ctx context.Context) ([]contract.Container, error)
	Policy() DockerPolicy
	// SelfContainerID 空串 = 未识别。
	SelfContainerID() string
}

// IsSelfContainer 引擎 inspect 解析后的自容器判定（selfContainer.ts 语义，纯函数）：
// inspectID === selfID 或 selfID 以 inspectID 为前缀；任一侧为空即 false。自我保护
// 必须以解析后的 Id 为准，直接比对原始参数会被容器名绕过。
func IsSelfContainer(selfID, inspectID string) bool {
	if selfID == "" || inspectID == "" {
		return false
	}
	return inspectID == selfID || strings.HasPrefix(selfID, inspectID)
}

// ---------- Caddy 通道接缝（websites 域实现；platform 消费） ----------

// CaddyChannelUnavailableDetail 通道不可用的固定中文说明。
const CaddyChannelUnavailableDetail = "宿主未提供 Caddy 管理通道"

// CaddyChannelError Caddy 通道错误：Unavailable=true 表示连接类失败
// （ENOENT/EACCES/ECONNREFUSED）；Code 带 errno 名；Message 保留原始原因
// （load 非 2xx 时只含状态码不含响应体，防 PEM 泄漏）。
type CaddyChannelError struct {
	Unavailable bool
	Code        string
	Message     string
}

// Error 实现 error。
func (e *CaddyChannelError) Error() string { return e.Message }

// CaddyAdmin 宿主 Caddy admin socket 通道。
type CaddyAdmin interface {
	CurrentConfig(ctx context.Context) (json.RawMessage, *CaddyChannelError)
	Load(ctx context.Context, config []byte) *CaddyChannelError
}

// CaddyAdminFactory 按需产出通道实例（探测用）。
type CaddyAdminFactory interface {
	New(socketPath string) CaddyAdmin
}

// ---------- 终端会话接缝（terminals 域实现；docker 域复用做容器 exec 终端） ----------

// ShellSessionSpec 终端宿主的启动规格。
type ShellSessionSpec struct {
	Env map[string]string
}

// TerminalIdentity 是终端会话身份与初始目录。
type TerminalIdentity struct {
	User      string
	HostLabel string
	HomeDir   string
}

// PtyProcess 一个已打开的终端宿主进程（本机 pty 或容器 exec 劫持流）。
type PtyProcess interface {
	io.Writer // 原始 stdin 字节；写失败终止会话
	// Stdout 输出泵读源（本机 pty master / 容器 exec 劫持流）。
	Stdout() io.Reader
	// Resize 将终端窗口设为指定列数与行数。
	Resize(cols, rows int) error
	// Kill 幂等；对已退出进程重复 kill 忽略。
	Kill() error
	// Exited 退出码；容器 exec 流结束后经 inspect 补查再发。
	Exited() <-chan int
}

// TerminalReadyProcess is implemented by asynchronous process adapters. A raw
// connection becomes ready only after the real process and startup handshake.
type TerminalReadyProcess interface {
	WaitReady(context.Context) error
}

// TerminalHostDeps 终端宿主依赖注入形状（本机与容器两种实现各自提供）。
type TerminalHostDeps struct {
	// SpawnPty opens a native host PTY or Docker exec stream. The implementation
	// owns process setup and teardown; terminal emulation belongs to the client.
	SpawnPty func(ctx context.Context, spec ShellSessionSpec, identity TerminalIdentity) (PtyProcess, error)
}

// TerminalEpoch 当前凭据代次：passwordChangedAt 或哨兵 "none"；读取失败表示无法核验
// （登记簿按保守口径结束全部会话）。
type TerminalEpoch func() (string, error)

type terminalAuthorizationKey struct{}

type terminalAuthorization struct {
	epoch string
	check func() bool
}

// WithTerminalAuthorization binds an authenticated upgrade to the credential
// epoch and a passive login check. The context is canceled by login revocation.
func WithTerminalAuthorization(ctx context.Context, epoch string, check func() bool) context.Context {
	return context.WithValue(ctx, terminalAuthorizationKey{}, terminalAuthorization{epoch: epoch, check: check})
}

// TerminalAuthorized rechecks terminal admission without renewing the login.
// Auth-disabled runtimes and direct domain tests have no authorization value.
func TerminalAuthorized(ctx context.Context, epoch string) bool {
	if ctx.Err() != nil {
		return false
	}
	auth, ok := ctx.Value(terminalAuthorizationKey{}).(terminalAuthorization)
	return !ok || auth.epoch == epoch && auth.check()
}

// TerminalLoginTag 登录会话 ID 的 SHA-256 摘要：终端登记簿只保存与比较摘要，
// 不保存登录会话 ID 本身——它是 bearer 凭据，不进响应与日志（ADR-0022）。
type TerminalLoginTag [32]byte

// TerminalLoginTagOf 登录会话 ID 的摘要。
func TerminalLoginTagOf(loginSessionID string) TerminalLoginTag {
	return TerminalLoginTag(sha256.Sum256([]byte(loginSessionID)))
}

// TerminalTarget 终端会话的打开目标。
type TerminalTarget struct {
	Kind        string // "host" | "container"
	ContainerID string // 仅容器会话
}

// TerminalSessionInfo 会话描述（列表与 ready／attached 帧共用；不含 PID、凭据代次、
// 登录会话 ID、路径与任何输出内容）。json 形状由 /api/terminals/sessions 下发。
type TerminalSessionInfo struct {
	ID             string `json:"id"`
	Kind           string `json:"kind"`
	User           string `json:"user"`
	HostLabel      string `json:"hostLabel"`
	ContainerID    string `json:"containerId,omitempty"`
	CreatedAt      int64  `json:"createdAt"`
	LastActivityAt int64  `json:"lastActivityAt"`
	Cols           int    `json:"cols"`
	Rows           int    `json:"rows"`
	Attached       int    `json:"attached"`
	Starting       bool   `json:"starting"`
	Own            bool   `json:"own"`
}

// TerminalSessions 终端登记簿视图：terminals 路由（列出、结束）与装配层（面板关闭）消费。
type TerminalSessions interface {
	// List 列出全部会话，Own 字段按 requester（请求方登录会话摘要）计算。
	List(requester TerminalLoginTag) []TerminalSessionInfo
	// Kill 结束一条会话。false 表示不存在，错误表示回收尚未确认。
	Kill(id string) (bool, error)
	// Close 面板优雅退出：对全部会话并行执行结束，最多等待 wait；超时如实返回错误。
	Close(reason string, wait time.Duration) error
}

// TerminalKit 终端连接胶水工厂：terminals 路由与本机目标、docker 域与容器目标各自调用。
type TerminalKit interface {
	// NewConnEvents 把一条 WS 升级绑定到目标（host／container）、启动依赖与登录撤销表；
	// 会话在首帧 open 时由登记簿创建，attach 接管既有会话。
	NewConnEvents(ctx context.Context, target TerminalTarget, spawn TerminalHostDeps, identity func() TerminalIdentity,
		revocation SessionConnections, sessionID string) TerminalConnEvents
}

// TerminalConnEvents 负责终端首帧分流、控制帧、握手超时与会话撤销。
type TerminalConnEvents interface {
	OnOpen(conn WsConn)
	OnMessage(conn WsConn, text []byte)
	OnClose()
}

// TerminalBinaryConnEvents 是原始终端连接的二进制输入能力。
// 数据库等文本 WebSocket 协议不实现此接口。
type TerminalBinaryConnEvents interface {
	OnBinaryMessage(conn WsConn, data []byte)
}

// BinaryWsConn 是原始终端所需的可选二进制输出能力。
type BinaryWsConn interface {
	SendBinary(data []byte) bool
}

// ---------- WebSocket 连接形状（middleware 实现 gorilla 封装；terminals/docker/database 共用） ----------

type WsConn interface {
	// SendText 在连接 OPEN 时发送文本帧并返回 true；非 OPEN 静默丢弃返回 false。
	SendText(text string) bool
	// BufferedAmount 返回已提交未写出到网络的应用层字节数（水位判据）。
	BufferedAmount() int64
	Close(code int, reason string)
	// ReadMessage 阻塞读下一帧；由使用方在独立 goroutine 驱动。
	ReadMessage() (messageType int, data []byte, err error)
}

// ---------- 系统账号接缝（security 域实现；files 域消费） ----------

// PasswdRecord getent passwd 的一条记录。
type PasswdRecord struct {
	Name     string
	UID, GID int
	Gecos    string
	Home     string
	Shell    string
}

// SystemAccounts 系统账号通道（getent，NSS 源）。
type SystemAccounts interface {
	// PasswdAll 等价 `getent passwd`（NSS 源，勿改读 /etc/passwd）；仅执行失败返回 error。
	PasswdAll(ctx context.Context) ([]PasswdRecord, error)
	// PasswdByName 等价 `getent passwd <name>`；退出码 2（查无结果）归一为 (nil, nil)。
	PasswdByName(ctx context.Context, name string) (*PasswdRecord, error)
}

// ---------- 防火墙端口开放接缝（firewall 域实现；database/websites 消费） ----------

// PortOpener 幂等补 ufw 放行规则。
type PortOpener interface {
	// EnsurePortRule 幂等补 ufw 放行；永不返回 error，一切结果以 contract.FirewallPortSync 带回。
	EnsurePortRule(ctx context.Context, port int, note string) contract.FirewallPortSync
}
