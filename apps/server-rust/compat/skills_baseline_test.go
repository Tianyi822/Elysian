package skills

import (
	"context"
	"encoding/json"
	"fmt"
	"os"
	"path/filepath"
	"testing"
	"time"
)

func TestRustSkillStoreFixture(t *testing.T) {
	home, err := filepath.EvalSymlinks(t.TempDir())
	if err != nil {
		t.Fatal(err)
	}
	const content = "---\nname: fixture-skill\ndescription: 仅用于导入测试\nmetadata:\n  rev: 01\n---\n\nRead the fixture.\n"
	source := filepath.Join(home, "source")
	if err := os.MkdirAll(filepath.Join(source, "notes"), 0700); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(source, "SKILL.md"), []byte(content), 0600); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(source, "notes", "bin"), []byte("binary\x00"), 0600); err != nil {
		t.Fatal(err)
	}
	const file = "skills.json"
	store, err := Open(filepath.Join(home, file), filepath.Join(home, "store"), Options{
		Now: func() time.Time { return time.Date(2026, 12, 2, 0, 0, 0, 0, time.UTC) },
	})
	if err != nil {
		t.Fatal(err)
	}
	input := ImportInput{RequestID: "go-skill-1", Source: Source{Kind: "directory", Path: source}, Enabled: true}
	task, _, err := store.StartImport(context.Background(), input, nil)
	if err != nil {
		t.Fatal(err)
	}
	deadline := time.Now().Add(5 * time.Second)
	for task.State == StateQueued || task.State == StateRunning {
		if time.Now().After(deadline) {
			t.Fatal("fixture import did not settle")
		}
		time.Sleep(5 * time.Millisecond)
		task, err = store.GetImport(task.ID)
		if err != nil {
			t.Fatal(err)
		}
	}
	if task.State != StateSucceeded {
		t.Fatalf("fixture import failed: %+v", task)
	}
	if err := store.Close(context.Background()); err != nil {
		t.Fatal(err)
	}
	raw, err := os.ReadFile(filepath.Join(home, file))
	if err != nil {
		t.Fatal(err)
	}
	var doc document
	if err := json.Unmarshal(raw, &doc); err != nil {
		t.Fatal(err)
	}
	doc.Skills[0].ID = "skill-00000000000000000000000000000001"
	doc.Skills[0].Source.Path = "/fixture/source"
	entry := &doc.Imports[0]
	entry.ID = "import-00000000000000000000000000000001"
	entry.SkillID = doc.Skills[0].ID
	entry.Source.Path = "/fixture/source"
	entry.Input.Source.Path = "/fixture/source"
	canonical, err := json.Marshal(struct {
		Input ImportInput `json:"input"`
	}{entry.Input})
	if err != nil {
		t.Fatal(err)
	}
	entry.Canonical = string(canonical)
	pending := *entry
	pending.ID = "import-00000000000000000000000000000002"
	pending.RequestID = "go-skill-2"
	pending.State = StateRunning
	pending.SkillID = ""
	pending.Revision = 0
	pending.EndedAt = ""
	pending.Input.RequestID = pending.RequestID
	canonical, err = json.Marshal(struct {
		Input ImportInput `json:"input"`
	}{pending.Input})
	if err != nil {
		t.Fatal(err)
	}
	pending.Canonical = string(canonical)
	doc.Imports = append(doc.Imports, pending)
	result, err := json.Marshal(doc)
	if err != nil {
		t.Fatal(err)
	}
	fmt.Println(string(result))
}
