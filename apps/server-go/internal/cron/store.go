package cron

import (
	"database/sql"
	"encoding/json"
	"errors"
	"fmt"
	"net/url"
	"os"
	"path/filepath"
	"strings"
	"sync"
	"time"

	"elysian/server/internal/contract"
	"elysian/server/internal/shared"
	"elysian/server/internal/shared/randomid"
	_ "modernc.org/sqlite" // 纯 Go SQLite 驱动
)

const (
	MaxRunsPerJob     = 50
	RunRetentionDays  = 30
	RequestDedupTTL   = 24 * time.Hour
	InterruptedReason = "面板重启，执行中断"
	timestampLayout   = "2006-01-02T15:04:05.000000Z"
)

var (
	// ErrNotFound 未找到定时任务。
	ErrNotFound = shared.NotFound("未找到指定的定时任务")
	// ErrRunNotFound 未找到定时执行记录。
	ErrRunNotFound = shared.NotFound("未找到指定的执行记录")
	// ErrConflict 乐观锁修订冲突。
	ErrConflict = shared.Conflict("定时任务已被其他操作修改，请刷新后重试")
)

const storeSchemaSQL = `
CREATE TABLE IF NOT EXISTS cron_jobs (
  id TEXT PRIMARY KEY,
  name TEXT NOT NULL,
  description TEXT NOT NULL,
  enabled INTEGER NOT NULL,
  schedule TEXT NOT NULL,
  payload_json TEXT NOT NULL,
  run_as TEXT NOT NULL,
  working_dir TEXT NOT NULL,
  timeout_seconds INTEGER NOT NULL,
  overlap_policy TEXT NOT NULL,
  env_json TEXT NOT NULL,
  created_at TEXT NOT NULL,
  updated_at TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS cron_runs (
  id TEXT PRIMARY KEY,
  job_id TEXT NOT NULL,
  trigger TEXT NOT NULL,
  status TEXT NOT NULL,
  started_at TEXT NOT NULL,
  finished_at TEXT,
  duration_ms INTEGER,
  exit_code INTEGER,
  error_summary TEXT,
  log_bytes INTEGER NOT NULL DEFAULT 0,
  log_truncated INTEGER NOT NULL DEFAULT 0,
  FOREIGN KEY (job_id) REFERENCES cron_jobs(id) ON DELETE CASCADE
);
CREATE INDEX IF NOT EXISTS cron_runs_job_started ON cron_runs (job_id, started_at DESC, id DESC);
CREATE INDEX IF NOT EXISTS cron_runs_status ON cron_runs (status);

-- 同一事务覆盖历史裁剪和任务级联删除；只登记有执行事实的日志。
CREATE TABLE IF NOT EXISTS cron_log_cleanup (
  job_id TEXT NOT NULL,
  run_id TEXT NOT NULL,
  PRIMARY KEY (job_id, run_id)
);
CREATE TRIGGER IF NOT EXISTS cron_enqueue_log_cleanup AFTER DELETE ON cron_runs BEGIN
  INSERT OR IGNORE INTO cron_log_cleanup(job_id,run_id) VALUES(OLD.job_id,OLD.id);
END;

`

const requestSchemaSQL = `
CREATE TABLE IF NOT EXISTS cron_run_requests (
  request_id TEXT PRIMARY KEY,
  job_id TEXT NOT NULL,
  run_id TEXT NOT NULL,
  created_at TEXT NOT NULL,
  expires_at TEXT NOT NULL,
  receipt BLOB
);
CREATE INDEX IF NOT EXISTS cron_run_requests_expires ON cron_run_requests (expires_at);
CREATE INDEX IF NOT EXISTS cron_run_requests_run ON cron_run_requests (run_id);
CREATE TRIGGER IF NOT EXISTS cron_forget_deleted_job AFTER DELETE ON cron_jobs
BEGIN
  UPDATE cron_run_requests SET job_id = '', run_id = '', created_at = '', receipt = NULL WHERE job_id = OLD.id;
END;
`

// 旧表同时依赖任务和执行行，任一删除都会提前释放请求标识。
func initRequests(db *sql.DB) error {
	tx, err := db.Begin()
	if err != nil {
		return err
	}
	defer tx.Rollback()
	var legacy bool
	if err := tx.QueryRow(`SELECT EXISTS(SELECT 1 FROM pragma_foreign_key_list('cron_run_requests'))`).Scan(&legacy); err != nil {
		return err
	}
	if legacy {
		if _, err := tx.Exec(`ALTER TABLE cron_run_requests RENAME TO cron_run_requests_old;
 DROP INDEX IF EXISTS cron_run_requests_expires;`); err != nil {
			return err
		}
	}
	if _, err := tx.Exec(requestSchemaSQL); err != nil {
		return err
	}
	if legacy {
		if _, err := tx.Exec(`INSERT INTO cron_run_requests(request_id,job_id,run_id,created_at,expires_at)
 SELECT request_id,job_id,run_id,created_at,expires_at FROM cron_run_requests_old;
 DROP TABLE cron_run_requests_old;`); err != nil {
			return err
		}
	}
	return tx.Commit()
}

// StoredJob 数据库层持有的完整定时任务记录（含明文敏感 env，仅供执行器使用）。
type StoredJob struct {
	ID             string
	Name           string
	Description    string
	Enabled        bool
	Schedule       string
	Payload        contract.CronPayload
	RunAs          string
	WorkingDir     string
	TimeoutSeconds int
	OverlapPolicy  string
	Env            []StoredEnv
	CreatedAt      string
	UpdatedAt      string
}

// StoredRun 数据库层持有的单次执行记录。
type StoredRun struct {
	ResultPending bool `json:"-"`
	ID            string
	JobID         string
	Trigger       string
	Status        string
	StartedAt     string
	FinishedAt    *string
	DurationMs    *int64
	ExitCode      *int
	ErrorSummary  *string
	LogBytes      int64
	LogTruncated  bool
}

// ToContractJob 将内部任务记录投影为对外视图，强制脱敏全部 secret: true 环境变量。
func ToContractJob(job StoredJob, nextRunAt *string, lastRun *StoredRun) contract.ScheduledJob {
	env := make([]contract.CronEnvView, 0, len(job.Env))
	for _, item := range job.Env {
		if item.Secret {
			env = append(env, contract.CronEnvView{
				Key:      item.Key,
				Value:    nil,
				Secret:   true,
				HasValue: true,
			})
			continue
		}
		val := item.Value
		env = append(env, contract.CronEnvView{
			Key:      item.Key,
			Value:    &val,
			Secret:   false,
			HasValue: item.Value != "",
		})
	}
	return contract.ScheduledJob{
		ID:             job.ID,
		Name:           job.Name,
		Description:    job.Description,
		Enabled:        job.Enabled,
		Schedule:       job.Schedule,
		Payload:        clonePayload(job.Payload),
		RunAs:          job.RunAs,
		WorkingDir:     job.WorkingDir,
		TimeoutSeconds: job.TimeoutSeconds,
		OverlapPolicy:  job.OverlapPolicy,
		Env:            env,
		NextRunAt:      copyStringPtr(nextRunAt),
		LastRun:        ToContractRunSummary(lastRun),
		CreatedAt:      job.CreatedAt,
		UpdatedAt:      job.UpdatedAt,
	}
}

// 未命名的服务器时区按每个执行时刻分别换算，库中的 UTC 值保持不变。
func runTimes(run StoredRun) (string, *string) {
	start, end := run.StartedAt, copyStringPtr(run.FinishedAt)
	if localTimezone() == "Local" {
		if t, err := parseTimestamp(start); err == nil {
			start = t.Local().Format(time.RFC3339Nano)
		}
		if end != nil {
			if t, err := parseTimestamp(*end); err == nil {
				*end = t.Local().Format(time.RFC3339Nano)
			}
		}
	}
	return start, end
}

// ToContractRun 将内部执行记录投影为对外视图。
func ToContractRun(run StoredRun) contract.ScheduledRun {
	start, end := runTimes(run)
	return contract.ScheduledRun{
		ID:            run.ID,
		JobID:         run.JobID,
		Trigger:       run.Trigger,
		Status:        run.Status,
		ResultPending: run.ResultPending,
		StartedAt:     start,
		FinishedAt:    end,
		DurationMs:    copyInt64Ptr(run.DurationMs),
		ExitCode:      copyIntPtr(run.ExitCode),
		ErrorSummary:  copyStringPtr(run.ErrorSummary),
		LogBytes:      run.LogBytes,
		LogTruncated:  run.LogTruncated,
	}
}

// ToContractRunSummary 将内部执行记录投影为列表摘要。
func ToContractRunSummary(run *StoredRun) *contract.ScheduledRunSummary {
	if run == nil {
		return nil
	}
	start, end := runTimes(*run)
	return &contract.ScheduledRunSummary{
		ID:            run.ID,
		Trigger:       run.Trigger,
		Status:        run.Status,
		ResultPending: run.ResultPending,
		StartedAt:     start,
		FinishedAt:    end,
		DurationMs:    copyInt64Ptr(run.DurationMs),
		ExitCode:      copyIntPtr(run.ExitCode),
		ErrorSummary:  copyStringPtr(run.ErrorSummary),
	}
}

// Store 封装 cron.sqlite 的串行持久化与日志保留裁剪。
type Store struct {
	pending map[string]pendingResult
	db      *sql.DB
	dbPath  string
	logsDir string
	events  changeHub
	now     func() time.Time
	mu      sync.Mutex
}

// OpenStore 打开（必要时创建）cron.sqlite 并初始化表结构，库文件权限固定 0600。
func OpenStore(dbPath, logsDir string, now func() time.Time) (*Store, error) {
	if now == nil {
		now = time.Now
	}
	if err := os.MkdirAll(filepath.Dir(dbPath), 0o700); err != nil {
		return nil, err
	}
	if err := os.MkdirAll(logsDir, 0o700); err != nil {
		return nil, err
	}
	if info, err := os.Lstat(dbPath); err == nil && !info.Mode().IsRegular() {
		return nil, errors.New("定时任务数据库必须是普通文件")
	} else if err != nil && !os.IsNotExist(err) {
		return nil, err
	}
	file, err := os.OpenFile(dbPath, os.O_CREATE|os.O_RDWR, 0o600)
	if err != nil {
		return nil, err
	}
	_ = file.Close()
	if err := os.Chmod(dbPath, 0o600); err != nil {
		return nil, err
	}

	dsn := &url.URL{Scheme: "file", Path: dbPath}
	pragmas := url.Values{}
	for _, pragma := range []string{"busy_timeout(5000)", "foreign_keys(ON)", "journal_mode(WAL)"} {
		pragmas.Add("_pragma", pragma)
	}
	dsn.RawQuery = pragmas.Encode()

	db, err := sql.Open("sqlite", dsn.String())
	if err != nil {
		return nil, err
	}
	db.SetMaxOpenConns(1)
	db.SetMaxIdleConns(1)
	if err := db.Ping(); err != nil {
		_ = db.Close()
		return nil, fmt.Errorf("初始化定时任务数据库失败：%w", err)
	}
	if _, err := db.Exec(storeSchemaSQL); err != nil {
		_ = db.Close()
		return nil, fmt.Errorf("初始化定时任务表结构失败：%w", err)
	}

	if err := initRequests(db); err != nil {
		_ = db.Close()
		return nil, fmt.Errorf("初始化定时任务去重记录失败：%w", err)
	}
	store := &Store{
		pending: make(map[string]pendingResult),
		db:      db,
		dbPath:  dbPath,
		logsDir: logsDir,
		now:     now,
	}
	store.cleanupLogsLocked("")
	return store, nil
}

// Close 关闭底层数据库连接。
func (s *Store) Close() error {
	s.mu.Lock()
	defer s.mu.Unlock()
	if s.db == nil {
		return nil
	}
	err := s.db.Close()
	s.db = nil
	return err
}

// RecoverInterrupted 将启动前遗留的 running 记录迁移为 interrupted。
func (s *Store) RecoverInterrupted() (int, error) {
	s.mu.Lock()
	defer s.mu.Unlock()

	tx, err := s.db.Begin()
	if err != nil {
		return 0, err
	}
	defer func() { _ = tx.Rollback() }()

	type pending struct {
		id        string
		startedAt string
	}
	rows, err := tx.Query(`SELECT id, started_at FROM cron_runs WHERE status = 'running'`)
	if err != nil {
		return 0, err
	}
	var items []pending
	for rows.Next() {
		var p pending
		if err := rows.Scan(&p.id, &p.startedAt); err != nil {
			_ = rows.Close()
			return 0, err
		}
		items = append(items, p)
	}
	if err := rows.Close(); err != nil {
		return 0, err
	}
	if err := rows.Err(); err != nil {
		return 0, err
	}
	if len(items) == 0 {
		return 0, tx.Commit()
	}

	now := s.now().UTC()
	finishedAt := formatTimestamp(now)
	for _, p := range items {
		var durationMs int64
		if started, err := parseTimestamp(p.startedAt); err == nil {
			if d := now.Sub(started).Milliseconds(); d > 0 {
				durationMs = d
			}
		}
		if _, err := tx.Exec(
			`UPDATE cron_runs SET status = 'interrupted', finished_at = ?, duration_ms = ?, error_summary = ? WHERE id = ?`,
			finishedAt, durationMs, InterruptedReason, p.id,
		); err != nil {
			return 0, err
		}
	}
	if err := tx.Commit(); err != nil {
		return 0, err
	}
	return len(items), nil
}

// ListJobs 返回全部定时任务定义（按创建时间升序）。
func (s *Store) ListJobs() ([]StoredJob, error) {
	s.mu.Lock()
	defer s.mu.Unlock()

	rows, err := s.db.Query(`
		SELECT id, name, description, enabled, schedule, payload_json,
		       run_as, working_dir, timeout_seconds, overlap_policy, env_json,
		       created_at, updated_at
		FROM cron_jobs
		ORDER BY created_at ASC, id ASC
	`)
	if err != nil {
		return nil, err
	}
	defer func() { _ = rows.Close() }()

	jobs := make([]StoredJob, 0)
	for rows.Next() {
		job, err := scanJob(rows)
		if err != nil {
			return nil, err
		}
		jobs = append(jobs, job)
	}
	if err := rows.Err(); err != nil {
		return nil, err
	}
	return jobs, nil
}

// GetJob 按 ID 查询单个定时任务。
func (s *Store) GetJob(id string) (StoredJob, bool, error) {
	s.mu.Lock()
	defer s.mu.Unlock()

	row := s.db.QueryRow(`
		SELECT id, name, description, enabled, schedule, payload_json,
		       run_as, working_dir, timeout_seconds, overlap_policy, env_json,
		       created_at, updated_at
		FROM cron_jobs
		WHERE id = ?
	`, id)
	job, err := scanJob(row)
	if errors.Is(err, sql.ErrNoRows) {
		return StoredJob{}, false, nil
	}
	if err != nil {
		return StoredJob{}, false, err
	}
	return job, true, nil
}

// CreateJob 写入新定时任务记录。
func (s *Store) CreateJob(job StoredJob) error {
	s.mu.Lock()
	defer s.mu.Unlock()

	if job.ID == "" {
		job.ID = randomid.UUIDv4()
	}
	nowStr := formatTimestamp(s.now())
	if job.CreatedAt == "" {
		job.CreatedAt = nowStr
	}
	if job.UpdatedAt == "" {
		job.UpdatedAt = nowStr
	}
	payloadJSON, envJSON, err := marshalJobFields(job)
	if err != nil {
		return err
	}
	_, err = s.db.Exec(`
		INSERT INTO cron_jobs (
			id, name, description, enabled, schedule, payload_json,
			run_as, working_dir, timeout_seconds, overlap_policy, env_json,
			created_at, updated_at
		) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
	`,
		job.ID, job.Name, job.Description, boolToInt(job.Enabled), job.Schedule, payloadJSON,
		job.RunAs, job.WorkingDir, job.TimeoutSeconds, job.OverlapPolicy, envJSON,
		job.CreatedAt, job.UpdatedAt,
	)
	if err == nil {
		s.events.publish(job.ID, "created")
	}
	return err
}

// UpdateJob 使用 expectedUpdatedAt 执行乐观锁更新。
func (s *Store) UpdateJob(job StoredJob, expectedUpdatedAt string) error {
	s.mu.Lock()
	defer s.mu.Unlock()

	if job.UpdatedAt == "" {
		job.UpdatedAt = formatTimestamp(s.now())
	}
	payloadJSON, envJSON, err := marshalJobFields(job)
	if err != nil {
		return err
	}
	res, err := s.db.Exec(`
		UPDATE cron_jobs SET
			name = ?, description = ?, enabled = ?, schedule = ?, payload_json = ?,
			run_as = ?, working_dir = ?, timeout_seconds = ?, overlap_policy = ?, env_json = ?,
			updated_at = ?
		WHERE id = ? AND updated_at = ?
	`,
		job.Name, job.Description, boolToInt(job.Enabled), job.Schedule, payloadJSON,
		job.RunAs, job.WorkingDir, job.TimeoutSeconds, job.OverlapPolicy, envJSON,
		job.UpdatedAt, job.ID, expectedUpdatedAt,
	)
	if err != nil {
		return err
	}
	affected, err := res.RowsAffected()
	if err != nil {
		return err
	}
	if affected > 0 {
		s.events.publish(job.ID, "updated")
		return nil
	}
	var exists int
	if err := s.db.QueryRow(`SELECT 1 FROM cron_jobs WHERE id = ?`, job.ID).Scan(&exists); errors.Is(err, sql.ErrNoRows) {
		return ErrNotFound
	} else if err != nil {
		return err
	}
	return ErrConflict
}

// SetEnabled 更新任务启停状态并返回最新记录。
func (s *Store) SetEnabled(id string, enabled bool, updatedAt string) (StoredJob, error) {
	s.mu.Lock()
	defer s.mu.Unlock()

	if updatedAt == "" {
		updatedAt = formatTimestamp(s.now())
	}
	res, err := s.db.Exec(
		`UPDATE cron_jobs SET enabled = ?, updated_at = ? WHERE id = ?`,
		boolToInt(enabled), updatedAt, id,
	)
	if err != nil {
		return StoredJob{}, err
	}
	affected, err := res.RowsAffected()
	if err != nil {
		return StoredJob{}, err
	}
	if affected == 0 {
		return StoredJob{}, ErrNotFound
	}
	s.events.publish(id, "updated")
	row := s.db.QueryRow(`
		SELECT id, name, description, enabled, schedule, payload_json,
		       run_as, working_dir, timeout_seconds, overlap_policy, env_json,
		       created_at, updated_at
		FROM cron_jobs
		WHERE id = ?
	`, id)
	return scanJob(row)
}

// DeleteJob 删除任务记录（清除执行记录和回执，标识保留到期）并清理任务日志目录。
func (s *Store) DeleteJob(id string) error {
	s.mu.Lock()
	defer s.mu.Unlock()

	res, err := s.db.Exec(`DELETE FROM cron_jobs WHERE id = ?`, id)
	if err != nil {
		return err
	}
	affected, err := res.RowsAffected()
	if err != nil {
		return err
	}
	if affected == 0 {
		return ErrNotFound
	}
	s.events.publish(id, "deleted")
	s.cleanupLogsLocked(id)
	return nil
}

// HasRunningRun 返回指定任务当前是否存在 running 状态的执行记录。
func (s *Store) HasRunningRun(jobID string) (bool, error) {
	s.mu.Lock()
	defer s.mu.Unlock()

	var marker int
	err := s.db.QueryRow(`SELECT 1 FROM cron_runs WHERE job_id = ? AND status = 'running' LIMIT 1`, jobID).Scan(&marker)
	if errors.Is(err, sql.ErrNoRows) {
		return false, nil
	}
	if err != nil {
		return false, err
	}
	return true, nil
}

// CreateRun 创建执行记录；若 requestID 非空且在去重有效期内已存在，幂等返回原记录并置第二个返回值为 true。
func (s *Store) CreateRun(run StoredRun, requestID string) (StoredRun, bool, error) {
	return s.createRun(run, requestID, nil)
}

// 与触发去重共用查找规则。未命中时只读入口绝不进入受理流程。
func lookupRun(tx *sql.Tx, jobID, key string, now time.Time) (StoredRun, bool, error) {
	var owner, id string
	var receipt []byte
	err := tx.QueryRow(`SELECT job_id,run_id,receipt FROM cron_run_requests WHERE request_id=? AND expires_at>?`, key, formatTimestamp(now)).Scan(&owner, &id, &receipt)
	if errors.Is(err, sql.ErrNoRows) {
		return StoredRun{}, false, nil
	}
	if err != nil {
		return StoredRun{}, false, err
	}
	if owner != jobID {
		return StoredRun{}, false, shared.Conflict("请求标识已用于其他定时任务")
	}
	var run StoredRun
	if receipt != nil {
		err = json.Unmarshal(receipt, &run)
	} else {
		run, err = scanRun(tx.QueryRow(runByIDSQL, id, owner))
	}
	return run, err == nil, err
}

func (s *Store) LookupRun(jobID, key string) (StoredRun, bool, error) {
	s.mu.Lock()
	defer s.mu.Unlock()
	tx, err := s.db.Begin()
	if err != nil {
		return StoredRun{}, false, err
	}
	defer tx.Rollback()
	var exists bool
	if err := tx.QueryRow("SELECT EXISTS(SELECT 1 FROM cron_jobs WHERE id=?)", jobID).Scan(&exists); err != nil {
		return StoredRun{}, false, err
	}
	if !exists {
		return StoredRun{}, false, ErrNotFound
	}
	run, found, err := lookupRun(tx, jobID, key, s.now().UTC())
	return s.runViewLocked(run), found, err
}

// 先重放已受理请求，仅对新执行检查调度器的并发限制。
func (s *Store) createRun(run StoredRun, requestID string, admit func() error) (StoredRun, bool, error) {
	s.mu.Lock()
	defer s.mu.Unlock()

	tx, err := s.db.Begin()
	if err != nil {
		return StoredRun{}, false, err
	}
	defer func() { _ = tx.Rollback() }()

	now := s.now().UTC()
	if requestID != "" {
		if prev, found, err := lookupRun(tx, run.JobID, requestID, now); found || err != nil {
			return s.runViewLocked(prev), found, err
		}
	}
	if run.Status == "running" && s.hasPendingLocked(run.JobID) {
		return StoredRun{}, false, shared.Conflict(pendingMessage)
	}
	if admit != nil {
		if err := admit(); err != nil {
			return StoredRun{}, false, err
		}
	}

	if run.ID == "" {
		run.ID = randomid.UUIDv4()
	}
	if run.StartedAt == "" {
		run.StartedAt = formatTimestamp(now)
	}
	if _, err := tx.Exec(`
		INSERT INTO cron_runs (
			id, job_id, trigger, status, started_at, finished_at,
			duration_ms, exit_code, error_summary, log_bytes, log_truncated
		) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
	`,
		run.ID, run.JobID, run.Trigger, run.Status, run.StartedAt, run.FinishedAt,
		run.DurationMs, run.ExitCode, run.ErrorSummary, run.LogBytes, boolToInt(run.LogTruncated),
	); err != nil {
		return StoredRun{}, false, err
	}

	if requestID != "" {
		if _, err := tx.Exec(`
			INSERT OR REPLACE INTO cron_run_requests (request_id, job_id, run_id, created_at, expires_at)
			VALUES (?, ?, ?, ?, ?)
		`, requestID, run.JobID, run.ID, formatTimestamp(now), formatTimestamp(now.Add(RequestDedupTTL))); err != nil {
			return StoredRun{}, false, err
		}
	}

	if err := tx.Commit(); err != nil {
		return StoredRun{}, false, err
	}
	s.events.publish(run.JobID, run.Status)
	return run, false, nil
}

// FinishRun 更新执行记录的终态与日志统计。
func (s *Store) FinishRun(run StoredRun) error {
	s.mu.Lock()
	defer s.mu.Unlock()

	if err := s.saveResultLocked(run); err != nil {
		previous := s.pending[run.ID]
		delay := min(30*time.Second, max(time.Second, previous.delay*2))
		s.pending[run.ID] = pendingResult{run: run, delay: delay, next: time.Now().Add(delay)}
		return err
	}
	delete(s.pending, run.ID)
	s.events.publish(run.JobID, "finished")
	return nil
}

// 重试前先核实原记录，包含上次写入成功但回执丢失的情况。
func (s *Store) saveResultLocked(run StoredRun) error {
	if _, retry := s.pending[run.ID]; retry {
		existing, err := scanRun(s.db.QueryRow(runByIDSQL, run.ID, run.JobID))
		if err != nil {
			return err
		}
		if existing.Status != "running" {
			return nil
		}
	}
	res, err := s.db.Exec(`
		UPDATE cron_runs SET
			status = ?, finished_at = ?, duration_ms = ?, exit_code = ?,
			error_summary = ?, log_bytes = ?, log_truncated = ?
		WHERE id = ? AND job_id = ? AND status='running'
	`,
		run.Status, run.FinishedAt, run.DurationMs, run.ExitCode,
		run.ErrorSummary, run.LogBytes, boolToInt(run.LogTruncated),
		run.ID, run.JobID,
	)
	if err != nil {
		return err
	}
	affected, err := res.RowsAffected()
	if err != nil {
		return err
	}
	if affected == 0 {
		return ErrRunNotFound
	}
	return nil
}

// UpdateRunLogMeta 更新运行中或已完成记录的日志大小与截断标记。
func (s *Store) UpdateRunLogMeta(runID string, logBytes int64, truncated bool) error {
	s.mu.Lock()
	defer s.mu.Unlock()

	res, err := s.db.Exec(
		`UPDATE cron_runs SET log_bytes = ?, log_truncated = ? WHERE id = ?`,
		logBytes, boolToInt(truncated), runID,
	)
	if err != nil {
		return err
	}
	affected, err := res.RowsAffected()
	if err != nil {
		return err
	}
	if affected == 0 {
		return ErrRunNotFound
	}
	return nil
}

// ListRuns 按开始时间倒序返回任务执行记录（默认 20，上限 50）。
func (s *Store) ListRuns(jobID string, limit int) ([]StoredRun, error) {
	s.mu.Lock()
	defer s.mu.Unlock()

	if limit <= 0 {
		limit = 20
	}
	if limit > MaxRunsPerJob {
		limit = MaxRunsPerJob
	}
	return s.queryRunsLocked("WHERE job_id = ? ORDER BY started_at DESC, id DESC LIMIT ?", jobID, limit)
}

// 同一次查询读取最近记录和所有未结束的执行，不受历史窗口限制。
func (s *Store) currentRuns(jobID string) ([]StoredRun, error) {
	s.mu.Lock()
	defer s.mu.Unlock()
	return s.queryRunsLocked(`WHERE job_id=? AND (status='running' OR id=(
		SELECT id FROM cron_runs WHERE job_id=? ORDER BY started_at DESC,id DESC LIMIT 1
	)) ORDER BY started_at DESC,id DESC`, jobID, jobID)
}

func (s *Store) queryRunsLocked(clause string, args ...any) ([]StoredRun, error) {
	rows, err := s.db.Query(`SELECT id, job_id, trigger, status, started_at, finished_at,
		duration_ms, exit_code, error_summary, log_bytes, log_truncated FROM cron_runs `+clause, args...)
	if err != nil {
		return nil, err
	}
	defer func() { _ = rows.Close() }()

	runs := make([]StoredRun, 0)
	for rows.Next() {
		run, err := scanRun(rows)
		if err != nil {
			return nil, err
		}
		runs = append(runs, s.runViewLocked(run))
	}
	if err := rows.Err(); err != nil {
		return nil, err
	}
	return runs, nil
}

const runByIDSQL = `
		SELECT id, job_id, trigger, status, started_at, finished_at,
		       duration_ms, exit_code, error_summary, log_bytes, log_truncated
		FROM cron_runs
		WHERE id = ? AND job_id = ?
	`

// GetRun 按 jobID 与 runID 查询单条执行记录。
func (s *Store) GetRun(jobID, runID string) (StoredRun, bool, error) {
	s.mu.Lock()
	defer s.mu.Unlock()

	row := s.db.QueryRow(runByIDSQL, runID, jobID)
	run, err := scanRun(row)
	if errors.Is(err, sql.ErrNoRows) {
		return StoredRun{}, false, nil
	}
	if err != nil {
		return StoredRun{}, false, err
	}
	return s.runViewLocked(run), true, nil
}

// PruneRuns 保留指定任务最近 50 条且 30 天内的执行记录，跳过 running 记录并同步删除对应日志。
func (s *Store) PruneRuns(jobID string) error {
	s.mu.Lock()
	defer s.mu.Unlock()

	tx, err := s.db.Begin()
	if err != nil {
		return err
	}
	defer func() { _ = tx.Rollback() }()

	now := s.now().UTC()
	cutoff := now.Add(-RunRetentionDays * 24 * time.Hour)

	rows, err := tx.Query(`
		SELECT id, status, started_at
		FROM cron_runs
		WHERE job_id = ?
		ORDER BY started_at DESC, id DESC
	`, jobID)
	if err != nil {
		return err
	}
	var toDelete []string
	idx := 0
	for rows.Next() {
		var id, status, startedAtStr string
		if err := rows.Scan(&id, &status, &startedAtStr); err != nil {
			_ = rows.Close()
			return err
		}
		expired := false
		if startedAt, parseErr := parseTimestamp(startedAtStr); parseErr == nil && startedAt.Before(cutoff) {
			expired = true
		}
		if status != "running" && (idx >= MaxRunsPerJob || expired) {
			toDelete = append(toDelete, id)
		}
		idx++
	}
	if err := rows.Close(); err != nil {
		return err
	}
	if err := rows.Err(); err != nil {
		return err
	}

	for _, id := range toDelete {
		// 只在历史即将裁剪时保存终态，运行期间始终读取真实执行行。
		var requested bool
		if err := tx.QueryRow(`SELECT EXISTS(SELECT 1 FROM cron_run_requests WHERE run_id=?)`, id).Scan(&requested); err != nil {
			return err
		}
		if requested {
			run, err := scanRun(tx.QueryRow(runByIDSQL, id, jobID))
			if err != nil {
				return err
			}
			receipt, err := json.Marshal(run)
			if err != nil {
				return err
			}
			if _, err := tx.Exec(`UPDATE cron_run_requests SET receipt=? WHERE run_id=?`, receipt, id); err != nil {
				return err
			}
		}
		if _, err := tx.Exec(`DELETE FROM cron_runs WHERE id = ? AND job_id = ?`, id, jobID); err != nil {
			return err
		}
	}
	if err := tx.Commit(); err != nil {
		return err
	}

	if len(toDelete) > 0 {
		s.cleanupLogsLocked(jobID)
	}
	return nil
}

type rowScanner interface {
	Scan(dest ...any) error
}

func scanJob(row rowScanner) (StoredJob, error) {
	var job StoredJob
	var enabled int
	var payloadJSON, envJSON string
	err := row.Scan(
		&job.ID, &job.Name, &job.Description, &enabled, &job.Schedule, &payloadJSON,
		&job.RunAs, &job.WorkingDir, &job.TimeoutSeconds, &job.OverlapPolicy, &envJSON,
		&job.CreatedAt, &job.UpdatedAt,
	)
	if err != nil {
		return StoredJob{}, err
	}
	job.Enabled = enabled != 0
	if err := json.Unmarshal([]byte(payloadJSON), &job.Payload); err != nil {
		return StoredJob{}, fmt.Errorf("解析任务载荷失败：%w", err)
	}
	if job.Payload.Mode == "file" && job.Payload.Args == nil {
		job.Payload.Args = []string{}
	}
	if err := json.Unmarshal([]byte(envJSON), &job.Env); err != nil {
		return StoredJob{}, fmt.Errorf("解析任务环境变量失败：%w", err)
	}
	if job.Env == nil {
		job.Env = []StoredEnv{}
	}
	return job, nil
}

func scanRun(row rowScanner) (StoredRun, error) {
	var run StoredRun
	var logTruncated int
	err := row.Scan(
		&run.ID, &run.JobID, &run.Trigger, &run.Status, &run.StartedAt,
		&run.FinishedAt, &run.DurationMs, &run.ExitCode, &run.ErrorSummary,
		&run.LogBytes, &logTruncated,
	)
	if err != nil {
		return StoredRun{}, err
	}
	run.LogTruncated = logTruncated != 0
	return run, nil
}

func marshalJobFields(job StoredJob) (string, string, error) {
	payload := clonePayload(job.Payload)
	payloadBytes, err := json.Marshal(payload)
	if err != nil {
		return "", "", err
	}
	env := job.Env
	if env == nil {
		env = []StoredEnv{}
	}
	envBytes, err := json.Marshal(env)
	if err != nil {
		return "", "", err
	}
	return string(payloadBytes), string(envBytes), nil
}

func clonePayload(p contract.CronPayload) contract.CronPayload {
	out := p
	if p.Mode == "file" {
		if p.Args == nil {
			out.Args = []string{}
		} else {
			args := make([]string, len(p.Args))
			copy(args, p.Args)
			out.Args = args
		}
	} else {
		out.Args = nil
	}
	return out
}

func boolToInt(v bool) int {
	if v {
		return 1
	}
	return 0
}

func formatTimestamp(t time.Time) string {
	return t.UTC().Format(timestampLayout)
}

func parseTimestamp(raw string) (time.Time, error) {
	return time.Parse(time.RFC3339Nano, raw)
}

func isSafePathSegment(id string) bool {
	if id == "" || id == "." || id == ".." {
		return false
	}
	return !strings.ContainsAny(id, `/\`+"\x00")
}

func copyStringPtr(v *string) *string {
	if v == nil {
		return nil
	}
	cp := *v
	return &cp
}

func copyInt64Ptr(v *int64) *int64 {
	if v == nil {
		return nil
	}
	cp := *v
	return &cp
}

func copyIntPtr(v *int) *int {
	if v == nil {
		return nil
	}
	cp := *v
	return &cp
}
