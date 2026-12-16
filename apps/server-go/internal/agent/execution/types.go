// Package execution 是父进程持有的受限 Docker 执行器。策略/审批由 harness 决定；
// 本包在派发时再次收紧容器、目录、网络、输入输出与停止确认边界。
package execution

import (
	"context"
	"net"
	"time"

	"elysian/server/internal/agent/execution/config"
)

const (
	MaxOutputBytes = 2 << 20

	MaxFrameBytes = 512 << 10
)

type Options struct {
	SocketPath string
	// SupervisorPath 必须是包含 agent-exec-supervisor 入口的 Linux 同二进制。
	SupervisorPath string
	MountRoot      string
	// ResolveGrant 按修订解析执行授权；revision 为 0 时解析最新修订，
	// 供派发前回查停用状态。未装配时跳过停用回查。
	ResolveGrant   func(string, int) (*config.Grant, error)
	ResolveProfile func(string, int) (*config.Profile, error)
	// Authorize consumes the backend stage of a dispatched tool authorization.
	// Production assembly supplies it; callers cannot mint authorization by ID.
	Authorize func(context.Context, string) error
	// MCPDispatchID preserves the separate durable dispatch identity while the
	// stdio connection remains keyed by its operation scope.
	MCPDispatchID func(context.Context) string
	// ResolveRuntimeAuthorization reads the immutable authorization attached to
	// this exact host-issued dispatch. A nil result keeps the legacy path.
	ResolveRuntimeAuthorization func(context.Context, string) (*RuntimeAuthorization, error)
	// 注入仅供测试；生产使用系统 DNS 和 TCP 拨号。
	LookupIP    func(context.Context, string) ([]net.IPAddr, error)
	DialContext func(context.Context, string, string) (net.Conn, error)
}

type StdioRequest struct {
	ID             string
	Profile        config.Profile
	Grant          *config.Grant
	Command        []string
	Environment    map[string]string
	ServerID       string
	ServerRevision int
}
type Error struct {
	Status         int    `json:"-"`
	Code           string `json:"code"`
	Message        string `json:"message"`
	OutcomeUnknown bool   `json:"outcomeUnknown,omitempty"`
}

func (e *Error) Error() string { return e.Message }
func problem(status int, code, message string) *Error {
	return &Error{Status: status, Code: code, Message: message}
}
func engineError() *Error { return problem(503, "execution-engine", "执行容器通道不可用") }
func protocolError() *Error {
	return problem(502, "execution-protocol", "执行容器协议无效或超过限制")
}
func stopError() *Error {
	return &Error{Status: 503, Code: "execution-stop-unconfirmed", Message: "执行容器停止未确认", OutcomeUnknown: true}
}

type frame struct {
	serverID       string
	serverRevision int
	Kind           string            `json:"kind"`
	ID             string            `json:"id,omitempty"`
	Data           []byte            `json:"data,omitempty"`
	Command        []string          `json:"command,omitempty"`
	Environment    map[string]string `json:"environment,omitempty"`
	Mode           string            `json:"mode,omitempty"`
	Host           string            `json:"host,omitempty"`
	Port           int               `json:"port,omitempty"`
	Scheme         string            `json:"scheme,omitempty"`
	Error          string            `json:"error,omitempty"`
	ExitCode       int               `json:"exitCode,omitempty"`
}

func defaultProfile(image string) config.Profile {
	return config.Profile{Image: image, Runtime: "bash", TimeoutSeconds: 300, CPUMillis: 500, MemoryBytes: 256 << 20, PIDs: 64, Enabled: true}
}
func timeoutFor(profile config.Profile) time.Duration {
	return time.Duration(profile.TimeoutSeconds) * time.Second
}
