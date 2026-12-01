CREATE TABLE session_authorizations (
 id TEXT PRIMARY KEY, session_id TEXT NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,
 scope_key TEXT NOT NULL, state TEXT NOT NULL, document TEXT NOT NULL);
 CREATE INDEX session_authorization_scope ON session_authorizations(session_id,scope_key,state);
