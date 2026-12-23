package websites

import (
	"sort"
	"strings"
	"testing"

	"elysian/server/internal/agent/tools"
)

func propertyNames(schema tools.Schema) string {
	names := make([]string, 0, len(schema.Properties))
	for name := range schema.Properties {
		names = append(names, name)
	}
	sort.Strings(names)
	return strings.Join(names, ",")
}

func TestWebsiteDeploymentResumeDescriptor(t *testing.T) {
	s := Service{}
	var resume *tools.Descriptor
	for _, d := range s.descriptors(true) {
		if d.Name == "website_deployment_resume" {
			copy := d
			resume = &copy
		}
	}
	if resume == nil {
		t.Fatal("未登记 website_deployment_resume")
	}
	m := resume.Metadata
	if m.Domain != "website" || m.Action != "resume" || m.Effect != "write" || m.Exposure != "agent" || m.ReadOnly || !m.Async || m.Version != "1" || m.ResourceType != "website" || m.ResourceKeyArgument != "id" || m.TaskDomain != "website" || m.TaskIDArgument != "taskId" || m.TaskRequestArgument != "requestId" {
		t.Fatalf("元数据不符：%+v", m)
	}
	if strings.Join(resume.Parameters.Required, ",") != "id,taskId,requestId,config" {
		t.Fatalf("必填参数不符：%v", resume.Parameters.Required)
	}
	config := resume.Parameters.Properties["config"]
	if strings.Join(config.Required, ",") != "artifact" || propertyNames(config) != "artifact,command,entry" {
		t.Fatalf("续跑只允许补充产物、入口与启动命令：%+v", config)
	}
	valid := tools.Arguments{"id": "site", "taskId": "task", "requestId": "request", "config": map[string]any{"artifact": "dist", "command": "npm start"}}
	if err := resume.Parameters.Validate(valid); err != nil {
		t.Fatalf("合法续跑参数被拒：%v", err)
	}
	for name, args := range map[string]tools.Arguments{
		"缺少产物":   {"id": "site", "taskId": "task", "requestId": "request", "config": map[string]any{}},
		"改构建步骤":  {"id": "site", "taskId": "task", "requestId": "request", "config": map[string]any{"artifact": "dist", "buildSteps": []any{"make"}}},
		"缺少请求身份": {"id": "site", "taskId": "task", "config": map[string]any{"artifact": "dist"}},
	} {
		if err := resume.Parameters.Validate(args); err == nil {
			t.Fatalf("%s应被参数校验拒绝：%v", name, args)
		}
	}
}
