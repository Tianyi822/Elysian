package security

import (
	"context"
	"elysian/server/internal/seam"
	"errors"
)

// AgentFacade 共用 HTTP 服务，但不暴露任何宿主凭据变更。
type AgentFacade struct {
	authorize func(context.Context) error
	ssh       sshAPI
	users     usersAPI
}

func NewAgentFacade(deps Deps) *AgentFacade {
	f := &AgentFacade{authorize: deps.AgentAuthorize}
	if !deps.Available {
		return f
	}
	f.ssh, f.users = deps.ssh, deps.users
	if f.ssh == nil {
		f.ssh = newSshService(newConfiguredSshDeps(deps))
	}
	if f.users == nil {
		f.users = newUsersService(newRealUsersDeps(deps))
	}
	return f
}

func (f *AgentFacade) Available() bool { return f != nil && f.ssh != nil && f.users != nil }

func (f *AgentFacade) check(ctx context.Context) error {
	if err := ctx.Err(); err != nil {
		return err
	}
	if !f.Available() || f.authorize == nil {
		return errors.New("安全管理能力未就绪")
	}
	return f.authorize(ctx)
}

type sshViewKey struct{}

func (f *AgentFacade) Snapshot(ctx context.Context) (any, error) {
	if err := f.check(ctx); err != nil {
		return nil, err
	}
	if seam.PanelScope(ctx) != "" {
		switch ctx.Value(sshViewKey{}) {
		case "overview":
			return f.ssh.Overview()
		case "settings":
			return f.ssh.Settings()
		case "auth":
			return f.ssh.RootAuth()
		}
	}
	overview, err := f.ssh.Overview()
	if err != nil {
		return nil, errors.New("读取 SSH 状态失败")
	}
	settings, err := f.ssh.Settings()
	if err != nil {
		return nil, errors.New("读取 SSH 设置失败")
	}
	root, err := f.ssh.RootAuth()
	if err != nil {
		return nil, errors.New("读取 Root 认证状态失败")
	}
	key := map[string]any{"present": root.Key != nil}
	if root.Key != nil {
		key["algorithm"], key["fingerprint"] = root.Key.Algorithm, root.Key.Fingerprint
	}
	if err := ctx.Err(); err != nil {
		return nil, err
	}
	return map[string]any{"ssh": overview, "settings": settings, "rootPolicy": root.Policy, "rootKey": key}, nil
}

func (f *AgentFacade) Users(ctx context.Context) (any, error) {
	if err := f.check(ctx); err != nil {
		return nil, err
	}
	rows, err := f.users.List()
	if seam.PanelScope(ctx) != "" {
		return rows, err
	}
	if err != nil {
		return nil, errors.New("读取托管账号失败")
	}
	// 冻结工具仅投影原 UID 范围与字段。先过滤再计数，不把面板新增的身份信息交给模型。
	type agentUser struct {
		ID          string  `json:"id"`
		Name        string  `json:"name"`
		IsAdmin     bool    `json:"isAdmin"`
		LoginMethod string  `json:"loginMethod"`
		Status      string  `json:"status"`
		Note        *string `json:"note"`
		CreatedAt   *string `json:"createdAt"`
	}
	users := make([]agentUser, 0, min(len(rows), 200))
	truncated := false
	for _, row := range rows {
		if !IsManagedUid(row.UID) {
			continue
		}
		if len(users) == 200 {
			truncated = true
			break
		}
		users = append(users, agentUser{ID: row.ID, Name: row.Name, IsAdmin: row.IsAdmin, LoginMethod: row.LoginMethod, Status: row.Status, CreatedAt: row.CreatedAt})
	}
	return map[string]any{"users": users, "truncated": truncated}, ctx.Err()
}

func (f *AgentFacade) LoginRecords(ctx context.Context) (any, error) {
	if err := f.check(ctx); err != nil {
		return nil, err
	}
	rows, err := f.ssh.ListLoginRecords()
	if seam.PanelScope(ctx) != "" {
		return rows, err
	}
	if err != nil {
		return nil, errors.New("读取 SSH 登录记录失败")
	}
	truncated := len(rows) > 200
	if truncated {
		rows = rows[:200]
	}
	return map[string]any{"records": rows, "truncated": truncated}, ctx.Err()
}
