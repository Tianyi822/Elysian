//go:build !embedded_firewall

package main

import "os"

// 开发构建没有发布产物，沿用同一程序的防火墙子命令。
func openDockerHelper(_ string) (*os.File, error) { return os.Open("/proc/self/exe") }
func verifyDockerHelper() error                   { return nil }
