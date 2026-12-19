package state

import (
	"fmt"
	"slices"
)

// 这些转换适用于 Run.Status，包括工作流拥有的 Run。
// 其他记录有自己的生命周期。合法边不会替代
// 调用方的取消、审批、所有权或恢复证据检查。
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
	// 恢复可以还原冻结的 checkpoint、记录新的核实等待，
	// 或以已确认的领域任务回执结清工作流操作。
	StateRecoveryRequired: {StateQueued, StateWaitingInput, StateWaitingApproval, StateWaitingResource, StateWaitingRecovery, StateWaitingModel, StateWaitingStorage, StateSucceeded},
}

// 将 queued 与 running 放在最前。其余状态均为持久等待状态。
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
