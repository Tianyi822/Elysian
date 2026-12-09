// Package catalogfrozen verifies published built-in tool definitions.
package catalogfrozen

import (
	_ "embed"
	"encoding/json"
	"fmt"
	"path/filepath"
	"slices"

	"elysian/server/internal/agent/harness/state"
	"elysian/server/internal/agent/mcp"
	"elysian/server/internal/agent/tools"
)

type Definition struct {
	Digest string             `json:"digest"`
	Schema tools.PublicSchema `json:"schema"`
}

type Historical struct {
	Definition
	AcceptedCurrent []string `json:"acceptedCurrent"`
}

var governed = []string{
	"app_workspace_write", "database_create", "database_discover", "database_instance_check",
	"docker_container_create_service", "docker_container_exec", "docker_container_inspect",
	"docker_container_logs", "docker_container_power", "docker_container_remove",
	"docker_container_restart", "docker_container_start", "docker_container_stop",
	"file_copy", "file_delete", "file_list", "file_move", "file_read", "file_write", "platform_sample",
}

//go:embed live.json
var liveJSON []byte

//go:embed history.json
var historyJSON []byte

//go:embed file_templates.json
var fileTemplatesJSON []byte

type catalog struct {
	live      map[string]Definition
	history   map[string]Historical
	templates map[string][]Historical
}

var published, loadErr = load()

func load() (catalog, error) {
	var c catalog
	if err := json.Unmarshal(liveJSON, &c.live); err != nil {
		return c, err
	}
	var history []Historical
	if err := json.Unmarshal(historyJSON, &history); err != nil {
		return c, err
	}
	var templates []Historical
	if err := json.Unmarshal(fileTemplatesJSON, &templates); err != nil {
		return c, err
	}
	c.history = make(map[string]Historical, len(history))
	for _, entry := range history {
		key := entry.Schema.Name + "\x00" + entry.Digest
		if !valid(entry) || c.history[key].Digest != "" {
			return c, fmt.Errorf("invalid or duplicate frozen definition %s@%s", entry.Schema.Name, entry.Digest)
		}
		c.history[key] = entry
	}
	c.templates = make(map[string][]Historical)
	for _, entry := range templates {
		if !valid(entry) || entry.Schema.Metadata.Domain != "files" || entry.Schema.Metadata.ResourceKeyArgument != "root" || find(c.templates[entry.Schema.Name], entry.Digest) {
			return c, fmt.Errorf("invalid or duplicate file template %s@%s", entry.Schema.Name, entry.Digest)
		}
		c.templates[entry.Schema.Name] = append(c.templates[entry.Schema.Name], entry)
	}
	for _, name := range governed {
		entry := c.live[name]
		if entry.Schema.Name != name || entry.Schema.Metadata.Version == "" || entry.Digest != state.DigestJSON(entry.Schema) {
			return c, fmt.Errorf("invalid live definition %s", name)
		}
	}
	if len(c.live) != len(governed) {
		return c, fmt.Errorf("live definitions do not match the governed tools")
	}
	return c, nil
}

func valid(entry Historical) bool {
	return Governed(entry.Schema.Name) && entry.Schema.Metadata.Version != "" &&
		entry.Digest == state.DigestJSON(entry.Schema) && len(entry.AcceptedCurrent) > 0 &&
		!slices.Contains(entry.AcceptedCurrent, "")
}

func find(entries []Historical, digest string) bool {
	return slices.ContainsFunc(entries, func(entry Historical) bool { return entry.Digest == digest })
}

func Governed(name string) bool { return slices.Contains(governed, name) }

func Names() []string { return slices.Clone(governed) }

func ValidateCurrent(current tools.PublicSchema) error {
	if !Governed(current.Name) {
		return nil
	}
	if loadErr != nil {
		return fmt.Errorf("加载冻结目录失败: %w", loadErr)
	}
	expected := published.live[current.Name]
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

// Compatible recognizes an already fixed operation against a reviewed current
// handler. The production caller separately checks the live definition digest.
func Compatible(operation state.Operation, current tools.PublicSchema, legacyAuthorization bool) bool {
	c := operation.Capability
	if loadErr != nil || c.Source != "builtin" || c.Name != current.Name || c.CatalogDigest == "" ||
		c.ReadOnly != c.Metadata.ReadOnly || c.ReadOnly != current.Metadata.ReadOnly {
		return false
	}
	frozen := tools.PublicSchema{Name: c.Name, Description: c.Description, Metadata: c.Metadata}
	if json.Unmarshal(c.Parameters, &frozen.Parameters) != nil || frozen.Parameters == nil ||
		state.DigestJSON(frozen) != c.CatalogDigest ||
		mcp.Validate(c.Parameters, json.RawMessage(operation.ArgumentsJSON)) != nil {
		return false
	}
	if entry, ok := published.history[c.Name+"\x00"+c.CatalogDigest]; ok {
		return entry.Schema.Name == c.Name && slices.Contains(entry.AcceptedCurrent, current.Metadata.Version)
	}
	templates := published.templates[c.Name]
	if !legacyAuthorization || len(templates) == 0 {
		return false
	}
	return compatibleFileTemplate(frozen, current.Metadata.Version, templates)
}

func compatibleFileTemplate(frozen tools.PublicSchema, currentVersion string, templates []Historical) bool {
	properties, _ := frozen.Parameters["properties"].(map[string]any)
	root, _ := properties["root"].(map[string]any)
	enum, ok := root["enum"].([]any)
	if !ok || len(enum) == 0 {
		return false
	}
	for _, item := range enum {
		path, ok := item.(string)
		if !ok || !filepath.IsAbs(path) || filepath.Clean(path) != path {
			return false
		}
	}
	delete(root, "enum") // frozen.Parameters was decoded from the saved operation.
	digest := state.DigestJSON(frozen)
	return slices.ContainsFunc(templates, func(entry Historical) bool {
		return entry.Digest == digest && slices.Contains(entry.AcceptedCurrent, currentVersion)
	})
}
