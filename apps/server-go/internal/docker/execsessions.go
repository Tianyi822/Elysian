package docker

import (
	"context"

	"elysian/server/internal/seam"
)

// 容器 exec 终端：不再持有按容器驻留的 service 与清扫——会话的创建、上限（全部容器
// 合计 ExecMaxSessions）、生命周期与登记都由 terminals 登记簿裁决；本层只现场组装
// 容器目标、惰性 exec 启动闭包与按容器解析的身份，交给 terminals 的连接胶水。

// ExecMaxSessions 容器终端合计上限（装配层传入登记簿的 ContainerMax）。
const ExecMaxSessions = 5

// execSessionsConfig exec 连接胶水注入。
type execSessionsConfig struct {
	kit                  seam.TerminalKit
	createExecRunner     func(containerID string) execRunner
	identityForContainer func(containerID string) seam.TerminalIdentity
	sessionConns         seam.SessionConnections
}

// execSessions 容器终端的连接胶水工厂。
type execSessions struct {
	cfg execSessionsConfig
}

func newExecSessions(cfg execSessionsConfig) *execSessions {
	return &execSessions{cfg: cfg}
}

// hostDepsFor 容器原生 shell 与本机 PTY 共享字节流服务，PID 清理由 exec 层自己负责。
// 惰性 exec：探测 shell 与建立 exec 都发生在首次使用时（登记簿会话机的目标尺寸记下
// 与就绪前输入排队，都与本机会话同一语义）。
func (s *execSessions) hostDepsFor(containerID string) seam.TerminalHostDeps {
	return seam.TerminalHostDeps{
		SpawnPty: func(ctx context.Context, _ seam.ShellSessionSpec, _ seam.TerminalIdentity) (seam.PtyProcess, error) {
			return createLazyExecPty(func(ctx context.Context) (seam.PtyProcess, error) {
				if ctx.Err() != nil {
					return nil, errTerminalCancelled
				}
				kind := probeShell(s.cfg.createExecRunner(containerID))
				if ctx.Err() != nil {
					return nil, errTerminalCancelled
				}
				if kind == shellNone {
					return nil, errNoShell
				}
				return createExecPty(s.cfg.createExecRunner(containerID), shellSpecFor(kind))
			}), nil
		},
	}
}

// 终端打开失败的两个固定文案。
var (
	errTerminalCancelled = &staticError{"容器终端连接已取消"}
	errNoShell           = &staticError{"该容器内没有可用的 shell"}
)

type staticError struct{ message string }

func (e *staticError) Error() string { return e.message }

// CreateConnEvents 为容器生成一次 WS 升级的连接事件处理器：每次现场组装 TerminalTarget、
// 启动闭包与身份函数后调用 kit.NewConnEvents；首帧 open 在登记簿里建该容器的会话，
// 容器端点不接受 attach。
func (s *execSessions) CreateConnEvents(ctx context.Context, containerID, sessionID string) seam.TerminalConnEvents {
	spawn := s.hostDepsFor(containerID)
	identity := func() seam.TerminalIdentity { return s.cfg.identityForContainer(containerID) }
	return s.cfg.kit.NewConnEvents(ctx, seam.TerminalTarget{Kind: "container", ContainerID: containerID},
		spawn, identity, s.cfg.sessionConns, sessionID)
}
