CREATE TABLE agent_attachments (
 id TEXT PRIMARY KEY,
 session_id TEXT REFERENCES sessions(id) ON DELETE CASCADE,
 mime_type TEXT NOT NULL,
 bytes INTEGER NOT NULL,
 width INTEGER NOT NULL,
 height INTEGER NOT NULL,
 name TEXT NOT NULL,
 created_at TEXT NOT NULL,
 content BLOB NOT NULL
);
CREATE INDEX agent_attachments_session ON agent_attachments(session_id);
