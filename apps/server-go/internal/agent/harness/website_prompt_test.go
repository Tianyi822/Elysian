package harness

import (
	"strings"
	"testing"

	"elysian/server/internal/agent/harness/state"
)

// 目录摘要的边界说明供模型判断某项能力是否存在；website 域必须写明不提供来源获取。
func TestWebsiteDomainBoundaryNamesWhatItDoesNotProvide(t *testing.T) {
	note := state.DomainBoundaries["website"]
	for _, want := range []string{"来源的列表", "续跑", "不提供来源获取", "网站页"} {
		if !strings.Contains(note, want) {
			t.Fatalf("website 领域说明缺少 %q：%s", want, note)
		}
	}
}

func TestWebsiteDeploymentPromptGuidesSourcesAndResume(t *testing.T) {
	var fragment *promptFragment
	for i := range agentPromptFragments {
		if agentPromptFragments[i].id == "website-deployment" {
			fragment = &agentPromptFragments[i]
		}
	}
	if fragment == nil {
		t.Fatal("缺少网站部署提示片段")
	}
	for _, want := range []string{"website_sources_list", "website_source_get", "website_deployment_resume", "awaiting-config", "网站页", "不要重新提交部署"} {
		if !strings.Contains(fragment.text, want) {
			t.Fatalf("网站部署提示缺少 %q：%s", want, fragment.text)
		}
	}
	snapshot := func(tools ...Capability) *agentExecution {
		return &agentExecution{run: Run{DriverVersion: "v2", SessionID: "chat", Snapshot: &CapabilitySnapshot{ToolLoading: onDemandToolsV2, Tools: tools}}}
	}
	var available []Capability
	for _, name := range []string{"website_deployment_submit", "website_list", "website_sources_list", "website_source_get", "website_deployment_resume"} {
		available = append(available, Capability{Name: name, Source: "builtin"})
	}
	if !strings.Contains(snapshot(available...).agentSystemText(agentSystem), fragment.text) {
		t.Fatal("有网站部署工具时应注入网站部署提示")
	}
	if strings.Contains(snapshot(available[:2]...).agentSystemText(agentSystem), "website_deployment_resume") {
		t.Fatal("没有来源列表与续跑工具的旧快照不应注入网站部署提示")
	}
}
