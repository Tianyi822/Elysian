package websites

import (
	"strings"
	"testing"

	"elysian/server/internal/agent/tools"
)

func TestWebsiteSourcesListDescriptor(t *testing.T) {
	d := websiteDescriptor(t, "website_sources_list")
	m := d.Metadata
	if m.Domain != "website" || m.Action != "sources" || m.Effect != "read" || m.Exposure != "agent" || !m.ReadOnly || m.Async || m.Default || m.ResourceType != "" || m.ResourceKeyArgument != "" {
		t.Fatalf("来源列表应是按需加载的只读工具：%+v", m)
	}
	if len(d.Parameters.Required) != 0 || len(d.Parameters.Properties) != 0 {
		t.Fatalf("来源列表不应要求参数：%+v", d.Parameters)
	}
	if !strings.Contains(d.Description, "网站页") {
		t.Fatalf("说明须讲清来源获取只在网站页完成：%s", d.Description)
	}
	if err := d.Parameters.Validate(tools.Arguments{}); err != nil {
		t.Fatalf("无参调用应通过校验：%v", err)
	}
	if err := d.Parameters.Validate(tools.Arguments{"state": "ready"}); err == nil {
		t.Fatal("未声明的参数应被拒绝")
	}
}
