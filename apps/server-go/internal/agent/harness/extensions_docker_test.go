package harness

import (
	"context"
	"elysian/server/internal/agent/execution"
	"os"
	"testing"
)

// 真实容器复用同一个受信测试二进制作为 supervisor，不依赖面板生产文件。
func TestMain(m *testing.M) {
	if len(os.Args) > 1 && os.Args[1] == "agent-exec-supervisor" {
		if execution.ServeSupervisor(context.Background(), os.Stdin, os.Stdout) != nil {
			os.Exit(1)
		}
		os.Exit(0)
	}
	os.Exit(m.Run())
}
