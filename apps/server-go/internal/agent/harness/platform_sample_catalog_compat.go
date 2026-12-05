package harness

import (
	_ "embed"
	"encoding/json"

	hstate "elysian/server/internal/agent/harness/state"
	"elysian/server/internal/agent/mcp"
	"elysian/server/internal/agent/tools"
)

//go:embed platform_sample_v2_frozen.json
var frozenPlatformSampleV2 []byte

const frozenPlatformSampleDigest = "392d76381a3d54ca87777c597141c56080d42a13c33be2cb03bb9939518b0488"

// Retain the exact read-only descriptor recorded by the previous backend.
// New runs continue to use the current Go descriptor.
func legacyPlatformSampleCatalogCompatible(operation Operation, current tools.PublicSchema) bool {
	frozen := operation.Capability
	if current.Name != "platform_sample" || !current.Metadata.ReadOnly || current.Metadata.Domain != "platform" ||
		current.Metadata.Action != "sample" || current.Metadata.Effect != "read" ||
		frozen.Name != current.Name || frozen.Source != "builtin" || !frozen.ReadOnly ||
		frozen.CatalogDigest != frozenPlatformSampleDigest {
		return false
	}
	var expected tools.PublicSchema
	if err := json.Unmarshal(frozenPlatformSampleV2, &expected); err != nil {
		return false
	}
	if frozen.Description != expected.Description || frozen.Metadata != expected.Metadata {
		return false
	}
	var parameters map[string]any
	if err := json.Unmarshal(frozen.Parameters, &parameters); err != nil {
		return false
	}
	expected.Parameters = parameters
	return hstate.DigestJSON(expected) == frozenPlatformSampleDigest &&
		mcp.Validate(frozen.Parameters, json.RawMessage(operation.ArgumentsJSON)) == nil
}
