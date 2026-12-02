package database

import (
	"context"
	"database/sql"
	"os"
	"os/exec"
	"path/filepath"
	"testing"
)

func TestRustManagedSQLiteInteroperation(t *testing.T) {
	rust := os.Getenv("ELYSIAN_RUST_HTTP_TEST")
	if rust == "" {
		t.Skip("Rust HTTP test executable is required")
	}
	root := t.TempDir()
	service := newTestSqliteService(t, func(options *sqliteOptions) {
		options.DataDir = filepath.Join(root, "data", "sqlite")
		options.RegistryPath = filepath.Join(root, "config", "sqlite-databases.json")
	})
	ctx := context.Background()
	created, err := service.Create(ctx, "GoNotes")
	if err != nil {
		t.Fatal(err)
	}
	source, err := sql.Open("sqlite", created.FilePath)
	if err != nil {
		t.Fatal(err)
	}
	defer source.Close()
	if _, err = source.Exec(`PRAGMA journal_mode=WAL; PRAGMA wal_autocheckpoint=0;
		CREATE TABLE facts (id INTEGER, value TEXT); INSERT INTO facts VALUES (17, '冻结 Go 的 WAL');`); err != nil {
		t.Fatal(err)
	}
	if info, err := os.Stat(created.FilePath + "-wal"); err != nil || info.Size() == 0 {
		t.Fatalf("Go 未写入 WAL：%v", err)
	}
	before, err := service.records()
	if err != nil || len(before) != 1 {
		t.Fatalf("Go 初始登记：%+v %v", before, err)
	}
	cmd := exec.Command(rust, "--ignored", "--exact", "databases::sqlite_http_go_interop")
	cmd.Env = append(os.Environ(), "ELYSIAN_SQLITE_INTEROP_ROOT="+root)
	if result, err := cmd.CombinedOutput(); err != nil {
		t.Fatalf("Rust 读取 Go 并回写失败：%v\n%s", err, result)
	}
	rows, err := service.records()
	if err != nil || len(rows) != 2 || rows[0] != before[0] || rows[1].Name != "RustCopy" ||
		rows[1].State != sqliteStateActive || rows[1].Origin != sqliteOriginUpload {
		t.Fatalf("Go 回读 Rust 的登记：%+v %v", rows, err)
	}
	copy, err := service.project(rows[1])
	if err != nil || copy.Status != statusRunning || copy.TableCount == nil || *copy.TableCount != 1 {
		t.Fatalf("Go worker 回读 Rust 的数据库：%+v %v", copy, err)
	}
	database, err := sql.Open("sqlite", copy.FilePath)
	if err != nil {
		t.Fatal(err)
	}
	defer database.Close()
	var value string
	if err := database.QueryRow("SELECT value FROM facts WHERE id=17").Scan(&value); err != nil || value != "冻结 Go 的 WAL" {
		t.Fatalf("Rust 快照中的 Go WAL 数据：%q %v", value, err)
	}
	if _, err := database.Exec("INSERT INTO facts VALUES (18, 'Go rollback')"); err != nil {
		t.Fatalf("Go 无法接续写入 Rust 导入的数据库：%v", err)
	}
}
