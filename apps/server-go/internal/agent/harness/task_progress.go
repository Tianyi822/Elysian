package harness

import (
	"context"
	"reflect"

	"elysian/server/internal/agent/tools"
)

// 进度是可替换的展示快照；权威记录仍由各域保存。终态、租约和预算不由进度决定。
type taskProgressObservation struct {
	seen     bool
	Task     tools.TaskReference
	Progress *tools.TaskProgress
}

func cloneTaskProgress(progress *tools.TaskProgress) *tools.TaskProgress {
	if progress == nil {
		return nil
	}
	copy := *progress
	if copy.CurrentBytes != nil {
		value := *copy.CurrentBytes
		copy.CurrentBytes = &value
	}
	if copy.TotalBytes != nil {
		value := *copy.TotalBytes
		copy.TotalBytes = &value
	}
	return &copy
}

func (m *Manager) observeTaskProgress(expected Operation, progress *tools.TaskProgress) {
	m.mu.Lock()
	defer m.mu.Unlock()
	if m.closed || m.storageError || expected.Task == nil {
		return
	}
	current, err := readOperation(context.Background(), m.store, expected.ID)
	if err != nil || current.Task == nil || *current.Task != *expected.Task || (current.Status != StateWaitingTask && current.Status != "unknown") {
		return // 删除或完成期间迟到的观察结果不得复活任务。
	}
	previous, exists := m.taskProgress[expected.ID]
	if progress == nil {
		if !exists {
			return
		}
		delete(m.taskProgress, expected.ID)
		m.notifyChatRun(expected.RunID)
		return
	}
	if exists && previous.Task == *expected.Task && reflect.DeepEqual(previous.Progress, progress) {
		return
	}
	if m.taskProgress == nil {
		m.taskProgress = make(map[string]taskProgressObservation)
	}
	m.taskProgress[expected.ID] = taskProgressObservation{Task: *expected.Task, Progress: cloneTaskProgress(progress)}
	m.notifyChatRun(expected.RunID)
}

// 复用已有进度表标记本轮仍在监控的任务，无需另建 ID 索引。调用方持有 m.mu。
func (m *Manager) trimTaskProgress(operations []Operation) {
	if len(operations) == 0 {
		m.taskProgress = nil
		return
	}
	if len(m.taskProgress) == 0 {
		return
	}
	for i := range operations {
		id := operations[i].ID
		if progress, ok := m.taskProgress[id]; ok {
			progress.seen = true
			m.taskProgress[id] = progress
		}
	}
	for id, progress := range m.taskProgress {
		if !progress.seen {
			delete(m.taskProgress, id)
			continue
		}
		progress.seen = false
		m.taskProgress[id] = progress
	}
}
