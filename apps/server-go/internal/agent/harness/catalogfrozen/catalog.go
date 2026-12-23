// Package catalogfrozen 验证已发布的内置工具定义。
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
	"database_create", "database_discover", "database_instance_check",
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

// Compatible 识别已固定的操作是否兼容经过审查的当前
// handler。生产调用方会另行检查实时定义摘要。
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
	// 网站工具只兼容经审核的两端完整摘要。上面的旧 schema 校验阻止向旧审批注入新增参数。
	switch c.Name {
	case "website_deployment_submit":
		return (c.CatalogDigest == "db88711dd953e711cd475687720c6acb11395d2329f6d58c14c1981fd1906d0a" ||
			c.CatalogDigest == "c19fa4e2ba187bfced1ac3a4a0d9e3fd022558b4d6765dff4d35b3ca3c12a8c6") &&
			state.DigestJSON(current) == "c7e7b52ad679fac9a0e0e6dd0432372367361e3054e575ee99ad8a99177759f3"
	case "website_access_set":
		// v1、v2 的审批都要求直连显式传空域名；v3 起直连可省略，旧审批的原始参数仍按冻结 schema 校验。
		return (c.CatalogDigest == "3b21271e85bff2fc0634c81177a5a74631b5a9fb59a43462f8a787b9b0b34586" ||
			c.CatalogDigest == "f34690391036ca8a1c65a518d13a1807e7c7a0d2f3235f87bb7fdc5be0dd2861") &&
			state.DigestJSON(current) == "a80ee916191a3b0c35d43b0d5a2152b0033891e2f51d20705b565438eb3d4d9a"
	case "website_deployments_list":
		return c.CatalogDigest == "5d803d88a5734c175c34a24a8e83f8b46d2f8dd098af2c0c000096de1dcca30a" &&
			state.DigestJSON(current) == "9244e19d50d024a8cfdebfffb2c3939957f0c354a0ab1f8fccd3c4538bf4eedf"
	case "website_logs":
		return c.CatalogDigest == "4819fbc80d448b5c0a0b3ac427e050d326131a48740569c91146de5bfa5916e3" &&
			state.DigestJSON(current) == "719f2e4282aeee66cf2f047d87395d21ef38a98c40c9affffeeb8b93dd638835"
	case "website_list":
		return c.CatalogDigest == "4de70b227bc98c75ed848a7cbdda60ff42708e1cec79663a3370b0df72454efb" &&
			state.DigestJSON(current) == "90e2242b3fd06e3331a701b90ff9f52dd4328190bc4eca0735349bb285f83e09"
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
	delete(root, "enum") // frozen.Parameters 由已保存的操作解码而来。
	digest := state.DigestJSON(frozen)
	return slices.ContainsFunc(templates, func(entry Historical) bool {
		return entry.Digest == digest && slices.Contains(entry.AcceptedCurrent, currentVersion)
	})
}
