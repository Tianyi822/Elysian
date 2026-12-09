package harness

import (
	"context"
	"os"
	"testing"
	"time"

	"elysian/server/internal/agent/harness/sessionstore"
	"elysian/server/internal/agent/harness/worker"
)

func TestStartupLimitBounds(t *testing.T) {
	maximum := DefaultAgentLimits()
	maximum.Concurrency, maximum.MaxSteps, maximum.MaxModelRequests = 4, 16, 16
	maximum.InputBytes, maximum.ResultBytes, maximum.ModelResponseBytes = 65536, 262144, 4194304
	maximum.UserBytes, maximum.MemoryBytes, maximum.FrameBytes = 32768, 16384, worker.MaxFrameBytes
	if err := validateAgentLimits(maximum); err != nil {
		t.Fatal(err)
	}
	for _, tc := range []struct {
		name   string
		change func(*Limits)
	}{
		{"concurrency", func(l *Limits) { l.Concurrency++ }},
		{"steps", func(l *Limits) { l.MaxSteps++ }},
		{"input", func(l *Limits) { l.InputBytes++ }},
		{"result", func(l *Limits) { l.ResultBytes++ }},
		{"frame", func(l *Limits) { l.FrameBytes-- }},
		{"model requests", func(l *Limits) { l.MaxModelRequests++ }},
		{"model response", func(l *Limits) { l.ModelResponseBytes++ }},
		{"user input", func(l *Limits) { l.UserBytes++ }},
		{"memory", func(l *Limits) { l.MemoryBytes++ }},
		{"zero steps", func(l *Limits) { l.MaxSteps = 0 }},
		{"zero model requests", func(l *Limits) { l.MaxModelRequests = 0 }},
	} {
		t.Run(tc.name, func(t *testing.T) {
			limits := maximum
			tc.change(&limits)
			if validateAgentLimits(limits) == nil {
				t.Fatalf("accepted startup limits outside the boundary: %+v", limits)
			}
		})
	}
}

func TestManagerContinuousPolicyAtStartup(t *testing.T) {
	ctx := context.Background()
	store, _ := openRuntimeTestStore(t)
	run := continuousStoreRun(t, store, "startup-policy")
	_, err := store.change(ctx, run.ID, "waiting-fixture", func(tx sessionstore.Tx, r *Run) error {
		r.Status = StateRunning
		if err := tx.SaveRun(ctx, r); err != nil {
			return err
		}
		r.Status, r.Phase = StateWaitingModel, StateWaitingModel
		r.Wait = &RunWait{Kind: StateWaitingModel, NextAt: stamp(runtimeStoreTestTime.Add(time.Hour))}
		r.Limits.MaxSteps, r.Limits.MaxModelRequests = 0, 0
		return tx.Event(ctx, r, "recovery/waiting", "", nil, r.Wait)
	})
	if err != nil {
		t.Fatal(err)
	}
	wantFrozen := os.Getenv("ELYSIAN_TEST_EXPECT_POLICY_FREEZE") == "1"
	// In a normal build start with an existing frozen Run to verify that it thaws.
	if !wantFrozen {
		if err := store.Recover(ctx, true); err != nil {
			t.Fatal(err)
		}
	}
	manager, err := newFixtureManager(t, Deps{Store: store, Now: func() time.Time { return runtimeStoreTestTime }})
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() {
		if err := manager.Close(ctx); err != nil {
			t.Error(err)
		}
	})
	wantStatus := StateWaitingModel
	if wantFrozen {
		wantStatus = StateRecoveryRequired
	}
	got, err := store.get(ctx, run.ID)
	if err != nil {
		t.Fatal(err)
	}
	if manager.deps.LegacyAgentPolicies != wantFrozen || got.PolicyFrozen != wantFrozen || got.Status != wantStatus {
		t.Fatalf("expected frozen=%t, status=%s, got frozen=%t status=%s", wantFrozen, wantStatus, got.PolicyFrozen, got.Status)
	}
	if got.Limits.MaxSteps != 0 || got.Limits.MaxModelRequests != 0 || got.RequestID != run.RequestID {
		t.Fatalf("recovery changed the persisted limits or request ID: %+v", got)
	}
	if manager.deps.WorkerIdleTimeout != time.Minute {
		t.Fatalf("default Worker idle timeout: %v", manager.deps.WorkerIdleTimeout)
	}
}
