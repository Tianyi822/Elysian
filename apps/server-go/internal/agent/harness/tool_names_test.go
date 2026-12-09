package harness

import (
	"reflect"
	"testing"

	"elysian/server/internal/agent/harness/state"
	"elysian/server/internal/agent/toolmeta"
)

func TestKernelToolNamesAndSchemas(t *testing.T) {
	for _, tc := range []struct {
		name   string
		cap    Capability
		digest string
	}{
		{"update_plan", planCapability(), "bcf0d59e93558cfe7b67e5db384ea7a85216a6456a136b4d172356612d1febb8"},
		{"request_user_input", userInputCapability(), "db7d76c7620ccf0d74ac92ec193de6ae3f0124936ad2103de46fad9709b484a0"},
		{"task_history", taskHistoryCapability(), "f41fdddbc7dfaa62334952c25835a54a1fa8ff57db27b26fa4c15d3fabbe3021"},
		{"tool_search", toolSearchCapability(), "3f31ed7a86e519a835d767ad58893f24b42bf5564f31b221086508a1a6cbdcb9"},
	} {
		if tc.cap.Name != tc.name {
			t.Fatalf("persisted tool name changed from %s to %s", tc.name, tc.cap.Name)
		}
		if digest := state.DigestJSON(tc.cap); digest != tc.digest {
			t.Fatalf("persisted tool %s digest: %s, want %s", tc.name, digest, tc.digest)
		}
	}
}

func TestLegacyToolBatchFallbackOrder(t *testing.T) {
	want := []string{"docker_containers_list", "docker_images_list", "docker_policy_view", "docker_self_container"}
	names := toolmeta.LegacyBatchNames()
	if !reflect.DeepEqual(names, want) {
		t.Fatalf("legacy fallback order: %v", names)
	}
	names[0] = "docker_container_power"
	for _, name := range want {
		if !allowed(name) {
			t.Errorf("legacy readonly tool missing: %s", name)
		}
	}
	if allowed(names[0]) || !reflect.DeepEqual(toolmeta.LegacyBatchNames(), want) {
		t.Fatal("changing the fallback slice changed the legacy batch allowlist")
	}
}
