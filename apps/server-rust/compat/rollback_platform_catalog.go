// Copied into the frozen Go archive only for emergency rollback builds.
package harness

import (
	_ "embed"
	"encoding/json"

	hstate "elysian/server/internal/agent/harness/state"
	"elysian/server/internal/agent/mcp"
	"elysian/server/internal/agent/tools"
)

//go:embed rust_platform_sample_v2.json
var rustPlatformSampleV2 []byte

const rustPlatformSampleDigest = "392d76381a3d54ca87777c597141c56080d42a13c33be2cb03bb9939518b0488"

func rustPlatformCatalogCompatible(operation Operation, current tools.PublicSchema) bool {
	frozen := operation.Capability
	if continuousPolicies != "freeze" || current.Name != "platform_sample" ||
		frozen.Name != current.Name || frozen.Source != "builtin" || !frozen.ReadOnly ||
		frozen.CatalogDigest != rustPlatformSampleDigest {
		return false
	}
	var expected tools.PublicSchema
	if err := json.Unmarshal(rustPlatformSampleV2, &expected); err != nil {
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
	return hstate.DigestJSON(expected) == rustPlatformSampleDigest &&
		mcp.Validate(frozen.Parameters, json.RawMessage(operation.ArgumentsJSON)) == nil
}
