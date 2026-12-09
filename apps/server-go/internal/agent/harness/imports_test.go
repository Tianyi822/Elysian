package harness

import (
	"go/ast"
	"go/parser"
	"go/token"
	"path/filepath"
	"slices"
	"strconv"
	"strings"
	"testing"

	"elysian/server/internal/archguard"
)

func TestHarnessPackageDependencies(t *testing.T) {
	packages, err := archguard.List(archguard.Harness + "/...")
	if err != nil {
		t.Fatal(err)
	}
	for _, path := range []string{archguard.Harness, archguard.State, archguard.SessionStore, archguard.SQLite, archguard.Harness + "/skills", archguard.Harness + "/catalogfrozen"} {
		pkg, ok := packages[path]
		if !ok {
			t.Fatalf("缺少架构检查目标 %s", path)
		}
		for _, dep := range pkg.Deps {
			if archguard.DomainOf(dep) != "" || archguard.IsAssemblyOrEntry(dep) || dep == archguard.Harness {
				t.Errorf("%s 不得依赖 %s", path, dep)
			}
			if path != archguard.SQLite && (archguard.Within(dep, "database/sql") ||
				archguard.Within(dep, "modernc.org/sqlite") || archguard.Within(dep, archguard.SQLite)) {
				t.Errorf("%s 只能依赖持久化契约，不能引用 %s", path, dep)
			}
			if path == archguard.Harness+"/skills" && strings.HasPrefix(dep, archguard.Internal) {
				t.Errorf("skills 是叶子包，不能引用 %s", dep)
			}
		}
	}

	bridge := packages[archguard.Harness+"/toolbridge"]
	for _, dep := range bridge.Imports {
		if strings.HasPrefix(dep, archguard.Module) && dep != archguard.Agent+"kardia" &&
			dep != archguard.Agent+"toolmeta" && dep != archguard.Tools &&
			dep != archguard.Tools+"/docker" && dep != archguard.Internal+"seam" {
			t.Errorf("toolbridge 不得直接构造域或装配宿主：%s", dep)
		}
	}
	for _, dep := range bridge.Deps {
		if domain := archguard.DomainOf(dep); archguard.IsAssemblyOrEntry(dep) ||
			domain != "" && domain != archguard.Internal+"docker" {
			t.Errorf("toolbridge 出现越界传递依赖：%s", dep)
		}
	}
}

// These fixtures exercise real domain behavior through the Harness entry points.
var testDomainImports = map[string][]string{
	"catalog_frozen_test.go":                  {"containerapps", "database", "files", "platform", "security"},
	"agent_http_integration_test.go":          {"files", "security"},
	"docker_catalog_test.go":                  {"docker"},
	"docker_lifecycle_business_error_test.go": {"docker"},
	"platform_authorization_test.go":          {"database"},
}

func allowedHarnessTestImport(filename, dep string) bool {
	if domain := archguard.DomainOf(dep); domain != "" {
		return dep == domain && slices.Contains(testDomainImports[filename], strings.TrimPrefix(dep, archguard.Internal))
	}
	return !archguard.IsAssemblyOrEntry(dep)
}

func TestHarnessTestDependencies(t *testing.T) {
	packages, err := archguard.List(archguard.Harness)
	if err != nil {
		t.Fatal(err)
	}
	for _, path := range packages[archguard.Harness].TestFiles() {
		file, err := parser.ParseFile(token.NewFileSet(), path, nil, parser.ImportsOnly)
		if err != nil {
			t.Fatal(err)
		}
		for _, spec := range file.Imports {
			dep, err := strconv.Unquote(spec.Path.Value)
			if err != nil {
				t.Fatal(err)
			}
			if !allowedHarnessTestImport(filepath.Base(path), dep) {
				t.Errorf("%s 有未登记的测试依赖 %s", filepath.Base(path), dep)
			}
		}
	}
}

func TestHarnessTestDependencyExceptionsAreFileScoped(t *testing.T) {
	if allowedHarnessTestImport("new_test.go", archguard.Internal+"docker") ||
		allowedHarnessTestImport("docker_catalog_test.go", archguard.Internal+"files") ||
		!allowedHarnessTestImport("docker_catalog_test.go", archguard.Internal+"docker") {
		t.Fatal("测试依赖豁免必须匹配已登记的文件和域")
	}
}

func TestCatalogAssertionsOnlyInAdapter(t *testing.T) {
	files, err := filepath.Glob("*.go")
	if err != nil {
		t.Fatal(err)
	}
	for _, path := range files {
		if strings.HasSuffix(path, "_test.go") {
			continue
		}
		positions := token.NewFileSet()
		file, err := parser.ParseFile(positions, path, nil, 0)
		if err != nil {
			t.Fatal(err)
		}
		ast.Inspect(file, func(node ast.Node) bool {
			assertion, ok := node.(*ast.TypeAssertExpr)
			if !ok {
				return true
			}
			pointer, ok := assertion.Type.(*ast.StarExpr)
			if !ok {
				return true
			}
			if name, ok := pointer.X.(*ast.Ident); ok && name.Name == "Extensions" {
				t.Errorf("%s: 通过 AgentCatalog 使用扩展能力", positions.Position(assertion.Pos()))
			}
			return true
		})
	}
}
