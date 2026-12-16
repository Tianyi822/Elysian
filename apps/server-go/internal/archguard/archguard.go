// Package archguard holds the package roles and Go metadata used by dependency tests.
package archguard

import (
	"encoding/json"
	"fmt"
	"io"
	"os/exec"
	"path/filepath"
	"strings"
)

const (
	Module       = "elysian/server/"
	Internal     = Module + "internal/"
	Agent        = Internal + "agent/"
	App          = Internal + "app"
	Harness      = Agent + "harness"
	State        = Harness + "/state"
	SessionStore = Harness + "/sessionstore"
	SQLite       = SessionStore + "/sqlite"
	Tools        = Agent + "tools"
)

type Role string

const (
	Domain       Role = "domain"
	Public       Role = "public"
	AgentPackage Role = "agent"
	Assembly     Role = "assembly"
	EntrySupport Role = "entry support"
	TestSupport  Role = "test support"
)

var packages = map[Role][]string{
	Domain: {
		"auth", "panel", "logs", "platform", "firewall", "firewall/dockerpolicy", "security", "files",
		"terminals", "docker", "containerapps", "database", "websites", "metrics",
	},
	Public: {
		"applog", "atomicfile", "config", "contract", "gateway", "jscompat", "middleware",
		"paths", "seam", "shared", "shared/randomid", "shared/systemcmd", "tasklog", "taskstore",
	},
	AgentPackage: {
		"agent/execution", "agent/execution/config", "agent/harness", "agent/harness/catalogfrozen", "agent/harness/model",
		"agent/harness/sessionstore", "agent/harness/sessionstore/sqlite", "agent/harness/skills",
		"agent/harness/state", "agent/harness/toolbridge", "agent/harness/worker", "agent/harness/workspace",
		"agent/jsonvalue", "agent/kardia", "agent/kardia/clock", "agent/mcp", "agent/recovery",
		"agent/toolmeta", "agent/tools", "agent/webfetch", "agent/hostexec",
	},
	Assembly:     {"app"},
	EntrySupport: {"cli", "cli/client", "cli/termui", "platformhelper"},
	TestSupport:  {"archguard", "testutil"},
}

type CapabilityRule struct {
	Domain       string
	AgentImports []string
	RequireTests bool
}

var Capabilities = map[string]CapabilityRule{
	Tools + "/hostexec":      {AgentImports: []string{Agent + "hostexec"}, RequireTests: true},
	Tools + "/containerapps": {Domain: Internal + "containerapps", RequireTests: true},
	Tools + "/database": {
		Domain:       Internal + "database",
		AgentImports: []string{Agent + "toolmeta"},
		RequireTests: true,
	},
	Tools + "/docker":   {Domain: Internal + "docker", RequireTests: true},
	Tools + "/files":    {Domain: Internal + "files", RequireTests: true},
	Tools + "/firewall": {Domain: Internal + "firewall", RequireTests: true},
	Tools + "/logs":     {Domain: Internal + "logs", RequireTests: true},
	Tools + "/panel":    {Domain: Internal + "panel", RequireTests: true},
	Tools + "/platform": {Domain: Internal + "platform", RequireTests: true},
	Tools + "/security": {Domain: Internal + "security", RequireTests: true},
	Tools + "/webfetch": {
		AgentImports: []string{Agent + "webfetch", Agent + "execution/config"},
		RequireTests: true,
	},
	Tools + "/websites": {Domain: Internal + "websites", RequireTests: true},
}

func Within(path, root string) bool {
	return path == root || strings.HasPrefix(path, root+"/")
}

func RoleOf(path string) Role {
	if _, ok := Capabilities[path]; ok {
		return AgentPackage
	}
	for role, names := range packages {
		for _, name := range names {
			if path == Internal+name {
				return role
			}
		}
	}
	return ""
}

func DomainOf(path string) string {
	for _, name := range packages[Domain] {
		if root := Internal + name; Within(path, root) {
			return root
		}
	}
	return ""
}

func IsAssemblyOrEntry(path string) bool {
	return Within(path, App) || Within(path, Module+"cmd")
}

type Package struct {
	ImportPath   string
	ForTest      string
	Imports      []string
	Deps         []string
	Dir          string
	TestGoFiles  []string
	XTestGoFiles []string
	TestImports  []string
	XTestImports []string
}

// List selects the real module packages from go list's JSON stream, skipping
// test binaries and the copies recompiled for in-package tests.
func List(patterns ...string) (map[string]Package, error) {
	const fields = "ImportPath,ForTest,Imports,Deps,Dir,TestGoFiles,XTestGoFiles,TestImports,XTestImports"
	cmd := exec.Command("go", append([]string{"list", "-test", "-json=" + fields}, patterns...)...)
	out, err := cmd.Output()
	if err != nil {
		if e, ok := err.(*exec.ExitError); ok {
			return nil, fmt.Errorf("go list %v: %w: %s", patterns, err, e.Stderr)
		}
		return nil, err
	}
	found := map[string]Package{}
	dec := json.NewDecoder(strings.NewReader(string(out)))
	for {
		var pkg Package
		if err := dec.Decode(&pkg); err != nil {
			if err == io.EOF {
				return found, nil
			}
			return nil, err
		}
		if pkg.ForTest == "" && !strings.HasSuffix(pkg.ImportPath, ".test") {
			found[pkg.ImportPath] = pkg
		}
	}
}

func (p Package) TestFiles() []string {
	files := make([]string, 0, len(p.TestGoFiles)+len(p.XTestGoFiles))
	for _, name := range p.TestGoFiles {
		files = append(files, filepath.Join(p.Dir, name))
	}
	for _, name := range p.XTestGoFiles {
		files = append(files, filepath.Join(p.Dir, name))
	}
	return files
}
