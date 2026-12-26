package harness

import (
	"context"
	"errors"
	"time"

	"elysian/server/internal/agent/harness/sessionstore"
	hstate "elysian/server/internal/agent/harness/state"
)

func updateMaintenanceError(err error) bool {
	var failure *Error
	return errors.As(err, &failure) && failure.Code == "panel-update-active"
}

// 更新受理后立即冻结并中断聊天；不等在途模型返回，也不把维护写成工具失败。
// 独立于 Worker 执行槽，所有槽都在等待上游时也能发出取消；完全空闲（无活跃或占用会话的
// Run）时跳过每秒 DispatchGuard 探测，避免空闲态反复扫描磁盘维护目录。
func (m *Manager) maintenanceLoop() {
	defer close(m.maintenanceDone)
	ticker := time.NewTicker(time.Second)
	defer ticker.Stop()
	for {
		guard := m.maintenanceGuardIfNeeded()
		if guard != nil && updateMaintenanceError(guard()) {
			m.mu.Lock()
			if !m.closed && !m.storageError {
				m.interruptForMaintenanceLocked()
			}
			m.mu.Unlock()
		}
		select {
		case <-m.ctx.Done():
			return
		case <-ticker.C:
		}
	}
}

func (m *Manager) maintenanceGuardIfNeeded() func() error {
	m.mu.Lock()
	defer m.mu.Unlock()
	if m.closed || m.storageError || m.deps.DispatchGuard == nil {
		return nil
	}
	if len(m.executions) > 0 {
		return m.deps.DispatchGuard
	}
	if m.unsubCommits != nil && m.maintenanceCheckedSeq == m.maintenanceCommitSeq.Load() {
		return nil
	}
	seq := m.maintenanceCommitSeq.Load()
	runs, err := readView(m.ctx, m.store).MaintenanceRuns(m.ctx)
	if err != nil {
		return m.deps.DispatchGuard
	}
	if len(runs) == 0 {
		if m.unsubCommits != nil {
			m.maintenanceCheckedSeq = seq
		}
		return nil
	}
	return m.deps.DispatchGuard
}

func (m *Manager) interruptForMaintenanceLocked() {
	ctx := context.Background()
	runs, err := readView(ctx, m.store).MaintenanceRuns(ctx)
	if err != nil {
		m.storageFailedLocked(err)
		return
	}
	for _, run := range runs {
		execution := m.executionLocked(run.ID)
		if hstate.ContinuousRun(run) {
			if execution != nil {
				execution.maintenance = true
				execution.cancel()
			}
			continue
		}
		if execution != nil && execution.maintenance {
			continue
		}
		// 与中断事实一同持久保存精确取消身份；只取消旧任务，绝不重投旧操作。
		err = writeStore(m.store, ctx, "maintenance-task-cancellation", func(tx sessionstore.Tx) error {
			operations, err := tx.MaintenanceOperations(ctx, run.ID)
			if err != nil {
				return err
			}
			for _, operation := range operations {
				if operation.Task != nil {
					if err := enqueueTaskCancellation(ctx, tx, *operation.Task); err != nil {
						return err
					}
				}
			}
			if execution != nil {
				for _, ref := range execution.tasks {
					if err := enqueueTaskCancellation(ctx, tx, ref); err != nil {
						return err
					}
				}
			}
			return nil
		})
		if err != nil {
			m.storageFailedLocked(err)
			return
		}
		if execution != nil {
			execution.maintenance = true
			execution.cancel()
		} else {
			m.finishLocked(run.ID, StateInterrupted, "panel-update", "面板更新中断了任务，进度已保存，请在更新结束后手动继续")
		}
	}
	select {
	case m.taskCancelWake <- struct{}{}:
	default:
	}
}
