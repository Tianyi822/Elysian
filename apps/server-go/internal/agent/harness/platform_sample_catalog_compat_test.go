package harness

import (
	"bytes"
	"encoding/json"
	"testing"

	hstate "elysian/server/internal/agent/harness/state"
	"elysian/server/internal/agent/tools"
)

func TestLegacyPlatformSampleCatalog(t *testing.T) {
	var descriptor tools.PublicSchema
	if err := json.Unmarshal(frozenPlatformSampleV2, &descriptor); err != nil {
		t.Fatal(err)
	}
	encoded, err := json.Marshal(descriptor)
	if err != nil || !bytes.Equal(encoded, bytes.TrimSpace(frozenPlatformSampleV2)) ||
		hstate.DigestJSON(descriptor) != frozenPlatformSampleDigest {
		t.Fatalf("Go descriptor does not round-trip the exact Rust descriptor: %s", encoded)
	}
	params, err := json.Marshal(descriptor.Parameters)
	if err != nil {
		t.Fatal(err)
	}
	current := tools.PublicSchema{Name: descriptor.Name, Metadata: tools.Metadata{Domain: "platform", Action: "sample", Effect: "read", Version: "1", ReadOnly: true}}
	base := Operation{ArgumentsJSON: `{}`, Capability: Capability{
		Name: descriptor.Name, Description: descriptor.Description, Source: "builtin",
		ReadOnly: true, Metadata: descriptor.Metadata, Parameters: params,
		CatalogDigest: frozenPlatformSampleDigest,
	}}
	for _, args := range []string{`{}`, `{"scope":"process"}`, `{"scope":"host"}`, `{"scope":"both"}`} {
		base.ArgumentsJSON = args
		if !legacyPlatformSampleCatalogCompatible(base, current) {
			t.Fatalf("exact frozen descriptor rejected with %s", args)
		}
	}
	writable := current
	writable.Metadata.ReadOnly = false
	if legacyPlatformSampleCatalogCompatible(base, writable) {
		t.Fatal("accepted a writable replacement")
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
			if legacyPlatformSampleCatalogCompatible(op, current) {
				t.Fatal("changed catalog or arguments accepted")
			}
		})
	}
}
