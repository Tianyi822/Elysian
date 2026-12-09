package tools

import (
	"slices"
	"strings"
	"testing"

	"elysian/server/internal/archguard"
)

func TestToolPackageDependencies(t *testing.T) {
	packages, err := archguard.List(archguard.Tools + "/...")
	if err != nil {
		t.Fatal(err)
	}
	for path := range archguard.Capabilities {
		if _, ok := packages[path]; !ok {
			t.Errorf("登记的能力包 %s 不存在", path)
		}
	}
	for path, pkg := range packages {
		rule, registered := archguard.Capabilities[path]
		if path != archguard.Tools && !registered {
			t.Errorf("能力包 %s 未登记对应的业务域和依赖", path)
		}
		if rule.RequireTests && len(pkg.TestGoFiles)+len(pkg.XTestGoFiles) == 0 {
			t.Errorf("能力包 %s 缺少契约测试", path)
		}
		for _, dep := range pkg.Imports {
			if !allowedToolImport(path, dep, rule) {
				t.Errorf("%s 有未登记的直接依赖 %s", path, dep)
			}
		}
		for _, dep := range pkg.Deps {
			if !allowedToolDependency(path, dep, rule) {
				t.Errorf("%s 有越界传递依赖 %s", path, dep)
			}
		}
	}
}

func allowedToolImport(path, dep string, rule archguard.CapabilityRule) bool {
	if !strings.HasPrefix(dep, archguard.Module) {
		return true
	}
	if archguard.RoleOf(dep) == archguard.Public || archguard.Within(dep, archguard.Agent+"kardia") {
		return true
	}
	return path != archguard.Tools && (dep == archguard.Tools ||
		rule.Domain != "" && archguard.Within(dep, rule.Domain) || slices.Contains(rule.AgentImports, dep))
}

func allowedToolDependency(path, dep string, rule archguard.CapabilityRule) bool {
	if archguard.IsAssemblyOrEntry(dep) {
		return false
	}
	if domain := archguard.DomainOf(dep); domain != "" {
		return domain == rule.Domain
	}
	if archguard.Within(dep, archguard.Harness) {
		// The injected store contract uses state, model, and workspace types.
		return path == archguard.Tools+"/panel" && (dep == archguard.SessionStore || dep == archguard.State ||
			dep == archguard.Harness+"/model" || dep == archguard.Harness+"/workspace")
	}
	return true
}

func TestToolsRejectReverseDependencies(t *testing.T) {
	panelPath := archguard.Tools + "/panel"
	panel := archguard.Capabilities[panelPath]
	if !allowedToolDependency(panelPath, archguard.SessionStore, panel) ||
		!allowedToolDependency(panelPath, archguard.State, panel) ||
		allowedToolImport(panelPath, archguard.SessionStore, panel) ||
		allowedToolDependency(panelPath, archguard.Harness, panel) ||
		allowedToolDependency(panelPath, archguard.SQLite, panel) ||
		allowedToolDependency(archguard.Tools+"/docker", archguard.SessionStore, archguard.Capabilities[archguard.Tools+"/docker"]) {
		t.Fatal("只允许 tools/panel 经所属域传递使用持久化契约")
	}
}
