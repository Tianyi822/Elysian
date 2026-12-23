package harness

import (
	"testing"

	"elysian/server/internal/agent/tools"
)

// 网站域的新读取必须显式列入免审批白名单；写操作不能因为同名前缀被当作读取。
func TestWebsiteAgentReadsAreApprovedFreeAndWritesAreNot(t *testing.T) {
	read := func(name string) Capability {
		return Capability{Name: name, Source: "builtin", ReadOnly: true, Metadata: tools.Metadata{Domain: "website", Effect: "read", Exposure: "agent", ReadOnly: true, ResourceType: "website"}}
	}
	for _, name := range []string{"website_list", "website_sources_list", "website_source_get", "website_deployments_list", "website_deployment_get", "website_logs", "website_access_logs"} {
		if !confirmedPlatformRead(read(name)) {
			t.Errorf("%s 是面板自有的只读投影，应免审批", name)
		}
	}
	for name, capability := range map[string]Capability{
		"website_power":             {Name: "website_power", Source: "builtin", ReadOnly: false, Metadata: tools.Metadata{Domain: "website", Exposure: "agent", ReadOnly: false}},
		"website_deployment_resume": {Name: "website_deployment_resume", Source: "builtin", ReadOnly: false, Metadata: tools.Metadata{Domain: "website", Exposure: "agent", ReadOnly: false}},
	} {
		if confirmedPlatformRead(capability) {
			t.Errorf("%s 不应免审批", name)
		}
	}
}
