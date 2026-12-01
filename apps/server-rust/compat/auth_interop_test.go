package auth

import (
	"os"
	"os/exec"
	"path/filepath"
	"strings"
	"testing"
)

func TestRustPasswordResetInterop(t *testing.T) {
	rust := os.Getenv("ELYSIAN_RUST_AUTH_BIN")
	if rust == "" {
		t.Skip("Rust panel executable is not mounted")
	}
	home := t.TempDir()
	root := filepath.Join(home, ".Elysian")
	store := NewFileCredentialsStore(filepath.Join(root, "config", "panel-credentials.json"))
	hasher := NewScryptHasher()
	hash, err := hasher.Hash("old-fixture-password")
	if err != nil {
		t.Fatal(err)
	}
	previous, err := store.Update(nil, "operator", hash)
	if err != nil {
		t.Fatal(err)
	}
	command := exec.Command(rust, "resetpwd")
	command.Env = []string{"HOME=" + home}
	command.Stdin = strings.NewReader("new-fixture-password\nnew-fixture-password\n")
	if err := command.Run(); err != nil {
		t.Fatalf("Rust CLI failed to reset the fixture credentials: %v", err)
	}
	current, err := store.Current()
	if err != nil || current == nil || current.Username != previous.Username || current.PasswordChangedAt <= previous.PasswordChangedAt {
		t.Fatalf("Go could not read the advanced credential epoch: %v", err)
	}
	verified, err := hasher.Verify("new-fixture-password", current.PasswordHash)
	if err != nil || !verified {
		t.Fatalf("Go could not verify the password written by Rust: %v", err)
	}
	verified, err = hasher.Verify("old-fixture-password", current.PasswordHash)
	if err != nil || verified {
		t.Fatalf("Go still accepts the old password: %v", err)
	}
}
