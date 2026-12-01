CREATE TABLE IF NOT EXISTS runtime_logs (
  id INTEGER PRIMARY KEY AUTOINCREMENT,
  at TEXT NOT NULL,
  level TEXT NOT NULL,
  source TEXT NOT NULL,
  message TEXT NOT NULL,
  source_key TEXT UNIQUE,
  bytes INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS runtime_logs_at ON runtime_logs (at);

CREATE TABLE IF NOT EXISTS login_logs (
  id INTEGER PRIMARY KEY AUTOINCREMENT,
  at TEXT NOT NULL,
  ip TEXT NOT NULL,
  location TEXT NOT NULL,
  user_agent TEXT NOT NULL,
  status TEXT NOT NULL,
  source_key TEXT UNIQUE,
  bytes INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS login_logs_at ON login_logs (at);
CREATE INDEX IF NOT EXISTS login_logs_status_at ON login_logs (status, at);

CREATE TABLE IF NOT EXISTS operation_logs (
  id INTEGER PRIMARY KEY AUTOINCREMENT,
  at TEXT NOT NULL,
  category TEXT NOT NULL,
  action TEXT NOT NULL,
  target TEXT,
  summary TEXT NOT NULL,
  result TEXT NOT NULL,
  method TEXT,
  path TEXT,
  http_status INTEGER,
  source_key TEXT UNIQUE,
  bytes INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS operation_logs_at ON operation_logs (at);
CREATE INDEX IF NOT EXISTS operation_logs_category_result_at ON operation_logs (category, result, at);
