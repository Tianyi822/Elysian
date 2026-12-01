package model

import (
	"encoding/json"
	"os"
	"os/exec"
	"path/filepath"
	"strings"
	"testing"
)

func TestRustModelConfigInterop(t *testing.T) {
	path := filepath.Join(t.TempDir(), "models.json")
	store, err := Open(path)
	if err != nil {
		t.Fatal(err)
	}
	input := profileInput()
	credential := "go-fixture-key"
	input.Credential = &credential
	created, err := store.Create(input)
	if err != nil {
		t.Fatal(err)
	}
	if err := os.Chmod(path, 0644); err != nil {
		t.Fatal(err)
	}
	cmd := exec.Command("/rust-model-config", "--ignored", "--exact", "model_configuration_go_interop")
	cmd.Env = append(os.Environ(), "ELYSIAN_MODEL_INTEROP_PATH="+path, "ELYSIAN_MODEL_INTEROP_ID="+created.ID)
	if out, err := cmd.CombinedOutput(); err != nil {
		t.Fatalf("Rust model configuration interop failed: %v\n%s", err, out)
	} else {
		t.Logf("%s", out)
	}
	reopened, err := Open(path)
	if err != nil {
		t.Fatal(err)
	}
	groups := reopened.Services()
	if len(groups) != 1 || groups[0].ID != created.ID || groups[0].Revision != 2 || len(groups[0].Models) != 1 {
		t.Fatal("Rust grouped revision or removal not visible to Go")
	}
	old, err := reopened.Resolve(created.ID, 1, true)
	if err != nil || old.Credential != "go-fixture-key" || old.Model != input.Model || old.Service != nil {
		t.Fatal("original Go profile revision changed")
	}
	row := groups[0].Models[0]
	active, err := reopened.Resolve(row.ID, row.Revision, false)
	if err != nil || active.Credential != "rust-fixture-key" || active.Model != "retained" {
		t.Fatal("current Rust revision is not readable by Go")
	}
	public, err := json.Marshal(groups)
	if err != nil || strings.Contains(string(public), "fixture-key") {
		t.Fatal("public projection exposes stored credentials")
	}
	_, err = reopened.Resolve(created.ID, 1, false)
	requireCode(t, err, "profile-inactive")
	// Perform a Go write over the Rust document as the rollback build would.
	_, err = reopened.UpdateService(groups[0].ID, 2, ServiceInput{
		Name: groups[0].Name, Provider: groups[0].Provider, APIFormat: groups[0].APIFormat,
		BaseURL: groups[0].BaseURL, Active: true, Models: []ServiceModelInput{{
			ID: row.ID, Model: row.Model, Enabled: true, Capabilities: row.Capabilities,
			ContextTokens: row.ContextTokens, OutputTokens: row.OutputTokens,
		}},
	})
	if err != nil {
		t.Fatal(err)
	}
	updated, err := reopened.Resolve(row.ID, 2, false)
	if err != nil || updated.Credential != "rust-fixture-key" {
		t.Fatal("Go write dropped the Rust credential")
	}
}
