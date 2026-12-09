package state

import (
	"slices"
	"testing"
)

func TestRunStateMachine(t *testing.T) {
	queued, running := StateQueued, StateRunning
	terminals := []string{StateSucceeded, StateFailed, StateCancelled, StateInterrupted}
	waits := []string{
		StateWaitingInput, StateWaitingApproval, StateWaitingResource, StateWaitingTask,
		StateWaitingRecovery, StateWaitingModel, StateWaitingStorage, StateRecoveryRequired,
	}
	occupied := append([]string{queued, running}, waits...)
	if !slices.Equal(occupied, OccupiedStates()) {
		t.Fatalf("占用集合不一致：%v", OccupiedStates())
	}
	copy := OccupiedStates()
	copy[0] = "invalid"
	if !slices.Equal(occupied, OccupiedStates()) {
		t.Fatal("调用方修改了状态集合")
	}

	for _, status := range append(slices.Clone(occupied), terminals...) {
		if !ValidState(status) || !CanTransition(status, status) || CanTransition(status, "invalid") || CanTransition("invalid", status) {
			t.Errorf("状态识别或同态更新无效：%s", status)
		}
		if IsWaiting(status) != slices.Contains(waits, status) || IsOccupied(status) != slices.Contains(occupied, status) {
			t.Errorf("等待或占用分类不一致：%s", status)
		}
		for _, terminal := range terminals {
			if CanTransition(terminal, status) != (terminal == status) {
				t.Errorf("终态允许改写：%s -> %s", terminal, status)
			}
		}
	}
	if CanTransition("invalid", "invalid") || CanTransition("", "") {
		t.Fatal("未知状态允许同态更新")
	}

	for _, tc := range []struct {
		from string
		to   string
		want bool
	}{
		{queued, running, true},
		{queued, StateWaitingApproval, false},
		{queued, StateSucceeded, false},
		{running, queued, true},
		{running, StateWaitingTask, true},
		{StateWaitingApproval, running, false},
		{StateWaitingApproval, queued, true},
		{StateWaitingTask, StateSucceeded, true},
		{StateWaitingTask, StateWaitingRecovery, true},
		{StateWaitingRecovery, StateInterrupted, true},
		{StateWaitingModel, StateRecoveryRequired, true},
		{StateRecoveryRequired, StateWaitingRecovery, true},
		{StateRecoveryRequired, StateWaitingApproval, true},
		{StateRecoveryRequired, StateSucceeded, true},
		{StateRecoveryRequired, running, false},
		{StateRecoveryRequired, StateCancelled, true},
	} {
		if got := CanTransition(tc.from, tc.to); got != tc.want {
			t.Errorf("%s -> %s = %v，预期 %v", tc.from, tc.to, got, tc.want)
		}
	}
}
