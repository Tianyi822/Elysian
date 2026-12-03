package mcp

import (
	"encoding/json"
	"fmt"
	"os"
	"path/filepath"
	"testing"
)

func TestRustMCPFixture(t *testing.T) {
	path := filepath.Join(t.TempDir(), "mcp-servers.json")
	store, err := Open(path)
	if err != nil {
		t.Fatal(err)
	}
	credential := "fixture-secret"
	server, err := store.Create(Input{
		Name: "fixture", Transport: "streamable-http", Active: true,
		URL: "https://example.test/mcp", Credential: &credential,
	})
	if err != nil {
		t.Fatal(err)
	}
	tool := func(name string) Tool {
		return Tool{Name: name, InputSchema: json.RawMessage(`{"type":"object"}`)}
	}
	_, err = store.SaveCatalog(server.ID, server.Revision, Catalog{
		ProtocolVersion: ProtocolVersion, Capabilities: Capabilities{Tools: true},
		Tools: []Tool{tool("zeta"), tool("alpha")}, Resources: []Resource{}, Prompts: []Prompt{},
	})
	if err != nil {
		t.Fatal(err)
	}
	raw, err := os.ReadFile(path)
	if err != nil {
		t.Fatal(err)
	}
	fmt.Println(string(raw))
}
