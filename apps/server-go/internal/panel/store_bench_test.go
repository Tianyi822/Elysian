package panel

import (
	"encoding/json"
	"fmt"
	"os"
	"testing"
	"time"

	"elysian/server/internal/config"
)

func BenchmarkPanelStoreRecords20Files(b *testing.B) {
	store := Store{Root: b.TempDir()}
	ports := config.PanelNetwork{FrontendPort: 48100, BackendPort: 48101}
	base := time.Date(2026, 12, 1, 0, 0, 0, 0, time.UTC)
	for i := range 20 {
		rec := taskRecord{
			ID:        fmt.Sprintf("%032x", i+1),
			Kind:      "update",
			State:     "succeeded",
			OldPorts:  ports,
			NewPorts:  ports,
			CreatedAt: base.Add(time.Duration(i) * time.Hour),
			UpdatedAt: base.Add(time.Duration(i) * time.Hour),
		}
		if err := store.save(rec); err != nil {
			b.Fatal(err)
		}
	}
	// 等待超过内核时钟稳定窗口（50ms），模拟真实历史维护记录。
	time.Sleep(60 * time.Millisecond)
	b.ReportAllocs()
	b.ResetTimer()
	for b.Loop() {
		rows, err := store.records()
		if err != nil || len(rows) != 20 {
			b.Fatalf("records 异常：len=%d err=%v", len(rows), err)
		}
	}
}

func TestPanelStoreRecordsCacheReflectsSaveAndExternalUpdate(t *testing.T) {
	store := Store{Root: t.TempDir()}
	ports := config.PanelNetwork{FrontendPort: 48100, BackendPort: 48101}
	now := time.Now().UTC().Truncate(time.Second)
	id := "0123456789abcdef0123456789abcdef"
	first := taskRecord{ID: id, Kind: "update", State: "queued", OldPorts: ports, NewPorts: ports, CreatedAt: now, UpdatedAt: now}
	if err := store.save(first); err != nil {
		t.Fatal(err)
	}
	rows, err := store.records()
	if err != nil || len(rows) != 1 || rows[0].State != "queued" {
		t.Fatalf("首次读取不符：rows=%+v err=%v", rows, err)
	}
	// 调用方修改返回切片不得污染缓存。
	rows[0].State = "mutated"
	rowsAgain, err := store.records()
	if err != nil || rowsAgain[0].State != "queued" {
		t.Fatalf("缓存返回切片被外部污染：%+v", rowsAgain)
	}
	// 同进程 save 立即失效缓存。
	first.State = "succeeded"
	first.UpdatedAt = now.Add(time.Second)
	if err := store.save(first); err != nil {
		t.Fatal(err)
	}
	rowsAfterSave, err := store.records()
	if err != nil || len(rowsAfterSave) != 1 || rowsAfterSave[0].State != "succeeded" {
		t.Fatalf("save 后未即时生效：rows=%+v err=%v", rowsAfterSave, err)
	}
	// 另一独立 Store（模拟外部 CLI）原子写入新任务文件也能被感知。
	id2 := "fedcba9876543210fedcba9876543210"
	second := taskRecord{ID: id2, Kind: "restart", State: "running", OldPorts: ports, NewPorts: ports, CreatedAt: now.Add(2 * time.Second), UpdatedAt: now.Add(2 * time.Second)}
	if err := (Store{Root: store.Root}).ledger().Save(second.ID, second, config.AtomicJSON); err != nil {
		t.Fatal(err)
	}
	rowsExternal, err := store.records()
	if err != nil || len(rowsExternal) != 2 || rowsExternal[0].ID != id2 {
		t.Fatalf("外部原子写入新文件未使缓存失效：rows=%+v err=%v", rowsExternal, err)
	}
}

func TestPanelStoreRecordsDetectsSameTickInPlaceAndDeepClones(t *testing.T) {
	store := Store{Root: t.TempDir()}
	ports := config.PanelNetwork{FrontendPort: 48100, BackendPort: 48101}
	now := time.Now().UTC().Truncate(time.Second)
	id1 := "11111111111111111111111111111111"
	mem := uint64(64 << 20)
	first := taskRecord{
		Task: Task{
			ID:        id1,
			Kind:      "update",
			State:     "succeeded",
			OldPorts:  ports,
			NewPorts:  ports,
			CreatedAt: now,
			UpdatedAt: now,
			Download:  &downloadProgress{FileName: "pkg.tar.gz", Status: "ready", TotalBytes: 100},
		},
		FirewallBefore: []string{"48100/tcp"},
		ResourcePlan:   &ResourcePlan{PreflightID: "pf-1", Targets: []string{"svc-a"}},
		ResourceStops: []resourceStop{{
			Target: resourceTarget{
				ResourceCandidate: ResourceCandidate{ID: "svc-a", MemoryBytes: &mem},
			},
			Stopped:  true,
			Restored: false,
		}},
	}
	if err := store.save(first); err != nil {
		t.Fatal(err)
	}
	// 等待超过内核时钟稳定窗口（50ms），确保文件真实进入缓存后再测深拷贝与原地改写。
	time.Sleep(60 * time.Millisecond)
	dirInfoBefore, err := os.Stat(store.tasksDir())
	if err != nil {
		t.Fatal(err)
	}

	// 1. 深拷贝隔离：修改嵌套切片与指针不得污染缓存。
	rows, err := store.records()
	if err != nil || len(rows) != 1 {
		t.Fatalf("首次读取失败：rows=%+v err=%v", rows, err)
	}
	panelFileCacheMu.Lock()
	_, cached := panelFileCache[store.taskPath(id1)]
	panelFileCacheMu.Unlock()
	if !cached {
		t.Fatal("稳定文件预期进入每文件缓存")
	}
	rows[0].Download.Status = "tampered"
	rows[0].FirewallBefore[0] = "tampered"
	rows[0].ResourcePlan.Targets[0] = "tampered"
	rows[0].ResourceStops[0].Restored = true
	*rows[0].ResourceStops[0].Target.MemoryBytes = 999

	rowsAgain, err := store.records()
	if err != nil || len(rowsAgain) != 1 {
		t.Fatalf("二次读取失败：rows=%+v err=%v", rowsAgain, err)
	}
	if rowsAgain[0].Download.Status != "ready" ||
		rowsAgain[0].FirewallBefore[0] != "48100/tcp" ||
		rowsAgain[0].ResourcePlan.Targets[0] != "svc-a" ||
		rowsAgain[0].ResourceStops[0].Restored ||
		*rowsAgain[0].ResourceStops[0].Target.MemoryBytes != mem {
		t.Fatalf("嵌套切片或指针被外部写入污染：%+v", rowsAgain[0])
	}

	// 2. 同目录 mtime 下新建外部文件（模拟 Linux 4ms 粗粒度 jiffy 碰撞）必须立刻可见。
	id2 := "22222222222222222222222222222222"
	second := taskRecord{
		Task: Task{ID: id2, Kind: "restart", State: "running", OldPorts: ports, NewPorts: ports, CreatedAt: now.Add(time.Second), UpdatedAt: now.Add(time.Second)},
	}
	if err := (Store{Root: store.Root}).ledger().Save(second.ID, second, config.AtomicJSON); err != nil {
		t.Fatal(err)
	}
	if err := os.Chtimes(store.tasksDir(), dirInfoBefore.ModTime(), dirInfoBefore.ModTime()); err != nil {
		t.Fatal(err)
	}
	rowsWithSecond, err := store.records()
	if err != nil || len(rowsWithSecond) != 2 {
		t.Fatalf("目录 mtime 未变时外部新增任务未被感知：len=%d err=%v", len(rowsWithSecond), err)
	}

	// 3. 原地改写已终态文件（不改变目录 mtime）必须立刻被感知。
	first.State = "recovery-failed"
	raw, err := json.Marshal(first)
	if err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(store.taskPath(id1), raw, 0600); err != nil {
		t.Fatal(err)
	}
	rowsInPlace, err := store.records()
	if err != nil || len(rowsInPlace) != 2 {
		t.Fatalf("原地改写后读取失败：len=%d err=%v", len(rowsInPlace), err)
	}
	var gotState string
	for _, r := range rowsInPlace {
		if r.ID == id1 {
			gotState = r.State
		}
	}
	if gotState != "recovery-failed" {
		t.Fatalf("原地改写终态文件未被感知：state=%q", gotState)
	}
}
