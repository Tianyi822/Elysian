CREATE TABLE workspace_cleanup (task_id TEXT PRIMARY KEY);
CREATE TABLE capability_revocations (kind TEXT NOT NULL,id TEXT NOT NULL,revision INTEGER NOT NULL,reason TEXT NOT NULL,created_at TEXT NOT NULL,PRIMARY KEY(kind,id,revision));
CREATE TABLE environments (session_id TEXT NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,
 revision INTEGER NOT NULL, document TEXT NOT NULL, PRIMARY KEY(session_id,revision));
CREATE TABLE operations (id TEXT PRIMARY KEY, run_id TEXT NOT NULL REFERENCES runs(id) ON DELETE CASCADE,
 model_request_id TEXT NOT NULL, call_index INTEGER NOT NULL, state TEXT NOT NULL, document TEXT NOT NULL,
 UNIQUE(run_id,model_request_id,call_index));
CREATE TABLE approvals (id TEXT PRIMARY KEY, operation_id TEXT NOT NULL UNIQUE REFERENCES operations(id) ON DELETE CASCADE,
 run_id TEXT NOT NULL REFERENCES runs(id) ON DELETE CASCADE, state TEXT NOT NULL, expires_at TEXT NOT NULL, document TEXT NOT NULL);
CREATE TABLE execution_barriers (id TEXT PRIMARY KEY, operation_id TEXT NOT NULL UNIQUE REFERENCES operations(id),
 run_id TEXT NOT NULL REFERENCES runs(id), state TEXT NOT NULL, document TEXT NOT NULL);
CREATE TABLE context_items (id TEXT PRIMARY KEY, run_id TEXT NOT NULL REFERENCES runs(id) ON DELETE CASCADE,
 task_id TEXT NOT NULL REFERENCES tasks(id) ON DELETE CASCADE, document TEXT NOT NULL);
CREATE TABLE workspace_versions (task_id TEXT PRIMARY KEY REFERENCES tasks(id) ON DELETE CASCADE,
 revision INTEGER NOT NULL, document TEXT NOT NULL);
