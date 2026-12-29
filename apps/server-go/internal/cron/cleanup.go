package cron

import (
	"log"
	"os"
	"path/filepath"
)

// 去重窗口不依赖任务是否还存在，最后一个任务被删除后也须按期回收。
func (s *Store) maintain() error {
	s.mu.Lock()
	defer s.mu.Unlock()
	_, err := s.db.Exec(`DELETE FROM cron_run_requests WHERE expires_at <= ?`, formatTimestamp(s.now()))
	s.cleanupLogsLocked("")
	return err
}

// 删除已提交。文件操作失败只保留待处理项并记录告警，不要求用户重投。
// 启动和每日维护传空 jobID，平时只回收当前任务。
func (s *Store) cleanupLogsLocked(jobID string) {
	if err := s.drainLogsLocked(jobID); err != nil {
		log.Print("定时任务：部分执行日志未清理，将在下次维护时重试")
	}
}

func (s *Store) drainLogsLocked(jobID string) error {
	query := `SELECT job_id,run_id FROM cron_log_cleanup WHERE NOT EXISTS (
		SELECT 1 FROM cron_runs WHERE id=cron_log_cleanup.run_id AND job_id=cron_log_cleanup.job_id)`
	var args []any
	if jobID != "" {
		query += " AND job_id=?"
		args = append(args, jobID)
	}
	rows, err := s.db.Query(query, args...)
	if err != nil {
		return err
	}
	defer rows.Close()
	pending := make(map[string][]string)
	for rows.Next() {
		var id, run string
		if err := rows.Scan(&id, &run); err != nil {
			return err
		}
		pending[id] = append(pending[id], run)
	}
	if err := rows.Err(); err != nil {
		return err
	}
	if len(pending) == 0 {
		return nil
	}
	info, err := os.Lstat(s.logsDir)
	if err != nil {
		return err
	}
	if !info.IsDir() {
		return os.ErrInvalid
	}
	root, err := os.OpenRoot(s.logsDir)
	if err != nil {
		return err
	}
	defer root.Close()
	tx, err := s.db.Begin()
	if err != nil {
		return err
	}
	defer tx.Rollback()
	var failure error
	for id, runs := range pending {
		if !isSafePathSegment(id) {
			failure = os.ErrInvalid
			continue
		}
		info, err := root.Lstat(id)
		if err != nil && !os.IsNotExist(err) {
			failure = err
			continue
		}
		if info != nil && !info.IsDir() {
			failure = os.ErrInvalid
			continue
		}
		for _, run := range runs {
			if err := removeRunLog(root, id, run); err != nil {
				failure = err
				continue
			}
			if _, err := tx.Exec(`DELETE FROM cron_log_cleanup WHERE job_id=? AND run_id=?`, id, run); err != nil {
				return err
			}
		}
		// 只尝试移除已删除任务的空目录，避免与在途执行创建日志竞争。
		var exists bool
		if err := tx.QueryRow(`SELECT EXISTS(SELECT 1 FROM cron_jobs WHERE id=?)`, id).Scan(&exists); err != nil {
			return err
		}
		if info != nil && !exists {
			_ = root.Remove(id)
		}
	}
	if err := tx.Commit(); err != nil {
		return err
	}
	return failure
}

func removeRunLog(root *os.Root, jobID, runID string) error {
	if !isSafePathSegment(runID) {
		return os.ErrInvalid
	}
	name := filepath.Join(jobID, runID+".log")
	info, err := root.Lstat(name)
	if os.IsNotExist(err) {
		return nil
	}
	if err != nil {
		return err
	}
	if !info.Mode().IsRegular() {
		return os.ErrInvalid
	}
	return root.Remove(name)
}
