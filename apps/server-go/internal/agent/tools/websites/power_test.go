package websites

import (
	"strings"
	"testing"

	"elysian/server/internal/agent/tools"
)

func enumValues(values []any) string {
	parts := make([]string, 0, len(values))
	for _, value := range values {
		parts = append(parts, value.(string))
	}
	return strings.Join(parts, ",")
}

func TestWebsitePowerDescriptor(t *testing.T) {
	s := Service{}
	var power *tools.Descriptor
	for _, d := range s.descriptors(true) {
		if d.Name == "website_power" {
			copy := d
			power = &copy
		}
	}
	if power == nil {
		t.Fatal("未登记 website_power")
	}
	m := power.Metadata
	if m.Domain != "website" || m.Action != "power" || m.Effect != "write" || m.Exposure != "agent" || m.ReadOnly || m.Async || m.ResourceType != "website" || m.ResourceKeyArgument != "id" {
		t.Fatalf("元数据不符：%+v", m)
	}
	if strings.Join(power.Parameters.Required, ",") != "id,action" {
		t.Fatalf("必填参数不符：%v", power.Parameters.Required)
	}
	if action := power.Parameters.Properties["action"]; action.Type != tools.SchemaString || enumValues(action.Enum) != "start,stop,restart" {
		t.Fatalf("动作枚举不符：%+v", action)
	}
	for _, valid := range []string{"start", "stop", "restart"} {
		if err := power.Parameters.Validate(tools.Arguments{"id": "site", "action": valid}); err != nil {
			t.Fatalf("%s 应通过参数校验：%v", valid, err)
		}
	}
	for name, args := range map[string]tools.Arguments{
		"未知动作": {"id": "site", "action": "reboot"},
		"缺少动作": {"id": "site"},
		"缺少项目": {"action": "start"},
	} {
		if err := power.Parameters.Validate(args); err == nil {
			t.Fatalf("%s应被参数校验拒绝：%v", name, args)
		}
	}
}
