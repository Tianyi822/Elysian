package harness

import (
	"bytes"
	"encoding/json"
	"testing"

	hstate "elysian/server/internal/agent/harness/state"
	"elysian/server/internal/agent/tools"
)

func TestRustRollbackPlatformCatalog(t *testing.T) {
	if continuousPolicies != "freeze" {
		t.Fatal("rollback test requires a freeze build")
	}
	var descriptor tools.PublicSchema
	if err := json.Unmarshal(rustPlatformSampleV2, &descriptor); err != nil {
		t.Fatal(err)
	}
	encoded, err := json.Marshal(descriptor)
	if err != nil || !bytes.Equal(encoded, bytes.TrimSpace(rustPlatformSampleV2)) ||
		hstate.DigestJSON(descriptor) != rustPlatformSampleDigest {
		t.Fatalf("Go descriptor does not round-trip the exact Rust descriptor: %s", encoded)
	}
	params, err := json.Marshal(descriptor.Parameters)
	if err != nil {
		t.Fatal(err)
	}
	current := tools.PublicSchema{Name: descriptor.Name, Metadata: tools.Metadata{Version: "1"}}
	base := Operation{ArgumentsJSON: `{}`, Capability: Capability{
		Name: descriptor.Name, Description: descriptor.Description, Source: "builtin",
		ReadOnly: true, Metadata: descriptor.Metadata, Parameters: params,
		CatalogDigest: rustPlatformSampleDigest,
	}}
	for _, args := range []string{`{}`, `{"scope":"process"}`, `{"scope":"host"}`, `{"scope":"both"}`} {
		base.ArgumentsJSON = args
		if !rustPlatformCatalogCompatible(base, current) {
			t.Fatalf("exact frozen descriptor rejected with %s", args)
		}
	}
	for name, corrupt := range map[string]func(*Operation){
		"scope":     func(op *Operation) { op.ArgumentsJSON = `{"scope":"other"}` },
		"extra":     func(op *Operation) { op.ArgumentsJSON = `{"scope":"process","extra":true}` },
		"metadata":  func(op *Operation) { op.Capability.Metadata.ReadOnly = false },
		"schema":    func(op *Operation) { op.Capability.Parameters = json.RawMessage(`{"type":"object"}`) },
		"digest":    func(op *Operation) { op.Capability.CatalogDigest = "incorrect" },
		"source":    func(op *Operation) { op.Capability.Source = "mcp-tool" },
		"read-only": func(op *Operation) { op.Capability.ReadOnly = false },
	} {
		t.Run(name, func(t *testing.T) {
			op := base
			corrupt(&op)
			if rustPlatformCatalogCompatible(op, current) {
				t.Fatal("changed catalog or arguments accepted")
			}
		})
	}
}
