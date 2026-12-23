package websites

import (
	"strings"
	"testing"

	"elysian/server/internal/agent/tools"
	domain "elysian/server/internal/websites"
)

func websiteDescriptor(t *testing.T, name string) tools.Descriptor {
	t.Helper()
	s := Service{}
	for _, d := range s.descriptors(true) {
		if d.Name == name {
			return d
		}
	}
	t.Fatalf("未登记 %s", name)
	return tools.Descriptor{}
}

func TestWebsiteAccessSetDescriptorLetsDirectModeOmitDomain(t *testing.T) {
	d := websiteDescriptor(t, "website_access_set")
	if d.Metadata.Version != "3" || strings.Join(d.Parameters.Required, ",") != "id,mode" {
		t.Fatalf("直连切换不应强制提供域名：%s v%s required=%v", d.Name, d.Metadata.Version, d.Parameters.Required)
	}
	if domain := d.Parameters.Properties["domain"]; domain.Type != tools.SchemaString {
		t.Fatalf("域名访问仍须能提供域名：%+v", domain)
	}
	if err := d.Parameters.Validate(tools.Arguments{"id": "a", "mode": "direct"}); err != nil {
		t.Fatalf("直连切换省略域名应通过参数校验：%v", err)
	}
	if err := d.Parameters.Validate(tools.Arguments{"id": "a", "mode": "domain", "domain": "a.example.com"}); err != nil {
		t.Fatalf("域名切换应通过参数校验：%v", err)
	}
}

func TestWebsiteDeploymentsListDescriptorReadsAcrossProjects(t *testing.T) {
	d := websiteDescriptor(t, "website_deployments_list")
	if d.Metadata.Version != "2" || len(d.Parameters.Required) != 0 || !d.Metadata.ReadOnly || d.Metadata.Action != "task_list" {
		t.Fatalf("任务列表应允许跨项目读取：%s v%s required=%v metadata=%+v", d.Name, d.Metadata.Version, d.Parameters.Required, d.Metadata)
	}
	if err := d.Parameters.Validate(tools.Arguments{}); err != nil {
		t.Fatalf("省略项目应通过参数校验：%v", err)
	}
}

func TestWebsiteListWithoutLiveServiceReportsUnknownRunState(t *testing.T) {
	sites := seededSites(t)
	root, registry := install(t, Deps{Sites: sites, Caddy: &fakeCaddy{}}, Config{})
	value, err := registry.Execute(root, "website_list", nil)
	if err != nil {
		t.Fatal(err)
	}
	summaries := value.([]WebsiteSummary)
	if len(summaries) != 2 {
		t.Fatalf("网站列表不符：%v", value)
	}
	for _, summary := range summaries {
		// 没有域服务就没有实时状态：必须明示未知，不能默认成已停止。
		if summary.RunState != domain.RunStateUnknown {
			t.Fatalf("%s 运行状态应明示未知：%+v", summary.ID, summary)
		}
	}
}
