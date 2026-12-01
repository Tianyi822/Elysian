CREATE TABLE user_inputs (
 id TEXT PRIMARY KEY, run_id TEXT NOT NULL REFERENCES runs(id) ON DELETE CASCADE,
 model_request_id TEXT NOT NULL, model_call_id TEXT NOT NULL, state TEXT NOT NULL,
 document TEXT NOT NULL, UNIQUE(run_id,model_request_id,model_call_id));
 CREATE UNIQUE INDEX user_inputs_pending ON user_inputs(run_id) WHERE state='pending';
