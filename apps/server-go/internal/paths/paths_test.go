package paths

import (
	"path/filepath"
	"testing"
)

func TestAgentConfigurationPathsShareDedicatedDirectory(t *testing.T) {
	wantRoot := filepath.Join(ElysianHome, "config", "agent")
	for name, path := range map[string]string{
		"models.json":      Default.AgentModels,
		"skills.json":      Default.AgentSkills,
		"mcp-servers.json": Default.AgentMCPServers,
		"execution.json":   Default.AgentExecution,
		"runtime.json":     Default.AgentRuntime,
	} {
		if path != filepath.Join(wantRoot, name) {
			t.Errorf("Agent 配置 %s 路径 = %q", name, path)
		}
	}
	if err := RequireHome(); err != nil {
		t.Fatalf("已设置主目录时 RequireHome 不应失败：%v", err)
	}
}
