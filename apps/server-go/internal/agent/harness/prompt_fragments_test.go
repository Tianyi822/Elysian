package harness

import (
	"crypto/sha256"
	"fmt"
	"regexp"
	"strings"
	"testing"

	"elysian/server/internal/agent/harness/state"
	"elysian/server/internal/agent/tools"
)

// These hashes use the pre-refactor text with the sampling line removed for snapshots without the tool.
func TestAgentSystemGolden(t *testing.T) {
	builtin := func(name, domain string) Capability {
		return Capability{Name: name, Source: "builtin", Metadata: tools.Metadata{Domain: domain}}
	}
	platform := builtin("platform_sample", "platform")
	pull := builtin("docker_image_pull", "docker")
	for _, tc := range []struct {
		name string
		run  Run
		want string
	}{
		{"legacy-agent-v1", Run{DriverVersion: "v1"}, "107d889f41112e17240fbe2451a8aa66ef98023289454faa29a165a83f3802d3"},
		{"evidence-recovery-v2", Run{DriverVersion: "v2", SessionID: "session", RecoveryPolicy: evidenceRecoveryPolicy,
			Snapshot: &CapabilitySnapshot{ToolLoading: onDemandTools, Tools: []Capability{toolSearchCapability(), userInputCapability(), planCapability()}}}, "6ac404f55f855e7fb92fddabb4f0f4d8b7dbb20632031e87da6dd5c409f5b246"},
		{"continuous-on-demand-v2", Run{DriverVersion: "v2", SessionID: "session", BudgetPolicy: continuousBudgetPolicy, RecoveryPolicy: continuousRecoveryPolicy,
			Snapshot: &CapabilitySnapshot{ToolLoading: onDemandToolsV2, Tools: []Capability{platform, pull,
				builtin("database_instance_create", "database"), builtin("database_instances", "database"), builtin("database_provision", "database"),
				userInputCapability(), planCapability(), taskHistoryCapability(), toolSearchCapability()}}}, "d6878e4178e7dde8b3a049867cbf20e57155a7151af89a1fe72f8452224113f9"},
		{"native-host", Run{DriverVersion: "v2", SessionID: "chat",
			Snapshot: &CapabilitySnapshot{Tools: []Capability{builtin("host_exec", "host")}}}, "743f5e2d00d9e3a403c7afb347367f7020a10503d8d8cbf878f7aac4adad9c5c"},
		{"workflow", Run{DriverVersion: "v2", WorkflowID: "workflow",
			Snapshot: &CapabilitySnapshot{ToolLoading: onDemandToolsV2, Tools: []Capability{platform, pull, toolSearchCapability()}}}, "fa53217ae468844859f85fbd3d15c9a6d50effca15fea69eb834001b0be415dd"},
	} {
		t.Run(tc.name, func(t *testing.T) {
			a := &agentExecution{run: tc.run}
			system := a.agentSystemText(agentSystem)
			if got := fmt.Sprintf("%x", sha256.Sum256([]byte(system))); got != tc.want {
				t.Errorf("system prompt SHA-256 = %s, want %s", got, tc.want)
			}
		})
	}
}

func TestPromptFragmentCapabilityContract(t *testing.T) {
	known := make(map[string]Capability)
	for _, schema := range catalogTestBridgeSchemas(t) {
		known[schema.Name] = Capability{Name: schema.Name, Source: "builtin", Metadata: schema.Metadata}
	}
	for _, tool := range state.KernelTools() {
		known[tool.Capability.Name] = tool.Capability
	}
	seen := map[string]bool{}
	tokens := regexp.MustCompile(`\b[a-z][a-z0-9]*(?:_[a-z0-9]+)+\b`)
	for _, fragment := range agentPromptFragments {
		t.Run(fragment.id, func(t *testing.T) {
			if fragment.id == "" || seen[fragment.id] {
				t.Fatalf("fragment ID must be unique: %q", fragment.id)
			}
			seen[fragment.id] = true
			declared := map[string]bool{}
			for _, req := range fragment.requires {
				c, ok := known[req.name]
				if !ok || req.source != "" && c.Source != req.source {
					t.Fatalf("required capability %s (%s) is missing from the real registry", req.name, req.source)
				}
				declared[req.name] = true
			}
			for _, name := range fragment.mentions {
				if _, ok := known[name]; !ok {
					t.Errorf("mentioned capability %s is missing from the real registry", name)
				}
				if !strings.Contains(fragment.text, name) {
					t.Errorf("declared mention %s is absent from fragment text", name)
				}
				declared[name] = true
			}
			for _, token := range tokens.FindAllString(fragment.text, -1) {
				if token != "in_progress" && !declared[token] {
					t.Errorf("undeclared tool reference %s", token)
				}
			}

			if len(fragment.requires) == 0 {
				return
			}
			snapshot := &CapabilitySnapshot{ToolLoading: onDemandToolsV2}
			for _, req := range fragment.requires {
				snapshot.Tools = append(snapshot.Tools, known[req.name])
			}
			a := &agentExecution{run: Run{DriverVersion: "v2", SessionID: "chat", Snapshot: snapshot}}
			full := snapshot.Tools
			assertFragment := func(want int) {
				t.Helper()
				if got := strings.Count(a.agentSystemText(agentSystem), fragment.text); got != want {
					t.Errorf("rendered fragment %d times, want %d for tools %v", got, want, snapshot.Tools)
				}
			}
			assertFragment(1)
			for i, req := range fragment.requires {
				snapshot.Tools = append(append([]Capability{}, full[:i]...), full[i+1:]...)
				assertFragment(0)
				if req.source != "" {
					snapshot.Tools = append([]Capability{}, full...)
					snapshot.Tools[i].Source = "mcp-tool"
					assertFragment(0)
				}
			}
		})
	}
}

func TestPromptFragmentRunConditions(t *testing.T) {
	for _, tc := range []struct {
		name, driver, workflow, loading, recovery string
		want                                      []string
	}{
		{"legacy", "v1", "", onDemandTools, "", []string{"noninteractive-clarification"}},
		{"eager", "v2", "", "", "", []string{"interactive-clarification"}},
		{"on-demand v1", "v2", "", onDemandTools, evidenceRecoveryPolicy, []string{"interactive-clarification", "evidence-recovery", "on-demand", "image-pull", "database-image-pull"}},
		{"on-demand v2", "v2", "", onDemandToolsV2, continuousRecoveryPolicy, []string{"interactive-clarification", "evidence-recovery", "on-demand", "image-pull", "database-image-pull"}},
		{"workflow", "v2", "workflow", onDemandToolsV2, "", []string{"noninteractive-clarification", "on-demand"}},
	} {
		t.Run(tc.name, func(t *testing.T) {
			snapshot := &CapabilitySnapshot{ToolLoading: tc.loading, Tools: []Capability{
				toolSearchCapability(), userInputCapability(),
				{Name: "docker_image_pull", Source: "builtin"},
				{Name: "database_instances", Source: "builtin"},
			}}
			a := &agentExecution{run: Run{DriverVersion: tc.driver, SessionID: "session", WorkflowID: tc.workflow, RecoveryPolicy: tc.recovery, Snapshot: snapshot}}
			for _, fragment := range agentPromptFragments {
				switch fragment.id {
				case "interactive-clarification", "noninteractive-clarification", "evidence-recovery", "on-demand", "image-pull", "database-image-pull":
					if want := contains(tc.want, fragment.id); fragment.applies(a) != want {
						t.Errorf("%s applies = %t, want %t", fragment.id, !want, want)
					}
				}
			}
		})
	}
}

func TestHostPromptUsesGenericPaths(t *testing.T) {
	a := &agentExecution{run: Run{DriverVersion: "v2", SessionID: "chat", Snapshot: &CapabilitySnapshot{
		Tools: []Capability{{Name: "host_exec", Source: "builtin", Metadata: tools.Metadata{Domain: "host"}}},
	}}}
	text := a.agentSystemText(agentSystem)
	if strings.Contains(text, "/boot/grub") || !strings.Contains(text, "host_exec") {
		t.Fatalf("宿主提示词应使用通用规则：%s", text)
	}
}
