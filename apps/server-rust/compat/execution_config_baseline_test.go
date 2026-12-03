package config

import (
	"os"
	"path/filepath"
	"strings"
	"testing"
)

func TestRustExecutionConfigInterop(t *testing.T) {
	path := os.Getenv("ELYSIAN_INTEROP_EXECUTION_PATH")
	mount := os.Getenv("ELYSIAN_INTEROP_MOUNT_ROOT")
	store, err := Open(path, Options{MountRoot: mount})
	if err != nil {
		t.Fatal(err)
	}
	defer store.Close()
	switch os.Getenv("ELYSIAN_INTEROP_EXECUTION_STEP") {
	case "seed":
		_, err := store.PutProfile(ProfileInput{
			Enabled: true, Name: "frozen Go", Image: "docker.io/library/python@sha256:" + strings.Repeat("a", 64),
			Runtime: "python",
		})
		if err != nil {
			t.Fatal(err)
		}
		_, err = store.PutGrant(GrantInput{
			Enabled: true, Name: "frozen Go", Directories: []Directory{{filepath.Join(mount, "project"), "ro"}},
			Network: []NetworkEndpoint{{"https", "example.test", 443}}, PrivateCIDRs: []string{"192.168.4.0/24"},
			Resources: []Resource{{"website", "fixture", "read"}},
		})
		if err != nil {
			t.Fatal(err)
		}
	case "verify":
		profiles, err := store.ListProfiles()
		if err != nil || len(profiles) != 1 || profiles[0].Revision != 2 || profiles[0].Enabled ||
			profiles[0].Runtime != "python" || len(profiles[0].Command) != 1 || profiles[0].Command[0] != "python3" {
			t.Fatalf("Rust profile did not reopen: %+v (%v)", profiles, err)
		}
		profile, err := store.GetProfile(profiles[0].ID, 1, true)
		if err != nil || !profile.Enabled || profile.Name != "frozen Go" {
			t.Fatalf("original profile changed: %+v (%v)", profile, err)
		}
		grants, err := store.ListGrants()
		if err != nil || len(grants) != 1 || grants[0].Revision != 2 || grants[0].Enabled ||
			len(grants[0].Directories) != 1 || grants[0].Directories[0].Path != filepath.Join(mount, "project") ||
			len(grants[0].Network) != 1 || grants[0].Network[0].Host != "example.test" ||
			len(grants[0].Resources) != 1 || grants[0].Resources[0].ID != "fixture" {
			t.Fatalf("Rust grant did not reopen: %+v (%v)", grants, err)
		}
		grant, err := store.GetGrant(grants[0].ID, 1, true)
		if err != nil || !grant.Enabled || grant.Name != "frozen Go" {
			t.Fatalf("original grant changed: %+v (%v)", grant, err)
		}
		if _, err := store.SetGrantEnabled(grant.ID, 2, true); err != nil {
			t.Fatalf("Go could not append after Rust: %v", err)
		}
	default:
		t.Fatal("interop step must be seed or verify")
	}
}
