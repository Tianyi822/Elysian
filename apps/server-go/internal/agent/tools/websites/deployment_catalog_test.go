package websites

import (
	"encoding/json"
	"strings"
	"testing"

	"elysian/server/internal/agent/harness/catalogfrozen"
	"elysian/server/internal/agent/harness/state"
	"elysian/server/internal/agent/tools"
)

// v3 之前的访问切换说明。重建已发布的 v1／v2 摘要时必须逐字还原。
const websiteAccessSetDescriptionBeforeV3 = "审批后切换直连或域名访问；只复用管理员已配置且适用于目标域名的证书，不接受密钥原文"

func TestDeploymentCatalogCompatibility(t *testing.T) {
	s := Service{}
	for _, d := range s.descriptors(true) {
		if d.Name != "website_deployment_submit" && d.Name != "website_access_set" && d.Name != "website_list" {
			continue
		}
		current := d.Public()
		raw, err := json.Marshal(current)
		if err != nil {
			t.Fatal(err)
		}
		var old tools.PublicSchema
		if err = json.Unmarshal(raw, &old); err != nil {
			t.Fatal(err)
		}

		old.Metadata.Version = "1"
		properties, _ := old.Parameters["properties"].(map[string]any)
		switch d.Name {
		case "website_list":
		case "website_access_set":
			delete(properties, "port")
			old.Description, old.Parameters["required"] = websiteAccessSetDescriptionBeforeV3, []string{"id", "mode", "domain"}
		default:
			old.Metadata.Version = "2"
			deployment := properties["deployment"].(map[string]any)
			deployment["required"] = []string{"sourceId", "requestId", "name", "port", "access", "config"}
			properties = deployment["properties"].(map[string]any)
			delete(properties["port"].(map[string]any), "description")
			properties = properties["config"].(map[string]any)["properties"].(map[string]any)
			delete(properties, "spaFallback")
			properties["healthCheck"].(map[string]any)["description"] = "可选就绪检查。新站默认 TCP，更新省略时继承当前版本。HTTP 检查失败时恢复上一版本。"
		}
		check := func(args, modified string) {
			t.Helper()
			parameters, err := json.Marshal(old.Parameters)
			if err != nil {
				t.Fatal(err)
			}
			op := state.Operation{ArgumentsJSON: args, Capability: state.Capability{
				Name: old.Name, Description: old.Description, ReadOnly: old.Metadata.ReadOnly, Metadata: old.Metadata, Source: "builtin", Parameters: parameters, CatalogDigest: state.DigestJSON(old),
			}}
			if !catalogfrozen.Compatible(op, current, false) {
				t.Fatalf("不兼容 %s v%s（当前摘要 %s）", old.Name, old.Metadata.Version, state.DigestJSON(current))
			}
			op.ArgumentsJSON = modified
			if catalogfrozen.Compatible(op, current, false) {
				t.Fatal("旧审批不可使用新增参数")
			}
		}
		switch d.Name {
		case "website_list":
			check(`{}`, `{"port":123}`)
		case "website_access_set":
			check(`{"id":"a","mode":"direct","domain":""}`, `{"id":"a","mode":"direct","domain":"","port":123}`)
			// v2 增加了可选端口，但仍要求直连显式传空域名；旧审批不得用于 v3 才允许的省略写法。
			if err := json.Unmarshal(raw, &old); err != nil {
				t.Fatal(err)
			}
			old.Metadata.Version, old.Description, old.Parameters["required"] = "2", websiteAccessSetDescriptionBeforeV3, []string{"id", "mode", "domain"}
			check(`{"id":"a","mode":"direct","domain":""}`, `{"id":"a","mode":"direct"}`)
		default:
			args := `{"id":"demo","deployment":{"name":"demo","requestId":"r","sourceId":"s","port":8080,"access":{"mode":"direct"},"config":{"candidateId":"c","target":"static","command":"","skipTests":true}}}`
			check(args, strings.Replace(args, `"skipTests":true`, `"skipTests":true,"spaFallback":true`, 1))
			old.Metadata.Version = "1"
			delete(properties, "healthCheck")
			check(args, strings.Replace(args, `"skipTests":true`, `"skipTests":true,"healthCheck":{"mode":"tcp"}`, 1))
		}
	}
}

func TestWebsiteFrozenReadCompatibility(t *testing.T) {
	for _, tc := range []struct{ name, description, invalid string }{
		{"website_deployments_list", "读取网站项目部署任务摘要", "{}"},
		{"website_logs", "读取网站当前与上一版本的结构化日志状态，应用自由输出不进入模型", `{"id":"a","unknown":true}`},
	} {
		t.Run(tc.name, func(t *testing.T) {
			d := websiteDescriptor(t, tc.name)
			current := d.Public()
			d.Metadata.Version, d.Description = "1", tc.description
			d.Parameters.Required = []string{"id"}
			old := d.Public()
			parameters, _ := json.Marshal(old.Parameters)
			op := state.Operation{ArgumentsJSON: `{"id":"a"}`, Capability: state.Capability{
				Name: old.Name, Description: old.Description, ReadOnly: true, Metadata: old.Metadata, Source: "builtin", Parameters: parameters, CatalogDigest: state.DigestJSON(old),
			}}
			if !catalogfrozen.Compatible(op, current, false) {
				t.Fatalf("旧目录 %s 与当前目录 %s 不兼容", op.Capability.CatalogDigest, state.DigestJSON(current))
			}
			op.ArgumentsJSON = tc.invalid
			if catalogfrozen.Compatible(op, current, false) {
				t.Fatal("旧快照必须按原参数范围校验")
			}
		})
	}
}
