package websites

import (
	"strings"
	"testing"

	"elysian/server/internal/agent/tools"
)

func TestWebsiteAccessLogsDescriptor(t *testing.T) {
	d := websiteDescriptor(t, "website_access_logs")
	m := d.Metadata
	if m.Domain != "website" || m.Action != "access_logs" || m.Effect != "read" || m.Exposure != "agent" || !m.ReadOnly || m.Async || m.Default || m.ResourceType != "website" || m.ResourceKeyArgument != "id" {
		t.Fatalf("访问日志应是按需加载的只读工具：%+v", m)
	}
	if strings.Join(d.Parameters.Required, ",") != "id" || propertyNames(d.Parameters) != "cursor,id" {
		t.Fatalf("访问日志只接受站点与游标：%+v", d.Parameters)
	}
	if err := d.Parameters.Validate(tools.Arguments{"id": "site", "cursor": "200"}); err != nil {
		t.Fatalf("合法参数被拒：%v", err)
	}
	if err := d.Parameters.Validate(tools.Arguments{"cursor": "200"}); err == nil {
		t.Fatal("缺少站点应被拒绝")
	}
}

func TestWebsiteLogsDescriptorExplainsStaticEvents(t *testing.T) {
	d := websiteDescriptor(t, "website_logs")
	if d.Metadata.Version != "2" || !strings.Contains(d.Description, "静态站") {
		t.Fatalf("日志工具应说明静态站返回运行事件：%s v%s", d.Description, d.Metadata.Version)
	}
}
