//go:build !embedded_firewall

package main

import (
	"os"

	"elysian/server/internal/firewall/dockerpolicy"
)

// 开发构建没有发布产物，沿用同一程序的防火墙子命令。
func dockerHelper() dockerpolicy.HelperImage {
	return dockerpolicy.HelperImage{Open: func(string) (*os.File, error) { return os.Open("/proc/self/exe") }}
}
func verifyDockerHelper() error { return nil }
