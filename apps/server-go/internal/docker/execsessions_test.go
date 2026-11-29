package docker

import (
	"context"
	"strings"
	"testing"

	"elysian/server/internal/seam"
)

// execSessions 对等测试（连接胶水携带容器目标与身份；会话的创建、上限与生命周期
// 由 terminals 登记簿裁决，本层不再驻留 service 与清扫）。

// scriptedKit 会话机替身：记录 NewConnEvents 的全部入参。
type scriptedKit struct {
	target       seam.TerminalTarget
	spawn        seam.TerminalHostDeps
	identity     func() seam.TerminalIdentity
	revocation   seam.SessionConnections
	sessionID    string
	calls        int
	returnEvents *fakeConnEvents
}

func (k *scriptedKit) NewConnEvents(_ context.Context, target seam.TerminalTarget, spawn seam.TerminalHostDeps,
	identity func() seam.TerminalIdentity, revocation seam.SessionConnections, sessionID string) seam.TerminalConnEvents {
	k.calls++
	k.target, k.spawn, k.identity, k.revocation, k.sessionID = target, spawn, identity, revocation, sessionID
	if k.returnEvents == nil {
		k.returnEvents = &fakeConnEvents{}
	}
	return k.returnEvents
}

type fakeConnEvents struct{}

func (*fakeConnEvents) OnOpen(seam.WsConn)            {}
func (*fakeConnEvents) OnMessage(seam.WsConn, []byte) {}
func (*fakeConnEvents) OnClose()                      {}

type fakeTerminalRevocations struct{ registrations int }

func (r *fakeTerminalRevocations) Register(string, func()) func() {
	r.registrations++
	return func() {}
}
func (*fakeTerminalRevocations) Revoke(string)       {}
func (*fakeTerminalRevocations) RevokeOthers(string) {}
func (*fakeTerminalRevocations) RevokeAll()          {}

func newTestExecSessions(kit seam.TerminalKit) *execSessions {
	return newExecSessions(execSessionsConfig{
		kit: kit,
		createExecRunner: func(containerID string) execRunner {
			return &fakeExecRunner{run: func(cmd []string, tty bool, env []string) *execSession {
				return &execSession{fake: true, fakeStdout: "bash=yes\n"}
			}}
		},
		identityForContainer: func(containerID string) seam.TerminalIdentity {
			return seam.TerminalIdentity{User: "root", HostLabel: containerID[:13], HomeDir: "/"}
		},
	})
}

func TestCreateConnEventsCarriesContainerTargetAndIdentity(t *testing.T) {
	kit := &scriptedKit{}
	revocation := &fakeTerminalRevocations{}
	sessions := newTestExecSessions(kit)
	sessions.cfg.sessionConns = revocation
	id := strings.Repeat("a", 64)
	events := sessions.CreateConnEvents(context.Background(), id, "cookie-session")

	if kit.calls != 1 || events != seam.TerminalConnEvents(kit.returnEvents) {
		t.Fatalf("NewConnEvents 未被调用或返回错乱：calls=%d", kit.calls)
	}
	// 容器目标：kind=container + 完整容器 ID。
	if kit.target.Kind != "container" || kit.target.ContainerID != id {
		t.Fatalf("目标不符：%+v", kit.target)
	}
	// 身份函数按容器解析。
	if kit.identity == nil {
		t.Fatal("身份函数未注入")
	}
	if identity := kit.identity(); identity.User != "root" || identity.HostLabel != id[:13] || identity.HomeDir != "/" {
		t.Fatalf("身份 = %+v，期望 root@%s", identity, id[:13])
	}
	// 撤销表与会话 ID 透传。
	if kit.revocation != seam.SessionConnections(revocation) || kit.sessionID != "cookie-session" {
		t.Fatalf("撤销接线：%+v %q", kit.revocation, kit.sessionID)
	}
	// 每次调用现场组装：再调一次仍指向各自容器。
	second := strings.Repeat("b", 64)
	sessions.CreateConnEvents(context.Background(), second, "cookie-session-2")
	if kit.calls != 2 || kit.target.ContainerID != second || kit.sessionID != "cookie-session-2" {
		t.Fatalf("第二次调用未按容器组装：calls=%d %+v %q", kit.calls, kit.target, kit.sessionID)
	}
}

func TestCreateConnEventsSpawnLazilyProbesTheContainerShell(t *testing.T) {
	kit := &scriptedKit{}
	sessions := newTestExecSessions(kit)
	sessions.cfg.createExecRunner = func(containerID string) execRunner {
		return &fakeExecRunner{run: func(cmd []string, tty bool, env []string) *execSession {
			if cmd[0] != "/bin/sh" {
				t.Fatalf("探测命令不符：%v", cmd)
			}
			return &execSession{fake: true, fakeStdout: "bash=no\n"}
		}}
	}
	id := strings.Repeat("c", 64)
	sessions.CreateConnEvents(context.Background(), id, "cookie-session")
	if kit.spawn.SpawnPty == nil {
		t.Fatal("启动闭包未注入")
	}
	// 惰性 exec：SpawnPty 只返回惰性包装，真正探测发生在首次使用时；本容器没有 bash
	//（bash=no），对 ErrNoShell 路径按现有语义失败。
	pty, err := kit.spawn.SpawnPty(context.Background(), seam.ShellSessionSpec{}, kit.identity())
	if err != nil || pty == nil {
		t.Fatalf("惰性启动失败：%v", err)
	}
	_ = pty.Kill()
}
