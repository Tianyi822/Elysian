package shared

import (
	"context"
	"os/exec"

	"elysian/server/internal/shared/systemcmd"
)

// 保留面板现有调用入口。独立进程直接依赖 systemcmd，避免引入 HTTP 响应层。
func SystemCommand(parent context.Context, name string, args ...string) (*exec.Cmd, context.Context, context.CancelFunc) {
	return systemcmd.SystemCommand(parent, name, args...)
}

func SystemCommandContext(ctx context.Context, name string, args ...string) *exec.Cmd {
	return systemcmd.SystemCommandContext(ctx, name, args...)
}

func SystemCommandError(ctx context.Context, err error) error {
	return systemcmd.SystemCommandError(ctx, err)
}

func RunCapture(cmd *exec.Cmd) (string, error) {
	return systemcmd.RunCapture(cmd)
}

func CommandErrorWithStderr(err error, stderr string) error {
	return systemcmd.CommandErrorWithStderr(err, stderr)
}
