package database

import (
	"strings"
	"testing"

	"elysian/server/internal/agent/tools"
	domain "elysian/server/internal/database"
)

func TestRetiredDatabaseToolsAreUnregistered(t *testing.T) {
	runtime, err := tools.NewRuntime(t.Context(), Plugin(Deps{Facade: &domain.AgentFacade{}}, Config{}))
	if err != nil {
		t.Fatal(err)
	}
	defer runtime.Close(t.Context())
	if schemas := runtime.Schemas(); len(schemas) != 6 {
		t.Fatalf("数据库只应注册六项当前工具，实际 %d", len(schemas))
	}
	for _, name := range []string{
		"database_list", "database_metadata", "database_metrics", "database_discover", "database_create", "database_reconcile",
		"database_remove", "database_container_remove", "database_start", "database_stop", "database_task_status", "database_task_logs", "database_task_cancel",
	} {
		if _, err := runtime.Execute(t.Context(), name, nil); err == nil || !strings.Contains(err.Error(), "未注册") {
			t.Errorf("%s 应在查找入口时拒绝，实际 %v", name, err)
		}
	}
}
