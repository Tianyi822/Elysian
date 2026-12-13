package main

import (
	"strings"
	"testing"

	"elysian/server/internal/archguard"
)

func TestWatcherDependencies(t *testing.T) {
	path := archguard.Module + "cmd/docker-firewall"
	packages, err := archguard.List(path)
	if err != nil {
		t.Fatal(err)
	}
	deps := packages[path].Deps
	if len(deps) == 0 {
		t.Fatal("没有取得守护程序依赖")
	}
	for _, dep := range deps {
		switch dep {
		case archguard.Internal + "firewall/dockerpolicy", archguard.Internal + "shared/systemcmd", archguard.Internal + "atomicfile":
			continue
		}
		if strings.Contains(strings.Split(dep, "/")[0], ".") || strings.HasPrefix(dep, archguard.Module) ||
			archguard.Within(dep, "database/sql") || archguard.Within(dep, "net/http") || archguard.Within(dep, "embed") {
			t.Errorf("守护程序引入了非必要依赖 %s", dep)
		}
	}
}
