package harness

import (
	"encoding/json"
	"fmt"
	"testing"

	hstate "elysian/server/internal/agent/harness/state"
	"elysian/server/internal/agent/tools"
)

func TestRustDockerObservationCatalog(t *testing.T) {
	type entry struct {
		Schema        json.RawMessage `json:"schema"`
		CatalogDigest string          `json:"catalogDigest"`
	}
	add := func(list []entry, schema tools.PublicSchema) []entry {
		raw, err := json.Marshal(schema)
		if err != nil {
			t.Fatal(err)
		}
		return append(list, entry{raw, hstate.DigestJSON(schema)})
	}
	inspect := currentSchemaByName(t, "docker_container_inspect")
	logs := currentSchemaByName(t, "docker_container_logs")
	registry := currentSchemaByName(t, "docker_registry_list")
	schemas := add(add(add(nil, inspect), logs), registry)
	for _, name := range []string{"docker_registry_probe", "registry_host_check", "docker_image_search", "docker_image_tags"} {
		schemas = add(schemas, currentSchemaByName(t, name))
	}
	previous := func(schema tools.PublicSchema, restore func(tools.PublicSchema) (tools.PublicSchema, bool)) tools.PublicSchema {
		t.Helper()
		old, ok := restore(schema)
		if !ok {
			t.Fatalf("无法还原 %s v%s", schema.Name, schema.Metadata.Version)
		}
		schemas = add(schemas, old)
		return old
	}
	previous(logs, restoreHostScopeSchema)
	v4 := previous(inspect, restoreHostScopeSchema)
	v3 := previous(v4, restoreRetiredDatabaseSchema)
	previous(v3, previousDockerReceiptSchema)
	v1, _ := previousDockerReceiptSchema(v3)
	delete(v1.Parameters["properties"].(map[string]any), "database")
	v1.Metadata.Version = "1"
	op := frozenOperation(v1, `{"id":"fixture"}`)
	if !legacyDockerContainerCatalogCompatible(op, inspect) {
		t.Fatal("inspect v1 与冻结 Go 派发校验不兼容")
	}
	schemas = add(schemas, v1)
	raw, err := json.Marshal(schemas)
	if err != nil {
		t.Fatal(err)
	}
	fmt.Printf("docker-observation-catalog %s\n", raw)
}
