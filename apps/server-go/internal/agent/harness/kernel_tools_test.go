package harness

import (
	"context"
	"errors"
	"reflect"
	"testing"

	"elysian/server/internal/agent/harness/model"
	"elysian/server/internal/agent/harness/state"
)

func TestKernelToolRegistry(t *testing.T) {
	seenNames := map[string]bool{}
	seenSources := map[string]bool{}
	seenKinds := map[state.KernelKind]bool{}
	for _, tool := range state.KernelTools() {
		c := tool.Capability
		if seenNames[c.Name] || seenSources[c.Source] || seenKinds[tool.Kind] {
			t.Fatalf("duplicate kernel registration: %s, %s, %s", c.Name, c.Source, tool.Kind)
		}
		seenNames[c.Name], seenSources[c.Source], seenKinds[tool.Kind] = true, true, true
		if _, err := handlerForKernelCapability(c); err != nil {
			t.Fatalf("%s: %v", c.Name, err)
		}
		digest := state.DigestJSON(c)
		c.Parameters[0] = '!'
		if registered, ok := state.KernelToolByName(c.Name); !ok || state.DigestJSON(registered.Capability) != digest {
			t.Fatalf("registry shares mutable parameters for %s", c.Name)
		}
	}
	if len(seenKinds) != len(kernelHandlers) {
		t.Fatal("kernel definitions and handlers differ")
	}

	for _, tc := range []struct {
		name       string
		capability Capability
	}{
		{"unknown name with kernel source", Capability{Name: "extension_name", Source: state.ToolDiscoverySource}},
		{"mismatched name and source", Capability{Name: state.ToolSearch, Source: state.TaskHistorySource}},
	} {
		t.Run(tc.name, func(t *testing.T) {
			snapshot := CapabilitySnapshot{Tools: []Capability{tc.capability}}
			a := agentExecution{run: Run{DriverVersion: "v2", Snapshot: &snapshot}}
			_, proposalErr := a.kernelProposalHandler(tc.capability.Name)
			for _, err := range []error{validateKernelSnapshot(snapshot), proposalErr} {
				var failure *Error
				if !errors.As(err, &failure) || failure.Code != "capability-unavailable" {
					t.Fatalf("want capability-unavailable, got %v", err)
				}
			}
		})
	}
	if _, err := handlerForKernelTool(state.KernelTool{Kind: "unimplemented", Dispatch: state.DispatchAgent}); err == nil {
		t.Fatal("registration without a handler was accepted")
	}
}

func TestKernelSnapshotOrder(t *testing.T) {
	for _, tc := range []struct {
		name     string
		snapshot CapabilitySnapshot
		run      Run
		chat     bool
		want     []string
	}{
		{"chat", CapabilitySnapshot{}, Run{SessionID: "session", DriverVersion: "v2"}, true,
			[]string{state.ToolUserInput, state.ToolPlan, state.ToolSearch}},
		{"continuous chat", CapabilitySnapshot{ToolLoading: onDemandTools, Tools: []Capability{toolSearchCapability()}},
			Run{SessionID: "session", DriverVersion: "v2", BudgetPolicy: continuousBudgetPolicy}, true,
			[]string{state.ToolUserInput, state.ToolPlan, state.ToolTaskHistory, state.ToolSearch}},
		{"workflow", CapabilitySnapshot{}, Run{}, false, []string{state.ToolSearch}},
	} {
		t.Run(tc.name, func(t *testing.T) {
			a := tc.snapshot
			a.Tools = append(a.Tools, Capability{Name: "domain_read", Source: "builtin"})
			if tc.chat {
				addAgentKernelTools(&a, tc.run)
			}
			tc.run.Model = &model.Profile{ContextTokens: 131072, OutputTokens: 4096}
			tc.run.Limits = DefaultAgentLimits()
			if err := finalizeLoading(&a, tc.run, "", Environment{}); err != nil {
				t.Fatal(err)
			}
			names := make([]string, 0, len(a.Tools))
			for _, c := range a.Tools {
				names = append(names, c.Name)
			}
			if want := append([]string{"domain_read"}, tc.want...); !reflect.DeepEqual(names, want) {
				t.Fatalf("snapshot order = %v, want %v", names, want)
			}
		})
	}
}

type kernelCollisionCatalog struct {
	discoveryTestCatalog
	snapshot CapabilitySnapshot
}

func (fixture *kernelCollisionCatalog) SnapshotForAgent(ctx context.Context, env Environment, _ bool) (CapabilitySnapshot, error) {
	return fixture.Snapshot(ctx, env)
}

func (c *kernelCollisionCatalog) Snapshot(context.Context, Environment) (CapabilitySnapshot, error) {
	return c.snapshot, nil
}

func TestKernelNamesAndSourcesAreReservedInExternalCatalogs(t *testing.T) {
	for _, tool := range state.KernelTools() {
		for _, spoof := range []Capability{
			{Name: tool.Capability.Name, Source: "mcp-tool"},
			{Name: "extension_name", Source: tool.Capability.Source},
		} {
			for _, snapshot := range []CapabilitySnapshot{
				{Tools: []Capability{spoof}},
				{Materials: []Capability{spoof}},
			} {
				m := Manager{deps: Deps{Catalog: &kernelCollisionCatalog{snapshot: snapshot}}}
				_, err := m.snapshot(context.Background(), Environment{})
				var failure *Error
				if !errors.As(err, &failure) || failure.Code != "reserved-capability" {
					t.Errorf("external entry %s (%s) was not rejected: %v", spoof.Name, spoof.Source, err)
				}
			}
		}
	}
}

func TestKernelToolsInLegacyRecoveryProgress(t *testing.T) {
	for _, name := range []string{state.ToolSearch, state.ToolPlan, state.ToolUserInput} {
		if state.CountsInLegacyRecovery(name) {
			t.Errorf("legacy recovery counted %s", name)
		}
	}
	for _, name := range []string{state.ToolTaskHistory, "database_instances"} {
		if !state.CountsInLegacyRecovery(name) {
			t.Errorf("legacy recovery did not count %s", name)
		}
	}
}
