package websites

import (
	"encoding/json"
	"strings"
	"testing"

	"elysian/server/internal/agent/harness/catalogfrozen"
	"elysian/server/internal/agent/harness/state"
	"elysian/server/internal/agent/tools"
	domain "elysian/server/internal/websites"
)

func TestDeploymentCatalogCompatibility(t *testing.T) {
	s := Service{deps: Deps{Facade: &domain.AgentFacade{}}}
	for _, d := range s.descriptors() {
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
				t.Fatalf("不兼容 %s v%s", old.Name, old.Metadata.Version)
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
		default:
			args := `{"id":"demo","deployment":{"name":"demo","requestId":"r","sourceId":"s","port":8080,"access":{"mode":"direct"},"config":{"candidateId":"c","target":"static","command":"","skipTests":true}}}`
			check(args, strings.Replace(args, `"skipTests":true`, `"skipTests":true,"spaFallback":true`, 1))
			old.Metadata.Version = "1"
			delete(properties, "healthCheck")
			check(args, strings.Replace(args, `"skipTests":true`, `"skipTests":true,"healthCheck":{"mode":"tcp"}`, 1))
		}
	}
}
