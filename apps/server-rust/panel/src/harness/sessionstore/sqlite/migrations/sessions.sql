CREATE TABLE sessions (
 id TEXT PRIMARY KEY, last_activity_at TEXT NOT NULL, active_run_id TEXT NOT NULL DEFAULT '',
 last_seq INTEGER NOT NULL DEFAULT 0, document TEXT NOT NULL
);
CREATE TABLE messages (
 id TEXT PRIMARY KEY, session_id TEXT NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,
 task_id TEXT NOT NULL REFERENCES tasks(id) ON DELETE CASCADE,
 run_id TEXT NOT NULL REFERENCES runs(id) ON DELETE CASCADE,
 seq INTEGER NOT NULL, role TEXT NOT NULL, document TEXT NOT NULL,
 UNIQUE(session_id,seq), UNIQUE(run_id,role)
);
CREATE TABLE working_memories (
 task_id TEXT NOT NULL REFERENCES tasks(id) ON DELETE CASCADE, revision INTEGER NOT NULL,
 document TEXT NOT NULL, PRIMARY KEY(task_id,revision)
);
CREATE TABLE model_requests (
 id TEXT PRIMARY KEY, run_id TEXT NOT NULL REFERENCES runs(id) ON DELETE CASCADE,
 request_index INTEGER NOT NULL, state TEXT NOT NULL, document TEXT NOT NULL,
 UNIQUE(run_id,request_index)
);
ALTER TABLE tasks ADD COLUMN session_id TEXT NOT NULL DEFAULT '';
ALTER TABLE runs ADD COLUMN session_id TEXT NOT NULL DEFAULT '';
ALTER TABLE runs ADD COLUMN request_id TEXT NOT NULL DEFAULT '';
ALTER TABLE runs ADD COLUMN canonical_input TEXT NOT NULL DEFAULT '';
ALTER TABLE runs ADD COLUMN run_number INTEGER NOT NULL DEFAULT 1;
UPDATE runs SET request_id=(SELECT request_id FROM tasks WHERE tasks.id=runs.task_id),
 canonical_input=(SELECT input FROM tasks WHERE tasks.id=runs.task_id);
CREATE UNIQUE INDEX runs_request_id ON runs(request_id);
CREATE UNIQUE INDEX runs_task_number ON runs(task_id,run_number);
CREATE INDEX tasks_session ON tasks(session_id);
CREATE INDEX runs_session ON runs(session_id);
CREATE INDEX sessions_activity ON sessions(last_activity_at);
