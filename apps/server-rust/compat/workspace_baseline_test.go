package workspace

import (
	"bytes"
	"context"
	"encoding/json"
	"os"
	"path/filepath"
	"strings"
	"testing"
)

func TestRustWorkspaceInterop(t *testing.T) {
	const task = "chat-task"
	const originalPath = "dir/<&>\u2028.bin"
	root := os.Getenv("ELYSIAN_WORKSPACE_ROOT")
	store, err := Open(root)
	if err != nil {
		t.Fatal(err)
	}
	defer store.Close()
	ctx := context.Background()
	content := []byte{0, 255, 128, 't', 'e', 'x', 't'}
	switch os.Getenv("ELYSIAN_WORKSPACE_STEP") {
	case "seed":
		version, err := store.PrepareWrite(ctx, task, 0, originalPath, bytes.NewReader(content))
		if err != nil {
			t.Fatal(err)
		}
		data, err := json.Marshal(version)
		if err != nil {
			t.Fatal(err)
		}
		if err := os.WriteFile(filepath.Join(root, "go-version.json"), data, 0600); err != nil {
			t.Fatal(err)
		}
	case "verify":
		snapshot, err := store.List(ctx, task, 2)
		if err != nil || snapshot.BaseRevision != 1 || snapshot.FileCount != 2 {
			t.Fatalf("Rust archive: %+v (%v)", snapshot, err)
		}
		for _, path := range []string{originalPath, strings.Repeat("dir/", 29) + "write.bin"} {
			data, _, err := store.Read(ctx, task, 2, path)
			if err != nil || !bytes.Equal(data, content) {
				t.Fatalf("%q = %x (%v)", path, data, err)
			}
		}
		next, err := store.PrepareDelete(ctx, task, 2, originalPath)
		if err != nil || next.Revision != 3 || next.FileCount != 1 {
			t.Fatalf("Go could not append after Rust: %+v (%v)", next, err)
		}
	default:
		t.Fatal("interop step must be seed or verify")
	}
}
