// Command docker-firewall 只运行 Docker 发布端口的同步、持续核对和卸载。
package main

import (
	"fmt"
	"os"
	"runtime"

	"elysian/server/internal/firewall/dockerpolicy"
)

func main() {
	// 核对按地址族串行执行，单个 P 即可，避免按宿主核心数保留分配缓存。
	runtime.GOMAXPROCS(1)
	if err := dockerpolicy.Maintain(os.Args[1:], os.Stderr); err != nil {
		fmt.Fprintf(os.Stderr, "启动失败：%v\n", err)
		os.Exit(1)
	}
}
