package state

import (
	"fmt"
	"slices"
)

// These transitions apply to Run.Status, including Runs owned by a workflow.
// Other records have their own lifecycle. A legal edge does not replace the
// caller's cancellation, approval, ownership, or recovery evidence checks.
var runTransitions = map[string][]string{
	StateQueued:          {StateRunning, StateRecoveryRequired},
	StateRunning:         {StateQueued, StateWaitingInput, StateWaitingApproval, StateWaitingResource, StateWaitingTask, StateWaitingRecovery, StateWaitingModel, StateWaitingStorage, StateRecoveryRequired, StateSucceeded},
	StateWaitingInput:    {StateQueued, StateRecoveryRequired},
	StateWaitingApproval: {StateQueued, StateRecoveryRequired},
	StateWaitingResource: {StateQueued, StateRecoveryRequired},
	StateWaitingTask:     {StateQueued, StateWaitingRecovery, StateRecoveryRequired, StateSucceeded},
	StateWaitingRecovery: {StateQueued, StateRecoveryRequired},
	StateWaitingModel:    {StateQueued, StateRecoveryRequired},
	StateWaitingStorage:  {StateQueued, StateRecoveryRequired},
	// Recovery can restore the frozen checkpoint, record a new verification wait,
	// or settle a workflow operation with a confirmed domain-task receipt.
	StateRecoveryRequired: {StateQueued, StateWaitingInput, StateWaitingApproval, StateWaitingResource, StateWaitingRecovery, StateWaitingModel, StateWaitingStorage, StateSucceeded},
}

// Keep queued and running first. The remaining statuses are all durable waits.
var occupiedRunStates = [...]string{
	StateQueued, StateRunning,
	StateWaitingInput, StateWaitingApproval, StateWaitingResource, StateWaitingTask,
	StateWaitingRecovery, StateWaitingModel, StateWaitingStorage, StateRecoveryRequired,
}

func IsOccupied(status string) bool { return slices.Contains(occupiedRunStates[:], status) }

func IsWaiting(status string) bool {
	return IsOccupied(status) && status != StateQueued && status != StateRunning
}

func OccupiedStates() []string { return slices.Clone(occupiedRunStates[:]) }

func CanTransition(from, to string) bool {
	if from == to {
		return ValidState(from)
	}
	if !IsOccupied(from) {
		return false
	}
	switch to {
	case StateFailed, StateCancelled, StateInterrupted:
		return true
	default:
		return slices.Contains(runTransitions[from], to)
	}
}

type InvalidTransitionError struct {
	From string
	To   string
}

func (e *InvalidTransitionError) Error() string {
	return fmt.Sprintf("运行状态不能从 %q 转为 %q", e.From, e.To)
}
