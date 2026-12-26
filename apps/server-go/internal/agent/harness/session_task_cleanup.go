package harness

import (
	"context"
	"errors"
	"time"

	"elysian/server/internal/agent/harness/sessionstore"
	hstate "elysian/server/internal/agent/harness/state"
	"elysian/server/internal/agent/tools"
)

func isNotFound(err error) bool {
	var typed *Error
	return errors.Is(err, sessionstore.ErrNotFound) || errors.As(err, &typed) && typed.Status == 404
}

const futureTaskCancellationProbe = "9999-12-31T23:59:59.999Z"

func (m *Manager) cancelDeletedSessionTasks() bool {
	if m.deps.CancelTask == nil {
		return false
	}
	m.mu.Lock()
	if m.closed {
		m.mu.Unlock()
		return false
	}
	refs, err := readView(m.ctx, m.store).PendingTaskCancellations(m.ctx, stamp(m.deps.Now()))
	hasMore := false
	if err == nil && len(refs) == 0 {
		future, ferr := readView(m.ctx, m.store).PendingTaskCancellations(m.ctx, futureTaskCancellationProbe)
		hasMore = ferr != nil || len(future) > 0
	}
	m.mu.Unlock()
	if err != nil {
		return true
	}
	if len(refs) == 0 {
		return hasMore
	}
	// 每个接缝有独立时限；失败只重试取消，不阻塞会话删除或恢复原任务。
	for _, original := range refs {
		if m.ctx.Err() != nil {
			return false
		}
		m.mu.Lock()
		err = writeStore(m.store, m.ctx, "session-task-cancel-attempt", func(tx sessionstore.Tx) error {
			_, err := tx.RecordTaskCancellationFailure(m.ctx, stamp(m.deps.Now().Add(30*time.Second)), hstate.DigestJSON(original))
			return err
		})
		m.mu.Unlock()
		if err != nil {
			continue
		}
		ctx, cancel := context.WithTimeout(m.ctx, 5*time.Second)
		ref := original
		if m.deps.LookupTask != nil && (ref.ID == "" || ref.RequestID == "") {
			ref, err = m.deps.LookupTask(ctx, original)
		}
		if err == nil && ref.Domain == original.Domain && ref.ID != "" && ref.RequestID != "" && (original.ID == "" || original.ID == ref.ID) && (original.RequestID == "" || original.RequestID == ref.RequestID) {
			err = m.deps.CancelTask(ctx, ref)
		} else if err == nil {
			err = errors.New("后台任务身份尚未确认")
		}
		cancel()
		if err != nil {
			continue
		}
		m.mu.Lock()
		_ = writeStore(m.store, m.ctx, "session-task-cancelled", func(tx sessionstore.Tx) error {
			_, err := tx.RemoveTaskCancellation(m.ctx, hstate.DigestJSON(original))
			return err
		})
		m.mu.Unlock()
	}
	m.mu.Lock()
	if m.closed {
		m.mu.Unlock()
		return false
	}
	remaining, rerr := readView(m.ctx, m.store).PendingTaskCancellations(m.ctx, futureTaskCancellationProbe)
	m.mu.Unlock()
	return rerr != nil || len(remaining) > 0
}

func (m *Manager) taskCleanupLoop() {
	defer close(m.taskCleanupDone)
	for {
		hasPending := m.cancelDeletedSessionTasks()
		if !hasPending {
			select {
			case <-m.ctx.Done():
				return
			case <-m.taskCancelWake:
			}
			continue
		}
		timer := time.NewTimer(5 * time.Second)
		select {
		case <-m.ctx.Done():
			timer.Stop()
			return
		case <-m.taskCancelWake:
			timer.Stop()
		case <-timer.C:
		}
	}
}

func (m *Manager) rememberExecutionTask(execution *executionState, ref tools.TaskReference) {
	m.mu.Lock()
	defer m.mu.Unlock()
	if m.closed {
		return
	}
	if !execution.deleted && !execution.maintenance {
		execution.tasks = append(execution.tasks, ref)
		return
	}
	if err := writeStore(m.store, context.Background(), "deleted-session-late-task", func(tx sessionstore.Tx) error { return enqueueTaskCancellation(context.Background(), tx, ref) }); err != nil {
		m.storageFailedLocked(err)
		return
	}
	select {
	case m.taskCancelWake <- struct{}{}:
	default:
	}
}
