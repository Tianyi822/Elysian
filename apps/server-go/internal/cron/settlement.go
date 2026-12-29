package cron

import (
	"errors"
	"fmt"
	"time"
)

const pendingCancelMessage = "执行已结束，结果待保存，无法中止"
const pendingMessage = "执行已结束，结果待保存，暂时不能开始新执行或删除任务"

// 队列与查询投影共用 Store.mu。只保存终态，绝不保留脚本或凭据。
type pendingResult struct {
	run   StoredRun
	next  time.Time
	delay time.Duration
}

func (s *Store) hasPending(jobID string) bool {
	s.mu.Lock()
	defer s.mu.Unlock()
	return s.hasPendingLocked(jobID)
}

func (s *Store) hasPendingLocked(jobID string) bool {
	for _, item := range s.pending {
		if item.run.JobID == jobID {
			return true
		}
	}
	return false
}

func (s *Store) runViewLocked(run StoredRun) StoredRun {
	if item, ok := s.pending[run.ID]; ok && run.Status == "running" {
		run.ResultPending = true
		run.LogBytes, run.LogTruncated = item.run.LogBytes, item.run.LogTruncated
	}
	return run
}

// 无待保存项时只等待新通知。重试使用单调时间，不随调度时钟校正而改变。
func (s *Scheduler) retryLoop() {
	defer s.wg.Done()
	timer := time.NewTimer(time.Hour)
	defer timer.Stop()
	for {
		var next time.Time
		s.store.mu.Lock()
		for _, item := range s.store.pending {
			if next.IsZero() || item.next.Before(next) {
				next = item.next
			}
		}
		s.store.mu.Unlock()
		var tick <-chan time.Time
		if !next.IsZero() {
			timer.Reset(time.Until(next))
			tick = timer.C
		}
		select {
		case <-s.stopCh:
			return
		case <-s.retryWake:
		case <-tick:
			_ = s.retryPending(false)
		}
	}
}

func (s *Scheduler) retryPending(final bool) error {
	var due []StoredRun
	s.store.mu.Lock()
	for _, item := range s.store.pending {
		if final || !time.Now().Before(item.next) {
			due = append(due, item.run)
		}
	}
	s.store.mu.Unlock()
	var failure error
	for _, run := range due {
		if !final {
			select {
			case <-s.stopCh:
				return nil
			default:
			}
		}
		if err := s.store.FinishRun(run); err != nil {
			if final {
				message := fmt.Sprintf("定时任务 %s 执行 %s 结果未能保存", run.JobID, run.ID)
				s.logRuntime("error", message)
				failure = errors.Join(failure, errors.New(message))
			}
			continue
		}
		s.logRuntime("info", fmt.Sprintf("定时任务 %s 执行 %s 结果已保存：%s", run.JobID, run.ID, run.Status))
		if err := s.store.PruneRuns(run.JobID); err != nil {
			s.logRuntime("warning", "裁剪定时任务历史记录失败")
		}
	}
	return failure
}
