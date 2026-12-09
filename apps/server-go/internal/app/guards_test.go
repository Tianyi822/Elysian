package app

import (
	"go/ast"
	"go/parser"
	"go/token"
	"path/filepath"
	"strconv"
	"strings"
	"testing"

	"elysian/server/internal/archguard"
)

func TestPackageLayers(t *testing.T) {
	packages, err := archguard.List(archguard.Module + "...")
	if err != nil {
		t.Fatal(err)
	}
	for path, pkg := range packages {
		role := archguard.RoleOf(path)
		if strings.HasPrefix(path, archguard.Internal) && role == "" {
			t.Errorf("内部包 %s 未登记架构角色", path)
		}
		for _, dep := range pkg.Imports {
			if invalidAppImport(path, dep) || archguard.RoleOf(dep) == archguard.TestSupport {
				t.Errorf("生产包 %s 不得直接导入 %s", path, dep)
			}
			if path == archguard.Internal+"panel" && invalidPanelImport(dep) {
				t.Errorf("panel 必须通过注入的 Agent 契约访问运行记录，不能依赖 %s", dep)
			}
		}
		for _, imports := range [][]string{pkg.TestImports, pkg.XTestImports} {
			for _, dep := range imports {
				if invalidAppImport(path, dep) {
					t.Errorf("测试包 %s 不得直接导入装配层 %s", path, dep)
				}
			}
		}
		if role != archguard.Domain && role != archguard.Public {
			continue
		}
		for _, dep := range pkg.Deps {
			if domain := archguard.DomainOf(dep); domain != "" && domain != archguard.DomainOf(path) {
				t.Errorf("%s %s 依赖了业务域 %s", role, path, dep)
			}
		}
	}
}

func invalidAppImport(path, dep string) bool {
	return archguard.Within(dep, archguard.App) && !strings.HasPrefix(path, archguard.Module+"cmd/")
}

func invalidPanelImport(dep string) bool {
	return archguard.Within(dep, "database/sql") || archguard.Within(dep, "modernc.org/sqlite") ||
		strings.HasPrefix(dep, archguard.Agent) && dep != archguard.SessionStore
}

func TestPackageLayersRejectViolations(t *testing.T) {
	if archguard.RoleOf(archguard.Harness+"/unregistered") != "" {
		t.Fatal("新增子包须单独登记")
	}
	if !invalidAppImport(archguard.Agent+"unauthorized", archguard.App) ||
		invalidAppImport(archguard.Module+"cmd/elysian", archguard.App) {
		t.Fatal("仅入口包可导入装配层")
	}
	if !invalidPanelImport(archguard.Agent+"recovery") || !invalidPanelImport(archguard.SQLite) ||
		!invalidPanelImport("database/sql") || invalidPanelImport(archguard.SessionStore) {
		t.Fatal("面板的 Agent 依赖须限于会话存储契约")
	}
}

func TestPanelUsesInspectorForAgentStorageLayout(t *testing.T) {
	files, err := filepath.Glob("../panel/*.go")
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
			literal, ok := node.(*ast.BasicLit)
			if !ok || literal.Kind != token.STRING {
				return true
			}
			value, err := strconv.Unquote(literal.Value)
			if err != nil {
				t.Fatal(err)
			}
			if strings.Contains(value, "harness.sqlite") || strings.Contains(value, "agent-records") {
				t.Errorf("%s: 面板必须通过 Inspector 获取 Agent 存储布局", positions.Position(literal.Pos()))
			}
			return true
		})
	}
}
