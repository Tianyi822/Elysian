package mcp

import (
	"context"
	"strconv"
)

type scopeContextKey struct{}

// WithScope 为一次 harness 操作提供独立的 stdio 连接代次。
// 它不改变用于授权或撤销的服务器身份。
func WithScope(ctx context.Context, id string) context.Context {
	return context.WithValue(ctx, scopeContextKey{}, id)
}

// Scope 标识打开 stdio 传输时使用的执行容器。
// Harness 操作与管理员探测都使用持久且唯一的 scope。
func Scope(ctx context.Context) string {
	if ctx == nil {
		return ""
	}
	id, _ := ctx.Value(scopeContextKey{}).(string)
	return id
}

func scopedConnectionKey(ctx context.Context, id string, revision int) string {
	key := id + ":" + strconv.Itoa(revision)
	if scope := Scope(ctx); scope != "" {
		key += ":scope:" + scope
	}
	return key
}

func connectionKey(ctx context.Context, s Server) string {
	if s.Stdio != nil {
		return scopedConnectionKey(ctx, s.ID, s.Revision)
	}
	return s.ID + ":" + strconv.Itoa(s.Revision)
}

// StdioIdentity 只返回此 scope 观察到的容器身份。
// 持久 scope 也标识管道返回前的启动失败。
func (c *Client) StdioIdentity(ctx context.Context, server string, revision int) string {
	c.mu.Lock()
	defer c.mu.Unlock()
	if conn := c.connections[scopedConnectionKey(ctx, server, revision)]; conn != nil && conn.server.Stdio != nil {
		return conn.id
	}
	return ""
}
