// Package dockerpolicy 统一维护面板和独立守护程序使用的 Docker 发布端口策略。
package dockerpolicy

import (
	"context"
	"errors"
	"io"
	"os"
	"os/signal"
	"runtime"
	"syscall"
)

// Maintain 保留旧版安装目录下的命令接口。systemd 和卸载器均调用同一路径。
func Maintain(args []string, warnings io.Writer) error {
	if len(args) != 1 || runtime.GOOS != "linux" || os.Geteuid() != 0 {
		return errors.New("Docker 防火墙维护命令需要 Linux root 且不接受额外参数")
	}
	ctx, cancel := signal.NotifyContext(context.Background(), syscall.SIGTERM, os.Interrupt)
	defer cancel()
	switch args[0] {
	case "docker-firewall-sync", "docker-firewall-watch":
		return runDockerFirewall(ctx, args[0] == "docker-firewall-watch", warnings)
	case "docker-firewall-remove":
		return removeInstalled(ctx)
	default:
		return errors.New("不支持的 Docker 防火墙维护命令")
	}
}
