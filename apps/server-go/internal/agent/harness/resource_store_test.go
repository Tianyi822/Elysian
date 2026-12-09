package harness

import (
	"context"
	"sync/atomic"
	"testing"
	"time"

	"elysian/server/internal/agent/harness/sessionstore"
	hstate "elysian/server/internal/agent/harness/state"
)

func TestResourceWaiterPromotionSkipsWriteWhenNoWaiters(t *testing.T) {
	s, _ := openRuntimeTestStore(t)
	ctx := context.Background()
	m := &Manager{store: s, deps: Deps{Now: func() time.Time { return runtimeStoreTestTime }}}

	select {
	case <-s.Changes():
	case <-time.After(time.Second):
		t.Fatal("存储启动同步没有发出初始通知")
	}

	var writes atomic.Int32
	s.beforeWrite = func(op string) error {
		if op == "resource-promote" {
			writes.Add(1)
		}
		return nil
	}

	if n, err := m.promoteResourceWaiters(ctx); err != nil || n != 0 {
		t.Fatalf("无等待租约时提升结果错误：%d %v", n, err)
	}
	if got := writes.Load(); got != 0 {
		t.Fatalf("无等待租约时仍提交了 %d 次资源提升事务", got)
	}
	select {
	case <-s.Changes():
		t.Fatal("无等待租约时仍发出了存储变更通知")
	default:
	}
}

func TestResourceWaiterPromotesWithoutConsumingApprovalOrBudget(t *testing.T) {
	s, _ := openRuntimeTestStore(t)
	ctx := context.Background()
	m := &Manager{store: s, deps: Deps{Now: func() time.Time { return runtimeStoreTestTime }}, wake: make(chan struct{}, 1)}
	r := createRuntimeTestRun(t, s, "resource-wait", runtimeStoreTestTime)
	claim := ResourceClaim{Kind: "filesystem", Authority: "local", Key: "/shared", Access: "write", Subtree: true}
	o := Operation{ID: "waiting-operation", RunID: r.ID, TaskID: r.TaskID, Status: StateWaitingApproval, ApprovalID: "approved-operation", ResourceClaims: []ResourceClaim{claim}, Capability: Capability{Source: "mcp-tool"}}
	a := Approval{ID: o.ApprovalID, RunID: r.ID, OperationID: o.ID, Status: "approved", Operation: o}
	_, err := s.change(ctx, r.ID, "resource-fixture", func(tx sessionstore.Tx, current *Run) error {
		current.Status = StateRunning
		if err := saveRun(ctx, tx, current); err != nil {
			return err
		}
		current.Status = StateWaitingResource
		current.Resume = &RecoveryCursor{ResponseID: "saved-model-response", CallIndex: 1}
		current.Usage.Calls = 2
		if err := saveOperation(ctx, tx, o); err != nil {
			return err
		}
		if err := saveApproval(ctx, tx, a); err != nil {
			return err
		}
		if err := saveResourceLease(ctx, tx, ResourceLease{ID: "holder", OperationID: "holder", State: "held", Claims: []ResourceClaim{claim}}); err != nil {
			return err
		}
		if err := saveResourceLease(ctx, tx, ResourceLease{ID: o.ID, OperationID: o.ID, RunID: r.ID, State: "waiting", Claims: o.ResourceClaims}); err != nil {
			return err
		}
		return saveRun(ctx, tx, current)
	})
	if err != nil {
		t.Fatal(err)
	}
	if n, err := m.promoteResourceWaiters(ctx); err != nil || n != 0 {
		t.Fatalf("conflicting waiter promoted: %d %v", n, err)
	}
	if err := s.write(ctx, "release-holder", func(tx sessionstore.Tx) error {
		return settleResourceLease(ctx, tx, "holder", stamp(runtimeStoreTestTime), false, "", "")
	}); err != nil {
		t.Fatal(err)
	}
	if n, err := m.promoteResourceWaiters(ctx); err != nil || n != 1 {
		t.Fatalf("available waiter not promoted: %d %v", n, err)
	}
	got, err := s.get(ctx, r.ID)
	if err != nil || got.Status != StateQueued || got.Usage.Calls != 2 || got.Resume == nil || got.Resume.CallIndex != 1 {
		t.Fatalf("promotion changed execution facts: %+v %v", got, err)
	}
	if err := s.write(ctx, "inspect-waiter", func(tx sessionstore.Tx) error {
		approvals, err := readApprovalTx(ctx, tx, r.ID)
		if err != nil {
			return err
		}
		if len(approvals) != 1 || approvals[0].Status != "approved" || hstate.DigestJSON(approvals[0].Operation) != hstate.DigestJSON(o) {
			t.Fatalf("promotion consumed or changed approval: %+v", approvals)
		}
		leases, err := tx.ResourceLeases(ctx)
		filtered := leases[:0]
		for _, lease := range leases {
			if lease.ID == o.ID {
				filtered = append(filtered, lease)
			}
		}
		leases = filtered
		if err == nil && (len(leases) != 1 || leases[0].State != "waiting") {
			t.Fatalf("promotion acquired lease early: %+v", leases)
		}
		return err
	}); err != nil {
		t.Fatal(err)
	}
}

func TestCancelResourceWaiterReleasesOnlyWaitingLease(t *testing.T) {
	s, _ := openRuntimeTestStore(t)
	ctx := context.Background()
	m := &Manager{store: s, deps: Deps{Now: func() time.Time { return runtimeStoreTestTime }}, wake: make(chan struct{}, 1)}
	r := createRuntimeTestRun(t, s, "resource-cancel", runtimeStoreTestTime)
	_, err := s.change(ctx, r.ID, "resource-fixture", func(tx sessionstore.Tx, current *Run) error {
		current.Status = StateRunning
		if err := saveRun(ctx, tx, current); err != nil {
			return err
		}
		current.Status = StateWaitingResource
		for _, state := range []string{"waiting", "unknown"} {
			if err := saveResourceLease(ctx, tx, ResourceLease{ID: state, RunID: r.ID, State: state}); err != nil {
				return err
			}
		}
		return saveRun(ctx, tx, current)
	})
	if err != nil {
		t.Fatal(err)
	}
	got, err := m.Cancel(ctx, r.ID)
	if err != nil || got.Status != StateCancelled {
		t.Fatalf("resource waiter not cancelled: %+v %v", got, err)
	}
	leases, err := m.ResourceLeases(ctx)
	if err != nil {
		t.Fatal(err)
	}
	for _, lease := range leases {
		if lease.ID == "waiting" && lease.State != "released" || lease.ID == "unknown" && lease.State != "unknown" {
			t.Fatalf("wrong cancellation lease result: %+v", lease)
		}
	}
}
