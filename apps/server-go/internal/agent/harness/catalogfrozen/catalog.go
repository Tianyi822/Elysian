package catalogfrozen

import (
	_ "embed"
	"encoding/json"
	"fmt"
	"maps"
	"slices"

	"elysian/server/internal/agent/harness/state"
	"elysian/server/internal/agent/tools"
)

type Definition struct {
	Digest string             `json:"digest"`
	Schema tools.PublicSchema `json:"schema"`
}

//go:embed live.json
var liveJSON []byte

var published, loadErr = load()

func load() (map[string]Definition, error) {
	var live map[string]Definition
	if err := json.Unmarshal(liveJSON, &live); err != nil {
		return nil, err
	}
	for name, entry := range live {
		if name == "" || entry.Schema.Name != name || entry.Schema.Metadata.Exposure != "agent" ||
			entry.Schema.Metadata.Version == "" || entry.Digest != state.DigestJSON(entry.Schema) {
			return live, fmt.Errorf("invalid live definition %s", name)
		}
	}
	return live, nil
}

func Names() []string { return slices.Sorted(maps.Keys(published)) }

// Published 供恢复旧 Run 时过滤展示与搜索结果。执行前仍需核对完整的固定定义与实际处理器。
func Published(name, digest string) bool {
	return loadErr == nil && digest != "" && published[name].Digest == digest
}

func ValidateCurrent(current tools.PublicSchema) error {
	if loadErr != nil {
		return fmt.Errorf("加载冻结目录失败: %w", loadErr)
	}
	expected, found := published[current.Name]
	if !found {
		return fmt.Errorf("%s 尚未登记当前定义", current.Name)
	}
	if actual := state.DigestJSON(current); actual != expected.Digest {
		return fmt.Errorf("%s 当前目录未登记（预期 %s，实际 %s）", current.Name, expected.Digest, actual)
	}
	return nil
}

func MatchesCurrent(operation state.Operation, current tools.PublicSchema) bool {
	c := operation.Capability
	if c.Source != "builtin" || c.Name != current.Name || c.ReadOnly != current.Metadata.ReadOnly ||
		c.CatalogDigest == "" || c.CatalogDigest != state.DigestJSON(current) {
		return false
	}
	return operationDigest(c) == c.CatalogDigest
}

func operationDigest(c state.Capability) string {
	frozen := tools.PublicSchema{Name: c.Name, Description: c.Description, Metadata: c.Metadata}
	if json.Unmarshal(c.Parameters, &frozen.Parameters) != nil || frozen.Parameters == nil {
		return ""
	}
	return state.DigestJSON(frozen)
}
