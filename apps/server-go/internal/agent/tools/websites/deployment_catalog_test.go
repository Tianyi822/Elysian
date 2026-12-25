package websites

import "testing"

func TestWebsiteCatalogSeparatesPanelActions(t *testing.T) {
	agent := map[string]bool{}
	for _, schema := range AgentSchemas() {
		if schema.Metadata.Exposure != "agent" || schema.Metadata.Domain != "website" {
			t.Fatalf("非网站 Agent 工具进入目录：%s", schema.Name)
		}
		agent[schema.Name] = true
	}
	for _, name := range []string{"website_power", "website_source_get", "website_deployment_get", "website_deployment_submit", "website_deployment_resume", "website_logs"} {
		if !agent[name] {
			t.Errorf("缺少当前建站工具 %s", name)
		}
	}
	for _, name := range []string{"website_start", "website_stop", "website_deployment_logs"} {
		if agent[name] || websiteDescriptor(t, name).Metadata.Exposure != "panel" {
			t.Errorf("%s 应只供网站页调用", name)
		}
	}
	for _, descriptor := range (&Service{}).descriptors(true) {
		if descriptor.Name == "website_source_analysis" {
			t.Fatal("不应再注册独立来源分析工具")
		}
	}
}
