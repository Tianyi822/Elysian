CREATE TABLE IF NOT EXISTS session_task_cleanup (
 id TEXT PRIMARY KEY, document TEXT NOT NULL, retry_at TEXT NOT NULL DEFAULT ''
);
